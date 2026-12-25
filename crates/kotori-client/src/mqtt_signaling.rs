//! ログイン不要モードのシグナリング輸送。
//!
//! 公開 MQTT ブローカー（既定は EMQX の `broker.emqx.io`）を
//! WebSocket (WSS) 越しに使い、接続情報（SDP / ICE）だけを中継する。
//! アカウント登録もポート開放も要らない。音声・画面は WebRTC で直接届く。
//!
//! 部屋は秘密コード（20文字）を含むトピックで表す:
//! - `kotori-call/v1/<部屋コード>/presence/<peer_id>` … 在室情報（retained）
//! - `kotori-call/v1/<部屋コード>/signal/<宛先peer_id>` … SDP / ICE
//!
//! 公開ブローカーは学習・テスト用で稼働保証がなく、トピック名を知る人は
//! 中継内容（表示名・SDP内のIP等）を見られる。部屋コードが鍵なので
//! 招待文は友達以外に渡さないこと。切断時は MQTT の Will で
//! presence を消し、相手に退出として伝わる。

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use kotori_protocol::{
    is_public_signaling_url, ClientMessage, PeerId, PeerInfo, ServerMessage, SignalPayload,
    MAX_PEERS_PER_ROOM,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

use crate::WsStream;

/// シグナリング輸送（自前サーバー WS / 公開 MQTT 共通の見た目）。
pub struct Transport {
    pub incoming: mpsc::UnboundedReceiver<ServerMessage>,
    pub outgoing: mpsc::UnboundedSender<ClientMessage>,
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

/// 従来方式: kotori-signaling サーバーへ WebSocket 直結（LAN / Tailscale）。
async fn connect_direct(server_url: &str, join_msg: &ClientMessage) -> Result<Transport, String> {
    let (ws, _) = tokio_tungstenite::connect_async(server_url)
        .await
        .map_err(|e| format!("シグナリングサーバーへ接続できません: {e}"))?;
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<ClientMessage>();
    let join_msg = join_msg.clone();
    tokio::spawn(async move {
        let (mut ws_tx, mut ws_rx) = ws.split();
        if let Ok(text) = serde_json::to_string(&join_msg) {
            if ws_tx.send(Message::Text(text.into())).await.is_err() {
                return;
            }
        }
        loop {
            tokio::select! {
                incoming = ws_rx.next() => {
                    let Some(Ok(Message::Text(text))) = incoming else { break };
                    if let Ok(msg) = serde_json::from_str::<ServerMessage>(&text) {
                        if in_tx.send(msg).is_err() { break; }
                    }
                }
                outgoing = out_rx.recv() => {
                    let Some(msg) = outgoing else { break };
                    if let Ok(text) = serde_json::to_string(&msg) {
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

fn random_peer_id() -> PeerId {
    let mut bytes = [0u8; 8];
    let _ = getrandom::fill(&mut bytes);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("p-{hex}")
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

    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (out_tx, out_rx) = mpsc::unbounded_channel::<ClientMessage>();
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

async fn run_mqtt(
    ws: WsStream,
    room_code: String,
    display_name: String,
    in_tx: mpsc::UnboundedSender<ServerMessage>,
    mut out_rx: mpsc::UnboundedReceiver<ClientMessage>,
) {
    let my_id = random_peer_id();
    let base = format!("kotori-call/v1/{room_code}");
    let presence_topic = format!("{base}/presence/{my_id}");
    let presence_wildcard = format!("{base}/presence/+");
    let signal_topic = format!("{base}/signal/{my_id}");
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
    let mut peers: HashMap<PeerId, (PeerInfo, Instant)> = HashMap::new();
    let mut pending_signals: Vec<(PeerId, SignalPayload, Instant)> = Vec::new();
    let mut seen_packets: HashSet<(u16, String)> = HashSet::new();
    let mut buf: Vec<u8> = Vec::new();
    let mut joined = false;
    // retained presence を集める猶予。ここで先行ピアを確定してから自分を出す。
    let mut join_deadline = Instant::now() + Duration::from_secs(10);
    let mut connacked = false;
    let mut heartbeat = tokio::time::interval(Duration::from_secs(3));
    heartbeat.tick().await;
    let mut ping = tokio::time::interval(Duration::from_secs(20));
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
            })
            .unwrap_or_default();
            publish!(&presence_topic, &payload, true)
        }};
    }

    loop {
        // 入室確定（猶予経過後）: 満員ならエラー、そうでなければ自分を出して Joined。
        if !joined && connacked && Instant::now() >= join_deadline {
            let fresh: Vec<PeerInfo> = peers.values().map(|(p, _)| p.clone()).collect();
            if fresh.len() >= MAX_PEERS_PER_ROOM {
                let _ = in_tx.send(ServerMessage::Error {
                    code: "room_full".into(),
                    message: "部屋が満員です（最大8人）".into(),
                });
                break;
            }
            if !publish_presence!() {
                break;
            }
            joined = true;
            if in_tx
                .send(ServerMessage::Joined {
                    peer_id: my_id.clone(),
                    room: kotori_protocol::RoomCode::parse(&room_code)
                        .expect("validated room code"),
                    peers: fresh,
                })
                .is_err()
            {
                break;
            }
            // presence より先に届いていた signal を流す。
            for (from, payload, _) in pending_signals.drain(..) {
                let _ = in_tx.send(ServerMessage::Signal { from, payload });
            }
        }

        let wait = if joined {
            Duration::from_secs(5)
        } else {
            join_deadline.saturating_duration_since(Instant::now())
        };
        tokio::select! {
            incoming = tokio::time::timeout(wait, ws_rx.next()) => {
                let Ok(Some(Ok(message))) = incoming else {
                    if incoming.is_err() { continue; }
                    break;
                };
                let Message::Binary(data) = message else { continue };
                buf.extend_from_slice(&data);
                while let Some(packet) = parse_packet(&mut buf) {
                    match packet {
                        MqttPacket::ConnAck(code) => {
                            if code != 0 {
                                let _ = in_tx.send(ServerMessage::Error {
                                    code: "broker_refused".into(),
                                    message: format!(
                                        "公開ブローカーに接続を拒否されました (code {code})"
                                    ),
                                });
                                return;
                            }
                            if !connacked {
                                connacked = true;
                                let subscribe = mqtt_subscribe_packet(
                                    next_id(),
                                    &[presence_wildcard.as_str(), signal_topic.as_str()],
                                );
                                if ws_tx
                                    .send(Message::Binary(subscribe.into()))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                                // retained presence を集める猶予は購読後から数える。
                                join_deadline = Instant::now() + Duration::from_millis(1500);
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
                                if seen_packets.len() > 512 { seen_packets.clear(); }
                            }
                            if let Some(peer_id) = topic
                                .strip_prefix(&format!("{base}/presence/"))
                                .map(str::to_string)
                            {
                                if peer_id == my_id { continue; }
                                if payload.is_empty() {
                                    if peers.remove(&peer_id).is_some() && joined {
                                        let _ = in_tx.send(ServerMessage::PeerLeft { peer_id });
                                    }
                                    continue;
                                }
                                let Ok(presence) =
                                    serde_json::from_slice::<PresencePayload>(&payload)
                                else { continue };
                                // 古い retained（異常終了の残り）は無視する。
                                if retain && now_secs().saturating_sub(presence.ts) > 90 {
                                    continue;
                                }
                                let peer = presence.peer;
                                let known = peers.get(&peer.peer_id).map(|(p, _)| p.clone());
                                peers.insert(peer.peer_id.clone(), (peer.clone(), Instant::now()));
                                if joined {
                                    match known {
                                        None => {
                                            let _ = in_tx.send(ServerMessage::PeerJoined { peer: peer.clone() });
                                            let mut rest = Vec::new();
                                            for (from, payload, at) in pending_signals.drain(..) {
                                                if from == peer.peer_id {
                                                    let _ = in_tx.send(ServerMessage::Signal { from, payload });
                                                } else {
                                                    rest.push((from, payload, at));
                                                }
                                            }
                                            pending_signals = rest;
                                        }
                                        Some(old) if old.muted != peer.muted || old.sharing != peer.sharing => {
                                            let _ = in_tx.send(ServerMessage::PeerState {
                                                peer_id: peer.peer_id.clone(),
                                                muted: peer.muted,
                                                sharing: peer.sharing,
                                            });
                                        }
                                        _ => {}
                                    }
                                }
                            } else if topic == signal_topic {
                                let Ok(envelope) =
                                    serde_json::from_slice::<SignalEnvelope>(&payload)
                                else { continue };
                                if !joined || !peers.contains_key(&envelope.from) {
                                    pending_signals.push((envelope.from, envelope.payload, Instant::now()));
                                } else {
                                    let _ = in_tx.send(ServerMessage::Signal {
                                        from: envelope.from,
                                        payload: envelope.payload,
                                    });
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
                        let topic = format!("{base}/signal/{to}");
                        let body = serde_json::to_vec(&SignalEnvelope {
                            from: my_id.clone(),
                            payload,
                        }).unwrap_or_default();
                        if !publish!(&topic, &body, false) { break; }
                    }
                    ClientMessage::SetMute { muted } => {
                        me.muted = muted;
                        if joined && !publish_presence!() { break; }
                    }
                    ClientMessage::SetSharing { sharing } => {
                        me.sharing = sharing;
                        if joined && !publish_presence!() { break; }
                    }
                    ClientMessage::Leave => {
                        // retained presence を消して退出を伝える。
                        let _ = publish!(&presence_topic, &[], true);
                        let _ = ws_tx.send(Message::Binary(encode_packet(0xE0, &[]).into())).await;
                        break;
                    }
                    ClientMessage::Join { .. } | ClientMessage::Ping => {}
                }
            }
            _ = heartbeat.tick(), if joined => {
                if !publish_presence!() { break; }
                // heartbeat が途絶えた相手は退出扱い（異常終了対策）。
                let stale: Vec<PeerId> = peers.iter()
                    .filter(|(_, (_, at))| at.elapsed() > Duration::from_secs(80))
                    .map(|(id, _)| id.clone())
                    .collect();
                for peer_id in stale {
                    peers.remove(&peer_id);
                    let _ = in_tx.send(ServerMessage::PeerLeft { peer_id });
                }
                pending_signals.retain(|(_, _, at)| at.elapsed() < Duration::from_secs(10));
            }
            _ = ping.tick() => {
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
}
