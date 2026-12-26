//! ログイン不要モードのシグナリング輸送。
//!
//! 公開 MQTT ブローカー（既定は EMQX の `broker.emqx.io`）を
//! WebSocket (WSS) 越しに使い、接続情報（SDP / ICE）だけを中継する。
//! アカウント登録もポート開放も要らない。音声・画面は WebRTC で直接届く。
//!
//! 部屋は秘密コード（20文字）を含むトピックで表す:
//! - `kotori-call/v1/<部屋コード>/presence/<peer_id>` … 在室情報（retained）
//! - `kotori-call/v1/<部屋コード>/signal/<宛先peer_id>/<送信者peer_id>` … SDP / ICE
//!
//! 送信者IDはトピック側を正とし、ペイロード内のIDと一致しないものは捨てる
//! （他人のIDを名乗る presence / signal を弾くため）。ただし公開ブローカー
//! には認証がなく、部屋コードを知る人は他人のトピック自体へも publish
//! できる。完全ななりすまし防止には署名が要るが、招待文を知らない人は
//! 部屋を見つけられない前提で、ここでは「IDの付け替え」を防ぐところまで。
//!
//! 人数上限（8人）は分散合意ができないため、次の実用対策で守る:
//! 入室時に presence を「claim」として出し、再確認期間を置いてから
//! Joined を確定する。再確認時点で上限を超えていれば、claim 時刻
//! （同着は peer_id）の遅い後着が自ら退出する。入室後に遅れて届いた
//! presence で上限超えが判明した場合も、一定時間続いたら後着が退出する。
//! 全員が同じ claim 情報で同じ順位を計算するので、退出するのは後着だけ。
//!
//! 公開ブローカーは学習・テスト用で稼働保証がなく、トピック名を知る人は
//! 中継内容（表示名・SDP内のIP等）を見られる。部屋コードが鍵なので
//! 招待文は友達以外に渡さないこと。切断時は MQTT の Will で
//! presence を消し、相手に退出として伝わる。

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use kotori_protocol::{
    is_public_signaling_url, validate_display_name, ClientMessage, PeerId, PeerInfo, ServerMessage,
    SignalPayload, MAX_PEERS_PER_ROOM,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

use crate::WsStream;

/// 輸送チャネルの上限。詰まったら古い滞留を溜めずに落とす（メモリ保護）。
const TRANSPORT_CAPACITY: usize = 512;
/// presence で追跡するピア数の上限（正規は最大7人＋競合分）。
const MAX_TRACKED_PEERS: usize = 32;
/// presence より先に届いた signal の保留上限。
const MAX_PENDING_SIGNALS: usize = 64;
const MAX_PENDING_PER_SENDER: usize = 16;
/// MQTT 受信バッファ／1メッセージの上限（SDP は数十KB程度）。
const MAX_MQTT_BUFFER: usize = 1024 * 1024;
const MAX_SIGNAL_PAYLOAD: usize = 256 * 1024;
/// MQTT PINGREQ / WS Ping の間隔と、無受信で半開きとみなす時間。
/// PINGRESP（または presence 等の何か）が返らなければ切断して再接続へ。
const PING_INTERVAL: Duration = Duration::from_secs(15);
const RX_TIMEOUT: Duration = Duration::from_secs(30);
const CONNACK_TIMEOUT: Duration = Duration::from_secs(15);
/// presence heartbeat（3秒）が途絶えた相手を退出とみなすまで。
const PRESENCE_STALE: Duration = Duration::from_secs(45);
/// 人数判定で「在室」と数える freshness（heartbeat 3秒の数回分）。
const CAPACITY_FRESH: Duration = Duration::from_secs(20);
/// 入室 claim 後に他人の claim が届くのを待つ再確認期間。
const CLAIM_RECHECK: Duration = Duration::from_millis(1500);
/// retained presence を集める猶予（購読後）。
const COLLECT_PRESENCE: Duration = Duration::from_millis(1200);
/// 入室後の上限超えがこの時間続いたら後着が退出する（一時的な残像対策）。
const OVER_CAPACITY_GRACE: Duration = Duration::from_secs(3);

/// シグナリング輸送（自前サーバー WS / 公開 MQTT 共通の見た目）。
pub struct Transport {
    pub incoming: mpsc::Receiver<ServerMessage>,
    pub outgoing: mpsc::Sender<ClientMessage>,
}

pub fn is_public_url(server_url: &str) -> bool {
    is_public_signaling_url(server_url)
}

/// 接続して Join まで済ませる。入室結果は incoming の Joined / Error で届く。
pub async fn connect(server_url: &str, join_msg: &ClientMessage) -> Result<Transport, String> {
    if is_public_url(server_url) {
        connect_mqtt(server_url, join_msg).await
    } else {
        connect_direct(server_url, join_msg).await
    }
}

/// 通常メッセージ用: 上限に達していたら落とす（滞留させない）。
/// 戻り値 false は受け手が閉じたときだけ。
fn emit(tx: &mpsc::Sender<ServerMessage>, msg: ServerMessage) -> bool {
    match tx.try_send(msg) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => true,
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// Joined / Error 用: 落とすと入室が宙に浮くので、短時間だけ待って送る。
async fn emit_critical(tx: &mpsc::Sender<ServerMessage>, msg: ServerMessage) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(5), tx.send(msg)).await,
        Ok(Ok(()))
    )
}

/// 半開き接続の検出: 何か受信するたびに触り、無受信が続けば期限切れ。
#[derive(Debug)]
struct Liveness {
    last_rx: Instant,
}

impl Liveness {
    fn new(now: Instant) -> Self {
        Self { last_rx: now }
    }
    fn touch(&mut self, now: Instant) {
        self.last_rx = now;
    }
    fn expired(&self, now: Instant) -> bool {
        now.duration_since(self.last_rx) > RX_TIMEOUT
    }
}

/// 従来方式: kotori-signaling サーバーへ WebSocket 直結（LAN / Tailscale）。
async fn connect_direct(server_url: &str, join_msg: &ClientMessage) -> Result<Transport, String> {
    let (ws, _) = tokio_tungstenite::connect_async(server_url)
        .await
        .map_err(|e| format!("シグナリングサーバーへ接続できません: {e}"))?;
    let (in_tx, in_rx) = mpsc::channel(TRANSPORT_CAPACITY);
    let (out_tx, mut out_rx) = mpsc::channel::<ClientMessage>(TRANSPORT_CAPACITY);
    let join_msg = join_msg.clone();
    tokio::spawn(async move {
        let (mut ws_tx, mut ws_rx) = ws.split();
        if let Ok(text) = serde_json::to_string(&join_msg) {
            if ws_tx.send(Message::Text(text.into())).await.is_err() {
                return;
            }
        }
        let mut liveness = Liveness::new(Instant::now());
        let mut ping = tokio::time::interval(PING_INTERVAL);
        ping.tick().await;
        loop {
            tokio::select! {
                incoming = ws_rx.next() => {
                    let Some(Ok(message)) = incoming else { break };
                    liveness.touch(Instant::now());
                    match message {
                        Message::Text(text) => {
                            if text.len() > MAX_SIGNAL_PAYLOAD { continue; }
                            if let Ok(msg) = serde_json::from_str::<ServerMessage>(&text) {
                                if !emit(&in_tx, msg) { break; }
                            }
                        }
                        Message::Ping(data) => {
                            if ws_tx.send(Message::Pong(data)).await.is_err() { break; }
                        }
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
                outgoing = out_rx.recv() => {
                    let Some(msg) = outgoing else { break };
                    if let Ok(text) = serde_json::to_string(&msg) {
                        if ws_tx.send(Message::Text(text.into())).await.is_err() { break; }
                    }
                }
                _ = ping.tick() => {
                    // Pong も通常メッセージも来ない半開き接続は切って再接続へ。
                    if liveness.expired(Instant::now()) { break; }
                    if ws_tx.send(Message::Ping(Vec::new().into())).await.is_err() { break; }
                    // WS層の Pong を返さない実装でも検出できるよう、
                    // アプリ層の Ping（サーバーが Pong を返す）も併用する。
                    if let Ok(text) = serde_json::to_string(&ClientMessage::Ping) {
                        if ws_tx.send(Message::Text(text.into())).await.is_err() { break; }
                    }
                }
            }
        }
        let _ = ws_tx.close().await;
    });
    Ok(Transport {
        incoming: in_rx,
        outgoing: out_tx,
    })
}

// ---- MQTT over WebSocket（最小実装: CONNECT/SUBSCRIBE/PUBLISH QoS1/PING） ----

#[derive(Serialize, Deserialize)]
struct PresencePayload {
    peer: PeerInfo,
    ts: u64,
    /// 入室 claim 時刻（epoch ms）。人数上限の後着判定に使う。
    /// 旧クライアントの presence には無いので 0（＝先行者扱い）になる。
    #[serde(default)]
    joined_at_ms: u64,
}

#[derive(Serialize, Deserialize)]
struct SignalEnvelope {
    from: PeerId,
    payload: SignalPayload,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn random_peer_id() -> PeerId {
    let mut bytes = [0u8; 8];
    let _ = getrandom::fill(&mut bytes);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("p-{hex}")
}

/// トピックの1階層として安全な peer_id か（ワイルドカード・区切り混入防止）。
fn is_valid_peer_id(id: &str) -> bool {
    (3..=64).contains(&id.len())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// presence を検証する。トピックの peer_id とペイロードの peer_id が
/// 一致しないもの（他人のIDの付け替え）は捨てる。
/// 戻り値は (検証済み PeerInfo, claim 時刻)。
fn validate_presence(
    topic_peer_id: &str,
    payload: &PresencePayload,
    retain: bool,
    now: u64,
    now_ms: u64,
) -> Option<(PeerInfo, u64)> {
    if !is_valid_peer_id(topic_peer_id) || payload.peer.peer_id != topic_peer_id {
        return None;
    }
    // 古い retained（異常終了の残り）は無視する。未来に大きくずれた
    // 時刻も信用しない（時計ずれの許容は5分まで）。
    if retain && now.saturating_sub(payload.ts) > 90 {
        return None;
    }
    if payload.ts > now.saturating_add(300) {
        return None;
    }
    let display_name = validate_display_name(&payload.peer.display_name).ok()?;
    let mut peer = payload.peer.clone();
    peer.display_name = display_name;
    // claim 時刻が未来すぎる場合は今に寄せる（時計が進んだ端末が
    // 常に後着扱いで追い出されないように）。
    let joined_at_ms = if payload.joined_at_ms > now_ms.saturating_add(300_000) {
        now_ms
    } else {
        payload.joined_at_ms
    };
    Some((peer, joined_at_ms))
}

/// signal トピック `…/signal/<宛先>/<送信者>` から (宛先, 送信者) を取り出す。
fn parse_signal_topic(base: &str, topic: &str) -> Option<(PeerId, PeerId)> {
    let rest = topic.strip_prefix(base)?.strip_prefix("/signal/")?;
    let (to, from) = rest.split_once('/')?;
    if from.contains('/') || !is_valid_peer_id(to) || !is_valid_peer_id(from) {
        return None;
    }
    Some((to.to_string(), from.to_string()))
}

/// signal の送信者検証: トピックの送信者と封筒の from が一致し、
/// 自分宛てで、自分自身からのものではないこと。
fn validate_signal(
    base: &str,
    topic: &str,
    my_id: &str,
    envelope: &SignalEnvelope,
) -> Option<PeerId> {
    let (to, from) = parse_signal_topic(base, topic)?;
    if to != my_id || from == my_id || envelope.from != from {
        return None;
    }
    Some(from)
}

/// 人数上限の後着判定。全員が同じ claim 一覧から同じ順位を計算するので、
/// 上限を超えた分だけ、claim の遅い側（同着は peer_id の大きい側）が
/// 自分を退出対象と判定する。`others` は自分以外の在室者。
fn should_self_evict(my_id: &str, my_joined_at_ms: u64, others: &[(PeerId, u64)]) -> bool {
    if others.len() < MAX_PEERS_PER_ROOM {
        return false;
    }
    let rank = others
        .iter()
        .filter(|(id, joined)| (*joined, id.as_str()) < (my_joined_at_ms, my_id))
        .count();
    rank >= MAX_PEERS_PER_ROOM
}

/// 保留 signal を上限付きで積む。溢れたら新しい方を落とす
/// （先に届いた offer の方が重要）。
fn push_pending(
    pending: &mut Vec<(PeerId, SignalPayload, Instant)>,
    from: PeerId,
    payload: SignalPayload,
    now: Instant,
) {
    if pending.len() >= MAX_PENDING_SIGNALS
        || pending.iter().filter(|(f, _, _)| *f == from).count() >= MAX_PENDING_PER_SENDER
    {
        return;
    }
    pending.push((from, payload, now));
}

/// QoS1 再送の重複判定（上限付き FIFO。clear すると再送を通すため）。
#[derive(Default)]
struct SeenPackets {
    set: HashSet<(u16, String)>,
    order: VecDeque<(u16, String)>,
}

impl SeenPackets {
    /// 初めて見たら true、重複なら false。
    fn insert(&mut self, key: (u16, String)) -> bool {
        if !self.set.insert(key.clone()) {
            return false;
        }
        self.order.push_back(key);
        while self.order.len() > 1024 {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }
}

fn encode_remaining_length(mut len: usize, out: &mut Vec<u8>) {
    loop {
        let mut byte = (len % 128) as u8;
        len /= 128;
        if len > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if len == 0 {
            break;
        }
    }
}

fn encode_packet(header: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![header];
    encode_remaining_length(body.len(), &mut out);
    out.extend_from_slice(body);
    out
}

fn encode_string(s: &str, out: &mut Vec<u8>) {
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn mqtt_connect_packet(client_id: &str, will_topic: &str) -> Vec<u8> {
    let mut body = Vec::new();
    encode_string("MQTT", &mut body);
    body.push(4); // MQTT 3.1.1
                  // clean session + will(flag/QoS1/retain)
    body.push(0x02 | 0x04 | 0x08 | 0x20);
    body.extend_from_slice(&45u16.to_be_bytes()); // keepalive 秒
    encode_string(client_id, &mut body);
    encode_string(will_topic, &mut body);
    encode_string("", &mut body); // will payload = 空（presence 削除）
    encode_packet(0x10, &body)
}

fn mqtt_subscribe_packet(packet_id: u16, topics: &[&str]) -> Vec<u8> {
    let mut body = packet_id.to_be_bytes().to_vec();
    for topic in topics {
        encode_string(topic, &mut body);
        body.push(1); // QoS1
    }
    encode_packet(0x82, &body)
}

fn mqtt_publish_packet(packet_id: u16, topic: &str, payload: &[u8], retain: bool) -> Vec<u8> {
    let mut body = Vec::new();
    encode_string(topic, &mut body);
    body.extend_from_slice(&packet_id.to_be_bytes());
    body.extend_from_slice(payload);
    // PUBLISH QoS1
    encode_packet(0x32 | if retain { 0x01 } else { 0 }, &body)
}

#[derive(Debug, PartialEq)]
enum MqttPacket {
    ConnAck(u8),
    Publish {
        topic: String,
        payload: Vec<u8>,
        packet_id: Option<u16>,
        retain: bool,
    },
    Other,
}

/// バッファ先頭から1パケット取り出す。足りなければ None（続きを待つ）。
fn parse_packet(buf: &mut Vec<u8>) -> Option<MqttPacket> {
    if buf.len() < 2 {
        return None;
    }
    let mut remaining: usize = 0;
    let mut multiplier = 1usize;
    let mut idx = 1;
    loop {
        if idx >= buf.len() || idx > 4 {
            return None;
        }
        let byte = buf[idx];
        remaining += (byte & 0x7f) as usize * multiplier;
        multiplier *= 128;
        idx += 1;
        if byte & 0x80 == 0 {
            break;
        }
    }
    if buf.len() < idx + remaining {
        return None;
    }
    let header = buf[0];
    let body: Vec<u8> = buf.drain(..idx + remaining).skip(idx).collect();
    match header >> 4 {
        2 => Some(MqttPacket::ConnAck(body.get(1).copied().unwrap_or(0xff))),
        3 => {
            if body.len() < 2 {
                return Some(MqttPacket::Other);
            }
            let topic_len = u16::from_be_bytes([body[0], body[1]]) as usize;
            if body.len() < 2 + topic_len {
                return Some(MqttPacket::Other);
            }
            let topic = String::from_utf8_lossy(&body[2..2 + topic_len]).into_owned();
            let qos = (header >> 1) & 0x03;
            let mut offset = 2 + topic_len;
            let packet_id = if qos > 0 {
                if body.len() < offset + 2 {
                    return Some(MqttPacket::Other);
                }
                let id = u16::from_be_bytes([body[offset], body[offset + 1]]);
                offset += 2;
                Some(id)
            } else {
                None
            };
            Some(MqttPacket::Publish {
                topic,
                payload: body[offset..].to_vec(),
                packet_id,
                retain: header & 0x01 != 0,
            })
        }
        _ => Some(MqttPacket::Other),
    }
}

async fn connect_mqtt(server_url: &str, join_msg: &ClientMessage) -> Result<Transport, String> {
    let (room, display_name) = match join_msg {
        ClientMessage::Join { room, display_name } => (room.clone(), display_name.clone()),
        _ => return Err("入室メッセージが不正です".into()),
    };
    let ws_url = server_url
        .replacen("mqtts://", "wss://", 1)
        .replacen("mqtt://", "ws://", 1);
    let mut request = ws_url
        .into_client_request()
        .map_err(|e| format!("接続先URLが不正です: {e}"))?;
    request.headers_mut().insert(
        "sec-websocket-protocol",
        "mqtt".parse().expect("static header"),
    );
    let (ws, _) = tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async(request),
    )
    .await
    .map_err(|_| "公開ブローカーへ接続がタイムアウトしました".to_string())?
    .map_err(|e| format!("公開ブローカーへ接続できません: {e}"))?;

    let (in_tx, in_rx) = mpsc::channel(TRANSPORT_CAPACITY);
    let (out_tx, out_rx) = mpsc::channel::<ClientMessage>(TRANSPORT_CAPACITY);
    tokio::spawn(run_mqtt(
        ws,
        room.as_str().to_string(),
        display_name,
        in_tx,
        out_rx,
    ));
    Ok(Transport {
        incoming: in_rx,
        outgoing: out_tx,
    })
}

struct PeerEntry {
    info: PeerInfo,
    last_seen: Instant,
    joined_at_ms: u64,
}

async fn run_mqtt(
    ws: WsStream,
    room_code: String,
    display_name: String,
    in_tx: mpsc::Sender<ServerMessage>,
    mut out_rx: mpsc::Receiver<ClientMessage>,
) {
    let my_id = random_peer_id();
    let base = format!("kotori-call/v1/{room_code}");
    let presence_topic = format!("{base}/presence/{my_id}");
    let presence_wildcard = format!("{base}/presence/+");
    let signal_wildcard = format!("{base}/signal/{my_id}/+");
    let (mut ws_tx, mut ws_rx) = ws.split();
    let mut packet_id: u16 = 1;
    let mut next_id = move || {
        packet_id = packet_id.wrapping_add(1).max(1);
        packet_id
    };

    let connect = mqtt_connect_packet(&format!("kotori-{my_id}"), &presence_topic);
    if ws_tx.send(Message::Binary(connect.into())).await.is_err() {
        return;
    }
    // SUBSCRIBE は CONNACK 受信後に送る（認証完了前のパイプライン送信を
    // ブローカーが捨てる場合があるため）。

    let mut me = PeerInfo {
        peer_id: my_id.clone(),
        display_name,
        muted: false,
        sharing: false,
    };
    let mut my_joined_at_ms: u64 = 0;
    let mut peers: HashMap<PeerId, PeerEntry> = HashMap::new();
    let mut pending_signals: Vec<(PeerId, SignalPayload, Instant)> = Vec::new();
    let mut seen_packets = SeenPackets::default();
    let mut buf: Vec<u8> = Vec::new();
    let mut connacked = false;
    let mut claimed = false;
    let mut joined = false;
    let start = Instant::now();
    let connack_deadline = start + CONNACK_TIMEOUT;
    let mut collect_deadline = start + CONNACK_TIMEOUT;
    let mut claim_deadline = start + CONNACK_TIMEOUT;
    let mut over_capacity_since: Option<Instant> = None;
    let mut liveness = Liveness::new(start);
    let mut heartbeat = tokio::time::interval(Duration::from_secs(3));
    heartbeat.tick().await;
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.tick().await;

    macro_rules! publish {
        ($topic:expr, $payload:expr, $retain:expr) => {{
            let packet = mqtt_publish_packet(next_id(), $topic, $payload, $retain);
            ws_tx.send(Message::Binary(packet.into())).await.is_ok()
        }};
    }
    macro_rules! publish_presence {
        () => {{
            let payload = serde_json::to_vec(&PresencePayload {
                peer: me.clone(),
                ts: now_secs(),
                joined_at_ms: my_joined_at_ms,
            })
            .unwrap_or_default();
            publish!(&presence_topic, &payload, true)
        }};
    }
    // 人数判定用の在室者一覧（fresh なものだけ、claim 順）。
    macro_rules! fresh_others {
        () => {{
            let mut others: Vec<(PeerId, u64)> = peers
                .values()
                .filter(|e| e.last_seen.elapsed() <= CAPACITY_FRESH)
                .map(|e| (e.info.peer_id.clone(), e.joined_at_ms))
                .collect();
            others.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
            others
        }};
    }

    'run: loop {
        let now = Instant::now();
        if !connacked && now >= connack_deadline {
            let _ = emit_critical(
                &in_tx,
                ServerMessage::Error {
                    code: "broker_timeout".into(),
                    message: "公開ブローカーから応答がありません".into(),
                },
            )
            .await;
            break;
        }
        // PINGRESP も presence も来ない半開き接続は切って再接続へ回す。
        if connacked && liveness.expired(now) {
            break;
        }
        // 入室 claim: retained presence を集めたら自分の presence を出す。
        if connacked && !claimed && now >= collect_deadline {
            if fresh_others!().len() >= MAX_PEERS_PER_ROOM {
                let _ = emit_critical(
                    &in_tx,
                    ServerMessage::Error {
                        code: "room_full".into(),
                        message: "部屋が満員です（最大8人）".into(),
                    },
                )
                .await;
                break;
            }
            my_joined_at_ms = now_ms();
            if !publish_presence!() {
                break;
            }
            claimed = true;
            claim_deadline = Instant::now() + CLAIM_RECHECK;
        }
        // claim 再確認: 同時入室で上限を超えたら後着（自分）が退出する。
        if claimed && !joined && now >= claim_deadline {
            let others = fresh_others!();
            if should_self_evict(&my_id, my_joined_at_ms, &others) {
                let _ = publish!(&presence_topic, &[], true);
                let _ = emit_critical(
                    &in_tx,
                    ServerMessage::Error {
                        code: "room_full".into(),
                        message: "部屋が満員です（最大8人）".into(),
                    },
                )
                .await;
                break;
            }
            joined = true;
            let mut existing: Vec<PeerInfo> = others
                .iter()
                .filter_map(|(id, _)| peers.get(id).map(|e| e.info.clone()))
                .collect();
            existing.truncate(MAX_PEERS_PER_ROOM - 1);
            if !emit_critical(
                &in_tx,
                ServerMessage::Joined {
                    peer_id: my_id.clone(),
                    room: kotori_protocol::RoomCode::parse(&room_code)
                        .expect("validated room code"),
                    peers: existing,
                },
            )
            .await
            {
                break;
            }
            // presence より先に届いていた signal のうち、既知の相手分を流す。
            let mut rest = Vec::new();
            for (from, payload, at) in pending_signals.drain(..) {
                if peers.contains_key(&from) {
                    if !emit(&in_tx, ServerMessage::Signal { from, payload }) {
                        break 'run;
                    }
                } else {
                    rest.push((from, payload, at));
                }
            }
            pending_signals = rest;
        }
        // 入室後に遅れて上限超えが判明した場合も、続いたら後着が退出する。
        if joined {
            let others = fresh_others!();
            if should_self_evict(&my_id, my_joined_at_ms, &others) {
                match over_capacity_since {
                    None => over_capacity_since = Some(now),
                    Some(since) if since.elapsed() >= OVER_CAPACITY_GRACE => {
                        let _ = publish!(&presence_topic, &[], true);
                        let _ = emit_critical(
                            &in_tx,
                            ServerMessage::Error {
                                code: "room_full".into(),
                                message: "部屋が満員のため退出しました（最大8人）".into(),
                            },
                        )
                        .await;
                        break;
                    }
                    _ => {}
                }
            } else {
                over_capacity_since = None;
            }
        }

        let wait = if !connacked {
            connack_deadline.saturating_duration_since(now)
        } else if !claimed {
            collect_deadline.saturating_duration_since(now)
        } else if !joined {
            claim_deadline.saturating_duration_since(now)
        } else if over_capacity_since.is_some() {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(5)
        }
        .max(Duration::from_millis(10));
        tokio::select! {
            incoming = tokio::time::timeout(wait, ws_rx.next()) => {
                let message = match incoming {
                    Err(_) => continue,
                    Ok(Some(Ok(message))) => message,
                    _ => break,
                };
                liveness.touch(Instant::now());
                let data = match message {
                    Message::Binary(data) => data,
                    Message::Ping(data) => {
                        if ws_tx.send(Message::Pong(data)).await.is_err() { break; }
                        continue;
                    }
                    Message::Close(_) => break,
                    _ => continue,
                };
                if data.len() > MAX_MQTT_BUFFER { break; }
                buf.extend_from_slice(&data);
                if buf.len() > MAX_MQTT_BUFFER { break; }
                while let Some(packet) = parse_packet(&mut buf) {
                    match packet {
                        MqttPacket::ConnAck(code) => {
                            if code != 0 {
                                let _ = emit_critical(&in_tx, ServerMessage::Error {
                                    code: "broker_refused".into(),
                                    message: format!(
                                        "公開ブローカーに接続を拒否されました (code {code})"
                                    ),
                                }).await;
                                break 'run;
                            }
                            if !connacked {
                                connacked = true;
                                let subscribe = mqtt_subscribe_packet(
                                    next_id(),
                                    &[presence_wildcard.as_str(), signal_wildcard.as_str()],
                                );
                                if ws_tx
                                    .send(Message::Binary(subscribe.into()))
                                    .await
                                    .is_err()
                                {
                                    break 'run;
                                }
                                // retained presence を集める猶予は購読後から数える。
                                collect_deadline = Instant::now() + COLLECT_PRESENCE;
                            }
                        }
                        MqttPacket::Other => {}
                        MqttPacket::Publish { topic, payload, packet_id, retain } => {
                            if let Some(id) = packet_id {
                                let ack = encode_packet(0x40, &id.to_be_bytes());
                                let _ = ws_tx.send(Message::Binary(ack.into())).await;
                                if !seen_packets.insert((id, topic.clone())) {
                                    continue; // QoS1 再送の重複
                                }
                            }
                            if payload.len() > MAX_SIGNAL_PAYLOAD {
                                continue;
                            }
                            if let Some(peer_id) = topic
                                .strip_prefix(&format!("{base}/presence/"))
                                .map(str::to_string)
                            {
                                if peer_id == my_id || !is_valid_peer_id(&peer_id) {
                                    continue;
                                }
                                if payload.is_empty() {
                                    if peers.remove(&peer_id).is_some()
                                        && joined
                                        && !emit(&in_tx, ServerMessage::PeerLeft { peer_id: peer_id.clone() })
                                    {
                                        break 'run;
                                    }
                                    pending_signals.retain(|(from, _, _)| from != &peer_id);
                                    continue;
                                }
                                let Ok(presence) =
                                    serde_json::from_slice::<PresencePayload>(&payload)
                                else { continue };
                                let Some((peer, claimed_at)) = validate_presence(
                                    &peer_id,
                                    &presence,
                                    retain,
                                    now_secs(),
                                    now_ms(),
                                ) else { continue };
                                if !peers.contains_key(&peer_id)
                                    && peers.len() >= MAX_TRACKED_PEERS
                                {
                                    continue;
                                }
                                // claim 時刻は初回を固定する（後から早めて
                                // 他人を後着扱いにできないように）。
                                let known = peers.get(&peer_id).map(|e| (e.info.clone(), e.joined_at_ms));
                                let joined_at_ms = known.as_ref().map(|(_, j)| *j).unwrap_or(claimed_at);
                                peers.insert(peer_id.clone(), PeerEntry {
                                    info: peer.clone(),
                                    last_seen: Instant::now(),
                                    joined_at_ms,
                                });
                                if joined {
                                    match known {
                                        None => {
                                            if !emit(&in_tx, ServerMessage::PeerJoined { peer: peer.clone() }) {
                                                break 'run;
                                            }
                                            let mut rest = Vec::new();
                                            for (from, payload, at) in pending_signals.drain(..) {
                                                if from == peer.peer_id {
                                                    if !emit(&in_tx, ServerMessage::Signal { from, payload }) {
                                                        break 'run;
                                                    }
                                                } else {
                                                    rest.push((from, payload, at));
                                                }
                                            }
                                            pending_signals = rest;
                                        }
                                        Some((old, _))
                                            if (old.muted != peer.muted
                                                || old.sharing != peer.sharing)
                                                && !emit(&in_tx, ServerMessage::PeerState {
                                                    peer_id: peer.peer_id.clone(),
                                                    muted: peer.muted,
                                                    sharing: peer.sharing,
                                                }) =>
                                        {
                                            break 'run;
                                        }
                                        _ => {}
                                    }
                                }
                            } else if parse_signal_topic(&base, &topic).is_some() {
                                let Ok(envelope) =
                                    serde_json::from_slice::<SignalEnvelope>(&payload)
                                else { continue };
                                let Some(from) =
                                    validate_signal(&base, &topic, &my_id, &envelope)
                                else { continue };
                                if joined && peers.contains_key(&from) {
                                    if !emit(&in_tx, ServerMessage::Signal {
                                        from,
                                        payload: envelope.payload,
                                    }) {
                                        break 'run;
                                    }
                                } else {
                                    push_pending(
                                        &mut pending_signals,
                                        from,
                                        envelope.payload,
                                        Instant::now(),
                                    );
                                }
                            }
                        }
                    }
                }
            }
            outgoing = out_rx.recv() => {
                let Some(msg) = outgoing else { break };
                match msg {
                    ClientMessage::Signal { to, payload } => {
                        // 宛先IDでトピックを細工できないよう検証する。
                        if !is_valid_peer_id(&to) || to == my_id {
                            continue;
                        }
                        let topic = format!("{base}/signal/{to}/{my_id}");
                        let body = serde_json::to_vec(&SignalEnvelope {
                            from: my_id.clone(),
                            payload,
                        }).unwrap_or_default();
                        if !publish!(&topic, &body, false) { break; }
                    }
                    ClientMessage::SetMute { muted } => {
                        me.muted = muted;
                        if claimed && !publish_presence!() { break; }
                    }
                    ClientMessage::SetSharing { sharing } => {
                        me.sharing = sharing;
                        if claimed && !publish_presence!() { break; }
                    }
                    ClientMessage::Leave => {
                        // retained presence を消して退出を伝える。
                        if claimed {
                            let _ = publish!(&presence_topic, &[], true);
                        }
                        let _ = ws_tx.send(Message::Binary(encode_packet(0xE0, &[]).into())).await;
                        break;
                    }
                    ClientMessage::Join { .. } | ClientMessage::Ping => {}
                }
            }
            _ = heartbeat.tick(), if claimed => {
                if !publish_presence!() { break; }
                // heartbeat が途絶えた相手は退出扱い（異常終了対策）。
                let stale: Vec<PeerId> = peers.iter()
                    .filter(|(_, e)| e.last_seen.elapsed() > PRESENCE_STALE)
                    .map(|(id, _)| id.clone())
                    .collect();
                for peer_id in stale {
                    peers.remove(&peer_id);
                    pending_signals.retain(|(from, _, _)| from != &peer_id);
                    if joined && !emit(&in_tx, ServerMessage::PeerLeft { peer_id }) {
                        break;
                    }
                }
                pending_signals.retain(|(_, _, at)| at.elapsed() < Duration::from_secs(10));
            }
            _ = ping.tick(), if connacked => {
                if liveness.expired(Instant::now()) { break; }
                if ws_tx.send(Message::Binary(encode_packet(0xC0, &[]).into())).await.is_err() {
                    break;
                }
            }
        }
    }
    let _ = ws_tx.close().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn presence(peer_id: &str, name: &str) -> PresencePayload {
        PresencePayload {
            peer: PeerInfo {
                peer_id: peer_id.into(),
                display_name: name.into(),
                muted: false,
                sharing: false,
            },
            ts: 1_000,
            joined_at_ms: 1_000_000,
        }
    }

    #[test]
    fn mqtt_publish_roundtrip() {
        let packet = mqtt_publish_packet(7, "kotori-call/v1/ABC/presence/p-1", b"hello", true);
        let mut buf = packet.clone();
        assert_eq!(
            parse_packet(&mut buf),
            Some(MqttPacket::Publish {
                topic: "kotori-call/v1/ABC/presence/p-1".into(),
                payload: b"hello".to_vec(),
                packet_id: Some(7),
                retain: true,
            })
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn mqtt_large_payload_and_partial_parse() {
        // SDP 相当の大きなペイロード（remaining length 2バイト以上）
        let payload = vec![b'x'; 5000];
        let packet = mqtt_publish_packet(9, "t/signal/p-2", &payload, false);
        let mut buf = packet[..100].to_vec();
        assert_eq!(parse_packet(&mut buf), None); // 途中では取り出さない
        buf.extend_from_slice(&packet[100..]);
        match parse_packet(&mut buf) {
            Some(MqttPacket::Publish { payload: got, .. }) => assert_eq!(got.len(), 5000),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn mqtt_connect_has_will() {
        let packet = mqtt_connect_packet("kotori-p-1", "kotori-call/v1/ABC/presence/p-1");
        assert_eq!(packet[0], 0x10);
        let text = String::from_utf8_lossy(&packet);
        assert!(text.contains("MQTT"));
        assert!(text.contains("kotori-call/v1/ABC/presence/p-1"));
    }

    #[test]
    fn presence_sender_id_must_match_topic() {
        // 自分のトピックに他人のIDを入れた presence は弾く。
        let spoof = presence("p-victim", "なりすまし");
        assert!(validate_presence("p-attacker", &spoof, false, 1_000, 1_000_000).is_none());
        // 一致すれば通る。
        let ok = presence("p-attacker", "あお");
        let (peer, joined) = validate_presence("p-attacker", &ok, false, 1_000, 1_000_000).unwrap();
        assert_eq!(peer.peer_id, "p-attacker");
        assert_eq!(joined, 1_000_000);
        // トピック細工（区切り・ワイルドカード）は弾く。
        assert!(!is_valid_peer_id("p-a/b"));
        assert!(!is_valid_peer_id("p-#"));
        assert!(!is_valid_peer_id("p-+"));
        // 古い retained と未来すぎる時刻は弾く。
        let old = presence("p-1", "あお");
        assert!(validate_presence("p-1", &old, true, 1_000 + 91, 1_000_000).is_none());
        assert!(validate_presence("p-1", &old, false, 1_000 - 301, 1_000_000).is_none());
        // 表示名が不正なら弾く。
        let bad_name = presence("p-1", "   ");
        assert!(validate_presence("p-1", &bad_name, false, 1_000, 1_000_000).is_none());
    }

    #[test]
    fn signal_sender_id_must_match_topic() {
        let base = "kotori-call/v1/ROOM";
        let envelope = SignalEnvelope {
            from: "p-victim".into(),
            payload: SignalPayload::Offer { sdp: "v=0".into() },
        };
        // 送信者階層が攻撃者なのに封筒が被害者ID → 弾く。
        assert!(validate_signal(
            base,
            &format!("{base}/signal/p-me/p-attacker"),
            "p-me",
            &envelope
        )
        .is_none());
        // 一致すれば通る。
        let ok = SignalEnvelope {
            from: "p-friend".into(),
            payload: SignalPayload::Offer { sdp: "v=0".into() },
        };
        assert_eq!(
            validate_signal(base, &format!("{base}/signal/p-me/p-friend"), "p-me", &ok),
            Some("p-friend".to_string())
        );
        // 自分宛てでない・自分から・旧形式（送信者階層なし）は弾く。
        assert!(validate_signal(
            base,
            &format!("{base}/signal/p-other/p-friend"),
            "p-me",
            &ok
        )
        .is_none());
        assert!(validate_signal(base, &format!("{base}/signal/p-me/p-me"), "p-me", &ok).is_none());
        assert!(validate_signal(base, &format!("{base}/signal/p-me"), "p-me", &ok).is_none());
    }

    #[test]
    fn capacity_race_latest_claim_evicts() {
        // 9人が同時 claim したら、最後の1人だけが退出判定になる。
        let claims: Vec<(PeerId, u64)> = (0..9)
            .map(|i| (format!("p-{i}"), 1_000 + i as u64))
            .collect();
        let evicting: Vec<&str> = claims
            .iter()
            .filter(|(id, joined)| {
                let others: Vec<(PeerId, u64)> =
                    claims.iter().filter(|(o, _)| o != id).cloned().collect();
                should_self_evict(id, *joined, &others)
            })
            .map(|(id, _)| id.as_str())
            .collect();
        assert_eq!(evicting, vec!["p-8"]);
        // 8人ちょうどなら誰も退出しない。
        let eight = &claims[..8];
        for (id, joined) in eight {
            let others: Vec<(PeerId, u64)> =
                eight.iter().filter(|(o, _)| o != id).cloned().collect();
            assert!(!should_self_evict(id, *joined, &others));
        }
        // 同着 claim は peer_id の大きい側が後着。
        let tied: Vec<(PeerId, u64)> = (0..9).map(|i| (format!("p-{i}"), 1_000)).collect();
        let others: Vec<(PeerId, u64)> = tied[..8].to_vec();
        assert!(should_self_evict("p-8", 1_000, &others));
        let others: Vec<(PeerId, u64)> = tied[1..].to_vec();
        assert!(!should_self_evict("p-0", 1_000, &others));
        // 旧クライアント（joined_at_ms=0）は先行者扱いで追い出されない。
        let mut others: Vec<(PeerId, u64)> = (0..7)
            .map(|i| (format!("p-{i}"), 1_000 + i as u64))
            .collect();
        others.push(("p-new".into(), 2_000));
        assert!(!should_self_evict("p-old", 0, &others));
        assert!(should_self_evict(
            "p-new",
            2_000,
            &others[..7]
                .iter()
                .cloned()
                .chain([("p-old".into(), 0)])
                .collect::<Vec<_>>()
        ));
    }

    #[test]
    fn liveness_expires_without_rx() {
        let start = Instant::now();
        let mut liveness = Liveness::new(start);
        assert!(!liveness.expired(start + RX_TIMEOUT - Duration::from_secs(1)));
        assert!(liveness.expired(start + RX_TIMEOUT + Duration::from_secs(1)));
        // 受信で延びる（PINGRESP や presence が来ている間は切らない）。
        liveness.touch(start + Duration::from_secs(20));
        assert!(!liveness
            .expired(start + Duration::from_secs(20) + RX_TIMEOUT - Duration::from_secs(1)));
    }

    #[test]
    fn pending_signals_are_bounded() {
        let mut pending = Vec::new();
        let now = Instant::now();
        for _ in 0..100 {
            push_pending(
                &mut pending,
                "p-flood".into(),
                SignalPayload::Offer { sdp: "v=0".into() },
                now,
            );
        }
        assert_eq!(pending.len(), MAX_PENDING_PER_SENDER);
        for i in 0..100 {
            push_pending(
                &mut pending,
                format!("p-{i}"),
                SignalPayload::Offer { sdp: "v=0".into() },
                now,
            );
        }
        assert!(pending.len() <= MAX_PENDING_SIGNALS);
    }

    #[test]
    fn seen_packets_bounded_fifo() {
        let mut seen = SeenPackets::default();
        assert!(seen.insert((1, "t".into())));
        assert!(!seen.insert((1, "t".into()))); // 重複
        for i in 0..2000u16 {
            seen.insert((i, "x".into()));
        }
        assert!(seen.set.len() <= 1024);
        // 最近のものは重複判定が効く。
        assert!(!seen.insert((1999, "x".into())));
    }
}
