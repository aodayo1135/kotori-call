//! Kotori Call クライアント共通層（Windows / Android 共通）。
//!
//! - シグナリングサーバーへ WebSocket 接続し、部屋へ入る
//! - 参加者全員と WebRTC P2P mesh でつながる（後から入った側が offer）
//! - 音声は Opus 48kHz モノラル 32kbps、画面は H.264 最大60fps
//!
//! UI 側は [`CallHandle`] へ PCM / BGRA フレームを渡し、
//! [`CallEvent`] で相手の音声・画面・参加者変化を受け取るだけ。

pub mod ice;
pub mod media;
pub mod mqtt_signaling;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kotori_core::session::{CallSession, OfferRule, SessionAction};
use kotori_core::{DeviceTier, ScreenShareProfile, SpeakingDetector};
use kotori_protocol::{ClientMessage, PeerId, PeerInfo, ServerMessage, SignalPayload};
use media::{FramePacer, H264Depacketizer, H264Encoder, OpusDecoder, OpusEncoder};
use tokio::sync::{mpsc, oneshot};
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264, MIME_TYPE_OPUS};
use webrtc::api::APIBuilder;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp_transceiver::rtp_codec::{RTCRtpCodecCapability, RTPCodecType};
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;
use webrtc::track::track_local::TrackLocal;

pub use kotori_core::ScreenShareProfile as ShareProfile;

/// 接続設定。ICE サーバー既定は STUN + TURN 中継（直接つながらない
/// NAT 同士でも通話できるよう、TURN を最後の手段として含める）。
#[derive(Debug, Clone)]
pub struct CallConfig {
    pub ice_servers: Vec<ice::IceServer>,
    pub tier: DeviceTier,
}

impl Default for CallConfig {
    fn default() -> Self {
        Self {
            ice_servers: ice::default_ice_servers(),
            tier: DeviceTier::Modest,
        }
    }
}

/// UI へ通知する出来事。
#[derive(Debug)]
pub enum CallEvent {
    Joined {
        peer_id: PeerId,
        peers: Vec<PeerInfo>,
    },
    PeerJoined(PeerInfo),
    PeerLeft(PeerId),
    PeerState(PeerInfo),
    /// 相手の音声（48kHz モノラル PCM、20ms分）。
    RemoteAudio {
        from: PeerId,
        pcm: Vec<i16>,
    },
    /// 相手の画面（H.264 Annex B、1フレーム分）。
    RemoteVideo {
        from: PeerId,
        annexb: Vec<u8>,
    },
    PeerConnected(PeerId),
    /// 自分のマイク入力から判定した発話状態（ミュート中は常に false）。
    SelfSpeaking(bool),
    /// 自分のマイク音量 0.0〜1.0（音量メーター用、約10回/秒、ミュート中は0）。
    SelfLevel(f32),
    /// 相手から届いた音声から判定した発話状態。
    PeerSpeaking {
        peer_id: PeerId,
        speaking: bool,
    },
    Error(String),
    /// シグナリングが切れた。自動で再接続を試みる（attempt回目、delay秒後）。
    Reconnecting {
        attempt: u32,
        delay_secs: u64,
    },
    Disconnected,
}

/// コマンドキューの上限。音声20msフレーム換算で約1秒分。
/// 溢れたメディアは古い滞留を送るより落とす方が通話として正しい。
const COMMAND_CAPACITY: usize = 64;
/// イベントキューの上限（UI が詰まってもメモリを食い潰さない）。
const EVENT_CAPACITY: usize = 256;
/// 1回に受け付ける PCM の上限（48kHz で0.5秒分。超えたら新しい方を残す）。
const MAX_PCM_SAMPLES: usize = 48_000 / 2;
/// PCM バッファの上限（20ms×10フレーム＝200ms。超えたら古い方を捨てる）。
const MAX_PCM_BUFFER_SAMPLES: usize = media::OPUS_FRAME_SAMPLES * 10;
/// 画面フレームの寸法上限（8K）。
const MAX_SCREEN_PIXELS: u64 = 7680 * 4320;

enum Command {
    SetMuted(bool),
    SetSharing(bool, ScreenShareProfile),
    AudioPcm {
        pcm: Vec<i16>,
        generation: u64,
    },
    ScreenBgra {
        data: Vec<u8>,
        width: u32,
        height: u32,
        generation: u64,
    },
    Leave,
}

/// ミュート／共有停止をキュー越しでも即効かせるための共有ゲート。
///
/// コマンドキューに音声が滞留していても、`set_muted` はまずここを
/// 更新して世代を進める。滞留中の旧世代の音声は、処理時点で
/// 世代不一致として捨てられるので、ミュート後に古い音声が送られない。
/// 制御コマンド自体がキュー溢れで落ちても、actor がこの状態へ同期する。
struct MediaGate {
    muted: AtomicBool,
    sharing: AtomicBool,
    leave: AtomicBool,
    audio_generation: AtomicU64,
    screen_generation: AtomicU64,
    sharing_profile: Mutex<ScreenShareProfile>,
}

impl MediaGate {
    fn new(profile: ScreenShareProfile) -> Self {
        Self {
            muted: AtomicBool::new(false),
            sharing: AtomicBool::new(false),
            leave: AtomicBool::new(false),
            audio_generation: AtomicU64::new(0),
            screen_generation: AtomicU64::new(0),
            sharing_profile: Mutex::new(profile),
        }
    }
}

/// 通話中の操作ハンドル。イベントは `events` から受け取る。
pub struct CallHandle {
    cmd: mpsc::Sender<Command>,
    gate: Arc<MediaGate>,
    pub events: mpsc::Receiver<CallEvent>,
    pub peer_id: PeerId,
    pub peers: Vec<PeerInfo>,
}

impl CallHandle {
    pub fn set_muted(&self, muted: bool) {
        // 先にゲートを閉じて世代を進める（滞留音声を無効化）。
        self.gate.muted.store(muted, Ordering::SeqCst);
        self.gate.audio_generation.fetch_add(1, Ordering::SeqCst);
        let _ = self.cmd.try_send(Command::SetMuted(muted));
    }

    pub fn set_sharing(&self, sharing: bool, profile: ScreenShareProfile) {
        self.gate.sharing.store(sharing, Ordering::SeqCst);
        self.gate.screen_generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut slot) = self.gate.sharing_profile.lock() {
            *slot = profile;
        }
        let _ = self.cmd.try_send(Command::SetSharing(sharing, profile));
    }

    /// マイク PCM（48kHz モノラル）を渡す。20ms 単位に切って送る。
    /// ミュート中・キュー満杯のときは送らずに落とす。
    pub fn send_audio_pcm(&self, mut pcm: Vec<i16>) {
        if self.gate.muted.load(Ordering::SeqCst) {
            return;
        }
        if pcm.len() > MAX_PCM_SAMPLES {
            pcm.drain(..pcm.len() - MAX_PCM_SAMPLES);
        }
        let generation = self.gate.audio_generation.load(Ordering::SeqCst);
        let _ = self.cmd.try_send(Command::AudioPcm { pcm, generation });
    }

    /// 画面フレーム（BGRA）を渡す。60fps 上限で間引かれる。
    /// 共有停止中・寸法不正・キュー満杯のときは落とす。
    pub fn send_screen_bgra(&self, data: Vec<u8>, width: u32, height: u32) {
        if !self.gate.sharing.load(Ordering::SeqCst) {
            return;
        }
        let pixels = width as u64 * height as u64;
        if pixels == 0
            || pixels > MAX_SCREEN_PIXELS
            || (data.len() as u64) < pixels * 4
            || data.len() as u64 > MAX_SCREEN_PIXELS * 4
        {
            return;
        }
        let generation = self.gate.screen_generation.load(Ordering::SeqCst);
        let _ = self.cmd.try_send(Command::ScreenBgra {
            data,
            width,
            height,
            generation,
        });
    }

    pub fn leave(&self) {
        self.gate.leave.store(true, Ordering::SeqCst);
        let _ = self.cmd.try_send(Command::Leave);
    }
}

/// 部屋に入る。`server_url` は次のどちらか:
/// - `mqtts://broker.emqx.io:8084/mqtt` … ログイン不要モード（公開ブローカー）
/// - `ws://host:8080/ws` … 自前/LAN/Tailscale のシグナリングサーバー
pub async fn join_room(
    server_url: &str,
    room_code: &str,
    display_name: &str,
    config: CallConfig,
) -> Result<CallHandle, String> {
    let join_msg = CallSession::join_message(room_code, display_name).map_err(|e| e.to_string())?;
    let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CAPACITY);
    let (event_tx, event_rx) = mpsc::channel(EVENT_CAPACITY);
    let gate = Arc::new(MediaGate::new(config.tier.initial_profile()));
    let (joined_tx, joined_rx) = oneshot::channel();
    tokio::spawn(run_actor(
        server_url.to_string(),
        join_msg,
        config,
        cmd_rx,
        event_tx,
        joined_tx,
        gate.clone(),
    ));
    let (peer_id, peers) = tokio::time::timeout(Duration::from_secs(20), joined_rx)
        .await
        .map_err(|_| "入室がタイムアウトしました".to_string())?
        .map_err(|_| "接続が切れました".to_string())??;
    Ok(CallHandle {
        cmd: cmd_tx,
        gate,
        events: event_rx,
        peer_id,
        peers,
    })
}

struct PeerConn {
    pc: Arc<RTCPeerConnection>,
    audio_track: Arc<TrackLocalStaticSample>,
    video_track: Arc<TrackLocalStaticSample>,
    remote_set: bool,
    pending_ice: Vec<RTCIceCandidateInit>,
    write_error_reported: bool,
    /// こちらが offer 側か（ICE restart は offer 側だけが行う）。
    is_offerer: bool,
    restart_attempts: u32,
    last_restart_at: Option<Instant>,
    /// ICE/PC が Disconnected になった時刻（半開き検出用）。
    disconnected_since: Option<Instant>,
    /// ICE restart が必要（Failed 通知済み）。
    restart_due: bool,
}

/// PeerConnection のコールバックからメインループへの通知口。
#[derive(Clone)]
struct PeerNotify {
    ice_failed: mpsc::Sender<PeerId>,
    connected: mpsc::Sender<PeerId>,
    disconnected: mpsc::Sender<PeerId>,
}

/// PCM バッファへ上限付きで積む。超えたら古いサンプルを捨てる
/// （滞留した古い音声を後から送らない）。
fn push_pcm_capped(buffer: &mut Vec<i16>, pcm: &[i16]) {
    buffer.extend_from_slice(pcm);
    if buffer.len() > MAX_PCM_BUFFER_SAMPLES {
        let excess = buffer.len() - MAX_PCM_BUFFER_SAMPLES;
        buffer.drain(..excess);
    }
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// 再接続の待ち時間（秒）。1→2→4→8→15で頭打ち。
fn reconnect_delay_secs(attempt: u32) -> u64 {
    (1u64 << attempt.saturating_sub(1).min(4)).min(15)
}

/// PCM の音量 0.0〜1.0（RMS、会話で見やすいよう平方根カーブ）。
fn pcm_level(pcm: &[i16]) -> f32 {
    if pcm.is_empty() {
        return 0.0;
    }
    let mean_sq = pcm
        .iter()
        .map(|&s| {
            let v = s as f32 / i16::MAX as f32;
            v * v
        })
        .sum::<f32>()
        / pcm.len() as f32;
    mean_sq.sqrt().sqrt().clamp(0.0, 1.0)
}

async fn run_actor(
    server_url: String,
    join_msg: ClientMessage,
    config: CallConfig,
    mut cmd_rx: mpsc::Receiver<Command>,
    events: mpsc::Sender<CallEvent>,
    joined_tx: oneshot::Sender<Result<(PeerId, Vec<PeerInfo>), String>>,
    gate: Arc<MediaGate>,
) {
    let api = match build_api() {
        Ok(api) => Arc::new(api),
        Err(e) => {
            let _ = joined_tx.send(Err(e));
            return;
        }
    };

    let mut joined_tx = Some(joined_tx);
    let mut muted = false;
    let mut sharing = false;
    let mut pacer = FramePacer::new(config.tier.initial_profile());
    let mut opus_enc = OpusEncoder::new().ok();
    let mut self_speaking = SpeakingDetector::new();
    let mut pcm_buffer: Vec<i16> = Vec::new();
    let mut h264_enc: Option<H264Encoder> = None;
    let mut last_level_at = Instant::now() - Duration::from_secs(1);
    let mut attempt: u32 = 0;

    // 切断したら同じ部屋へ自動で再入室する（Wi-Fi の瞬断対策）。
    'reconnect: loop {
        let transport = match mqtt_signaling::connect(&server_url, &join_msg).await {
            Ok(transport) => transport,
            Err(e) => {
                if let Some(tx) = joined_tx.take() {
                    let _ = tx.send(Err(e));
                    return;
                }
                attempt += 1;
                let delay = reconnect_delay_secs(attempt);
                let _ = events.try_send(CallEvent::Reconnecting {
                    attempt,
                    delay_secs: delay,
                });
                if wait_or_leave(
                    &mut cmd_rx,
                    &mut muted,
                    &mut sharing,
                    &mut pacer,
                    delay,
                    &gate,
                )
                .await
                {
                    break 'reconnect;
                }
                continue 'reconnect;
            }
        };
        let mqtt_signaling::Transport {
            incoming: mut in_rx,
            outgoing: out_tx,
        } = transport;

        let mut session = CallSession::new();
        if mqtt_signaling::is_public_url(&server_url) {
            // 公開ブローカーは入室順が保証されないので ID 順で offer を決める。
            session.set_offer_rule(OfferRule::SmallerPeerId);
        }
        let mut peers: HashMap<PeerId, PeerConn> = HashMap::new();
        let (ice_tx, mut ice_rx) = mpsc::channel::<(PeerId, SignalPayload)>(256);
        let (failed_tx, mut failed_rx) = mpsc::channel::<PeerId>(64);
        let (connected_tx, mut connected_rx) = mpsc::channel::<PeerId>(64);
        let (disconnected_tx, mut disconnected_rx) = mpsc::channel::<PeerId>(64);
        let notify = PeerNotify {
            ice_failed: failed_tx,
            connected: connected_tx,
            disconnected: disconnected_tx,
        };
        // 半開き検出・ゲート同期用の定期 tick。
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.tick().await;
        let mut join_rejected = false;
        let mut leave_requested = false;

        loop {
            // 制御コマンドがキュー溢れで落ちても、ゲート状態へ同期する。
            // （ミュート自体は世代ゲートで即効いている）
            let gate_muted = gate.muted.load(Ordering::SeqCst);
            if gate_muted != muted {
                muted = gate_muted;
                if muted {
                    pcm_buffer.clear();
                }
                if let Some(msg) = session.set_muted(muted) {
                    let _ = out_tx.try_send(msg);
                }
            }
            let gate_sharing = gate.sharing.load(Ordering::SeqCst);
            if gate_sharing != sharing {
                sharing = gate_sharing;
                if let Ok(profile) = gate.sharing_profile.lock() {
                    pacer.set_profile(*profile);
                }
                if let Some(msg) = session.set_sharing(sharing) {
                    let _ = out_tx.try_send(msg);
                }
            }
            if gate.leave.load(Ordering::SeqCst) {
                leave_requested = true;
                let msg = session.leave();
                let _ = out_tx.try_send(msg);
                break;
            }
            tokio::select! {
                incoming = in_rx.recv() => {
                    let Some(msg) = incoming else { break };
                    if let ServerMessage::Joined { peer_id, peers: existing, .. } = &msg {
                        attempt = 0;
                        if let Some(tx) = joined_tx.take() {
                            let _ = tx.send(Ok((peer_id.clone(), existing.clone())));
                        }
                        let _ = events.try_send(CallEvent::Joined {
                            peer_id: peer_id.clone(),
                            peers: existing.clone(),
                        });
                        // 再入室時はミュート/共有状態を相手へ伝え直す。
                        if muted {
                            if let Some(m) = session.set_muted(true) {
                                let _ = out_tx.try_send(m);
                            }
                        }
                        if sharing {
                            if let Some(m) = session.set_sharing(true) {
                                let _ = out_tx.try_send(m);
                            }
                        }
                    }
                    if let ServerMessage::Error { code, message } = &msg {
                        if let Some(tx) = joined_tx.take() {
                            let _ = tx.send(Err(message.clone()));
                            join_rejected = true;
                        } else if code == "room_full" {
                            // 入室後に人数上限で退出させられた場合。
                            // 自動再接続すると満員の部屋へ入り直して
                            // 退出を繰り返すので、ここで終了する。
                            join_rejected = true;
                        }
                    }
                    if std::env::var("KOTORI_DEBUG").is_ok() {
                        eprintln!("[client] server msg: {msg:?}");
                    }
                    for action in session.handle(msg) {
                        handle_action(
                            action, &api, &config, &mut peers, &ice_tx, &notify, &events, &out_tx,
                        ).await;
                    }
                    if join_rejected { break; }
                }
                Some((to, payload)) = ice_rx.recv() => {
                    let msg = ClientMessage::Signal { to, payload };
                    let _ = out_tx.try_send(msg);
                }
                Some(peer_id) = connected_rx.recv() => {
                    if let Some(peer) = peers.get_mut(&peer_id) {
                        peer.restart_attempts = 0;
                        peer.write_error_reported = false;
                        peer.disconnected_since = None;
                        peer.restart_due = false;
                    }
                }
                Some(peer_id) = disconnected_rx.recv() => {
                    // Disconnected は一時的なことがあるので即 restart せず、
                    // tick 側で一定時間続いたら半開きとして張り直す。
                    if let Some(peer) = peers.get_mut(&peer_id) {
                        if peer.disconnected_since.is_none() {
                            peer.disconnected_since = Some(Instant::now());
                        }
                    }
                }
                Some(peer_id) = failed_rx.recv() => {
                    if let Some(peer) = peers.get_mut(&peer_id) {
                        peer.restart_due = true;
                        if peer.disconnected_since.is_none() {
                            peer.disconnected_since = Some(Instant::now());
                        }
                    }
                }
                _ = tick.tick() => {
                    // ICE restart が必要なピアを処理する:
                    // - Failed 通知済み
                    // - Disconnected が10秒以上続く（半開き）
                    // - 3回失敗後30秒経過（回線復旧時の再試行）
                    let targets: Vec<PeerId> = peers.iter()
                        .filter(|(_, peer)| {
                            peer.restart_due
                                || peer.disconnected_since
                                    .is_some_and(|at| at.elapsed() >= Duration::from_secs(10))
                        })
                        .map(|(id, _)| id.clone())
                        .collect();
                    for peer_id in targets {
                        maybe_restart(&peer_id, &mut peers, &events, &out_tx).await;
                    }
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(Command::SetMuted(m)) => {
                            muted = m;
                            if m {
                                pcm_buffer.clear();
                                if let Some(speaking) = self_speaking.reset() {
                                    let _ = events.try_send(CallEvent::SelfSpeaking(speaking));
                                }
                                let _ = events.try_send(CallEvent::SelfLevel(0.0));
                            }
                            if let Some(msg) = session.set_muted(m) {
                                let _ = out_tx.try_send(msg);
                            }
                        }
                        Some(Command::SetSharing(s, profile)) => {
                            sharing = s;
                            pacer.set_profile(profile);
                            if s && h264_enc.as_ref().map(|e| e.profile()) != Some(pacer.profile()) {
                                h264_enc = H264Encoder::new(pacer.profile()).ok();
                            }
                            if let Some(msg) = session.set_sharing(s) {
                                let _ = out_tx.try_send(msg);
                            }
                        }
                        Some(Command::AudioPcm { pcm, generation }) => {
                            // ミュート前にキューへ滞留していた音声は世代不一致で捨てる。
                            if muted
                                || gate.muted.load(Ordering::SeqCst)
                                || generation != gate.audio_generation.load(Ordering::SeqCst)
                            {
                                if let Some(speaking) = self_speaking.reset() {
                                    let _ = events.try_send(CallEvent::SelfSpeaking(speaking));
                                }
                                continue;
                            }
                            if last_level_at.elapsed() >= Duration::from_millis(100) {
                                last_level_at = Instant::now();
                                let _ = events.try_send(CallEvent::SelfLevel(pcm_level(&pcm)));
                            }
                            if let Some(speaking) = self_speaking.observe(&pcm) {
                                let _ = events.try_send(CallEvent::SelfSpeaking(speaking));
                            }
                            if peers.is_empty() { continue; }
                            push_pcm_capped(&mut pcm_buffer, &pcm);
                            while pcm_buffer.len() >= media::OPUS_FRAME_SAMPLES {
                                // 送信待ちの間にミュートされたら残りを捨てる。
                                if gate.muted.load(Ordering::SeqCst)
                                    || generation != gate.audio_generation.load(Ordering::SeqCst)
                                {
                                    pcm_buffer.clear();
                                    break;
                                }
                                let frame: Vec<i16> = pcm_buffer.drain(..media::OPUS_FRAME_SAMPLES).collect();
                                let Some(enc) = opus_enc.as_mut() else { pcm_buffer.clear(); break };
                                let Ok(packet) = enc.encode(&frame) else { continue };
                                let sample = webrtc::media::Sample {
                                    data: bytes::Bytes::from(packet),
                                    duration: Duration::from_millis(20),
                                    ..Default::default()
                                };
                                for peer in peers.values_mut() {
                                    if let Err(e) = peer.audio_track.write_sample(&sample).await {
                                        if !peer.write_error_reported {
                                            peer.write_error_reported = true;
                                            let _ = events.try_send(CallEvent::Error(format!(
                                                "音声送信エラー: {e}"
                                            )));
                                        }
                                    }
                                }
                            }
                        }
                        Some(Command::ScreenBgra { data, width, height, generation }) => {
                            // 共有停止前に滞留していたフレームは捨てる。
                            if !sharing
                                || !gate.sharing.load(Ordering::SeqCst)
                                || generation != gate.screen_generation.load(Ordering::SeqCst)
                                || peers.is_empty()
                            { continue; }
                            if !pacer.should_send(Instant::now()) { continue; }
                            if h264_enc.as_ref().map(|e| e.profile()) != Some(pacer.profile()) {
                                h264_enc = H264Encoder::new(pacer.profile()).ok();
                            }
                            let Some(enc) = h264_enc.as_mut() else { continue };
                            match enc.encode_bgra(&data, width, height) {
                                Ok(annexb) if !annexb.is_empty()
                                    && gate.sharing.load(Ordering::SeqCst)
                                    && generation == gate.screen_generation.load(Ordering::SeqCst) => {
                                    let sample = webrtc::media::Sample {
                                        data: bytes::Bytes::from(annexb),
                                        duration: Duration::from_secs_f64(
                                            1.0 / pacer.profile().max_fps as f64,
                                        ),
                                        ..Default::default()
                                    };
                                    for peer in peers.values_mut() {
                                        if let Err(e) = peer.video_track.write_sample(&sample).await {
                                            if !peer.write_error_reported {
                                                peer.write_error_reported = true;
                                                let _ = events.try_send(CallEvent::Error(format!(
                                                    "画面送信エラー: {e}"
                                                )));
                                            }
                                        }
                                    }
                                }
                                Ok(_) => {}
                                Err(e) => { let _ = events.try_send(CallEvent::Error(e)); }
                            }
                        }
                        Some(Command::Leave) | None => {
                            leave_requested = true;
                            let msg = session.leave();
                            let _ = out_tx.try_send(msg);
                            break;
                        }
                    }
                }
            }
        }

        for (_, peer) in peers.drain() {
            let _ = peer.pc.close().await;
        }
        drop(out_tx);
        drop(in_rx);

        if leave_requested || join_rejected {
            break 'reconnect;
        }
        if joined_tx.is_some() {
            // 一度も入室できていない切断は、入室失敗として返す。
            if let Some(tx) = joined_tx.take() {
                let _ = tx.send(Err("接続が切れました".into()));
            }
            return;
        }
        // 入室後の切断: 自動再接続へ。
        pcm_buffer.clear();
        if let Some(speaking) = self_speaking.reset() {
            let _ = events.try_send(CallEvent::SelfSpeaking(speaking));
        }
        let _ = events.try_send(CallEvent::SelfLevel(0.0));
        attempt += 1;
        let delay = reconnect_delay_secs(attempt);
        let _ = events.try_send(CallEvent::Reconnecting {
            attempt,
            delay_secs: delay,
        });
        if wait_or_leave(
            &mut cmd_rx,
            &mut muted,
            &mut sharing,
            &mut pacer,
            delay,
            &gate,
        )
        .await
        {
            break 'reconnect;
        }
    }

    let _ = events.try_send(CallEvent::Disconnected);
}

/// ICE が失敗／長時間 Disconnected のピアを張り直す。
/// offer 側だけが ICE restart し、最大3回・5秒間隔。
/// 3回失敗しても30秒後に再試行する（回線が戻れば復旧できるように）。
/// answer 側は相手の再 offer を待つ。
async fn maybe_restart(
    peer_id: &PeerId,
    peers: &mut HashMap<PeerId, PeerConn>,
    events: &mpsc::Sender<CallEvent>,
    out_tx: &mpsc::Sender<ClientMessage>,
) {
    let Some(peer) = peers.get_mut(peer_id) else {
        return;
    };
    if !peer.is_offerer {
        return;
    }
    if peer.restart_attempts >= 3 {
        match peer.last_restart_at {
            Some(at) if at.elapsed() >= Duration::from_secs(30) => {
                peer.restart_attempts = 0;
            }
            _ => {
                if peer.restart_due {
                    peer.restart_due = false;
                    let _ = events.try_send(CallEvent::Error(
                        "相手と接続できませんでした。回線を変えるか、入り直してみてね".to_string(),
                    ));
                }
                return;
            }
        }
    }
    if peer
        .last_restart_at
        .is_some_and(|at| at.elapsed() < Duration::from_secs(5))
    {
        return; // 間隔を空ける。tick が再度呼ぶ。
    }
    peer.restart_attempts += 1;
    peer.last_restart_at = Some(Instant::now());
    peer.restart_due = false;
    peer.disconnected_since = None;
    let attempt = peer.restart_attempts;
    let _ = events.try_send(CallEvent::Error(format!(
        "接続を張り直しています…（{attempt}/3）"
    )));
    let options = webrtc::peer_connection::offer_answer_options::RTCOfferOptions {
        ice_restart: true,
        ..Default::default()
    };
    match peer.pc.create_offer(Some(options)).await {
        Ok(offer) => {
            let sdp = offer.sdp.clone();
            if peer.pc.set_local_description(offer).await.is_ok() {
                send_signal(out_tx, peer_id, SignalPayload::Offer { sdp }).await;
            }
        }
        Err(e) => {
            let _ = events.try_send(CallEvent::Error(format!("再接続に失敗しました: {e}")));
        }
    }
}

/// 再接続の待ち時間。Leave が来たら true。ミュート/共有の変更は覚えておく。
async fn wait_or_leave(
    cmd_rx: &mut mpsc::Receiver<Command>,
    muted: &mut bool,
    sharing: &mut bool,
    pacer: &mut FramePacer,
    delay_secs: u64,
    gate: &MediaGate,
) -> bool {
    let deadline = tokio::time::sleep(Duration::from_secs(delay_secs));
    tokio::pin!(deadline);
    loop {
        // メディアは捨て、制御状態はゲートから同期する。
        *muted = gate.muted.load(Ordering::SeqCst);
        *sharing = gate.sharing.load(Ordering::SeqCst);
        if gate.leave.load(Ordering::SeqCst) {
            return true;
        }
        tokio::select! {
            _ = &mut deadline => return gate.leave.load(Ordering::SeqCst),
            cmd = cmd_rx.recv() => match cmd {
                Some(Command::Leave) | None => return true,
                Some(Command::SetSharing(_, profile)) => {
                    pacer.set_profile(profile);
                }
                _ => {}
            }
        }
    }
}

fn build_api() -> Result<webrtc::api::API, String> {
    let mut media_engine = MediaEngine::default();
    media_engine
        .register_default_codecs()
        .map_err(|e| e.to_string())?;
    let registry = register_default_interceptors(Registry::new(), &mut media_engine)
        .map_err(|e| e.to_string())?;
    // mDNS 候補は名前解決できない環境で接続を遅らせるため無効化し、
    // 実IPの host / srflx 候補でつなぐ（軽さ・確実さ優先）。
    let mut setting_engine = webrtc::api::setting_engine::SettingEngine::default();
    setting_engine.set_ice_multicast_dns_mode(webrtc::ice::mdns::MulticastDnsMode::Disabled);
    // 同じPC同士（2窓テスト等）でもつながるよう loopback 候補も含める。
    setting_engine.set_include_loopback_candidate(true);
    // 半開き検出: 無通信5秒で Disconnected、さらに15秒で Failed。
    // keepalive は2秒間隔（メディアが流れていれば送らない）。
    setting_engine.set_ice_timeouts(
        Some(Duration::from_secs(5)),
        Some(Duration::from_secs(15)),
        Some(Duration::from_secs(2)),
    );
    Ok(APIBuilder::new()
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_setting_engine(setting_engine)
        .build())
}

#[allow(clippy::too_many_arguments)]
async fn handle_action(
    action: SessionAction,
    api: &Arc<webrtc::api::API>,
    config: &CallConfig,
    peers: &mut HashMap<PeerId, PeerConn>,
    ice_tx: &mpsc::Sender<(PeerId, SignalPayload)>,
    notify: &PeerNotify,
    events: &mpsc::Sender<CallEvent>,
    out_tx: &mpsc::Sender<ClientMessage>,
) {
    match action {
        SessionAction::CreateOffer { to } => {
            if let Err(e) =
                start_offer(api, config, peers, ice_tx, notify, events, out_tx, &to).await
            {
                let _ = events.try_send(CallEvent::Error(e));
            }
        }
        SessionAction::DeliverSignal { from, payload } => {
            if let Err(e) = deliver_signal(
                api, config, peers, ice_tx, notify, events, out_tx, &from, payload,
            )
            .await
            {
                let _ = events.try_send(CallEvent::Error(e));
            }
        }
        SessionAction::PeerJoined { peer } => {
            let _ = events.try_send(CallEvent::PeerJoined(peer));
        }
        SessionAction::ClosePeer { peer_id } => {
            if let Some(peer) = peers.remove(&peer_id) {
                let _ = peer.pc.close().await;
            }
            let _ = events.try_send(CallEvent::PeerLeft(peer_id));
        }
        SessionAction::PeerStateChanged { peer } => {
            let _ = events.try_send(CallEvent::PeerState(peer));
        }
        SessionAction::ShowError { message } => {
            let _ = events.try_send(CallEvent::Error(message));
        }
    }
}

async fn create_peer(
    api: &Arc<webrtc::api::API>,
    config: &CallConfig,
    peer_id: &PeerId,
    ice_tx: &mpsc::Sender<(PeerId, SignalPayload)>,
    notify: &PeerNotify,
    events: &mpsc::Sender<CallEvent>,
) -> Result<PeerConn, String> {
    let pc = Arc::new(
        api.new_peer_connection(RTCConfiguration {
            ice_servers: config
                .ice_servers
                .iter()
                .map(|server| RTCIceServer {
                    urls: server.urls.clone(),
                    username: server.username.clone(),
                    credential: server.credential.clone(),
                })
                .collect(),
            ..Default::default()
        })
        .await
        .map_err(|e| e.to_string())?,
    );

    // 音声・画面トラックは最初から両方付ける（共有開始時の再交渉を避ける）。
    let audio_track = Arc::new(TrackLocalStaticSample::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            clock_rate: 48_000,
            channels: 2,
            sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
            ..Default::default()
        },
        "audio".to_owned(),
        "kotori-call".to_owned(),
    ));
    let video_track = Arc::new(TrackLocalStaticSample::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90_000,
            sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"
                .to_owned(),
            ..Default::default()
        },
        "video".to_owned(),
        "kotori-call".to_owned(),
    ));
    pc.add_track(audio_track.clone() as Arc<dyn TrackLocal + Send + Sync>)
        .await
        .map_err(|e| e.to_string())?;
    pc.add_track(video_track.clone() as Arc<dyn TrackLocal + Send + Sync>)
        .await
        .map_err(|e| e.to_string())?;

    let ice_tx = ice_tx.clone();
    let to = peer_id.clone();
    pc.on_ice_candidate(Box::new(move |candidate| {
        let ice_tx = ice_tx.clone();
        let to = to.clone();
        Box::pin(async move {
            if let Some(candidate) = candidate {
                if let Ok(init) = candidate.to_json() {
                    if std::env::var("KOTORI_DEBUG").is_ok() {
                        eprintln!("[client] ice candidate: {}", init.candidate);
                    }
                    let _ = ice_tx.try_send((
                        to,
                        SignalPayload::IceCandidate {
                            candidate: init.candidate,
                            sdp_mid: init.sdp_mid,
                            sdp_mline_index: init.sdp_mline_index,
                        },
                    ));
                }
            }
        })
    }));

    let events_state = events.clone();
    let connected = notify.connected.clone();
    let disconnected_pc = notify.disconnected.clone();
    let failed_pc = notify.ice_failed.clone();
    let id_state = peer_id.clone();
    pc.on_peer_connection_state_change(Box::new(move |state| {
        let events = events_state.clone();
        let connected = connected.clone();
        let disconnected = disconnected_pc.clone();
        let failed = failed_pc.clone();
        let id = id_state.clone();
        Box::pin(async move {
            if std::env::var("KOTORI_DEBUG").is_ok() {
                eprintln!("[client] pc state {id}: {state:?}");
            }
            match state {
                RTCPeerConnectionState::Connected => {
                    let _ = connected.try_send(id.clone());
                    let _ = events.try_send(CallEvent::PeerConnected(id));
                }
                // 半開き候補: メインループが継続時間を測って張り直す。
                RTCPeerConnectionState::Disconnected => {
                    let _ = disconnected.try_send(id);
                }
                RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                    let _ = failed.try_send(id);
                }
                _ => {}
            }
        })
    }));

    let ice_failed = notify.ice_failed.clone();
    let ice_disconnected = notify.disconnected.clone();
    let id_ice = peer_id.clone();
    pc.on_ice_connection_state_change(Box::new(move |state| {
        let ice_failed = ice_failed.clone();
        let ice_disconnected = ice_disconnected.clone();
        let id = id_ice.clone();
        Box::pin(async move {
            use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
            match state {
                // Disconnected は一時的なことがあるので、メインループで
                // 10秒続いたら半開きとして ICE restart する。
                RTCIceConnectionState::Disconnected => {
                    let _ = ice_disconnected.try_send(id.clone());
                }
                RTCIceConnectionState::Failed | RTCIceConnectionState::Closed => {
                    let _ = ice_failed.try_send(id.clone());
                }
                _ => {}
            }
        })
    }));

    let events_track = events.clone();
    let from = peer_id.clone();
    pc.on_track(Box::new(move |track, _, _| {
        let events = events_track.clone();
        let from = from.clone();
        Box::pin(async move {
            tokio::spawn(async move {
                let mut opus_dec = OpusDecoder::new().ok();
                let mut depacketizer = H264Depacketizer::new();
                let mut speaking = SpeakingDetector::new();
                while let Ok((packet, _)) = track.read_rtp().await {
                    match track.kind() {
                        RTPCodecType::Audio => {
                            if let Some(dec) = opus_dec.as_mut() {
                                if let Ok(pcm) = dec.decode(&packet.payload) {
                                    if let Some(is_speaking) = speaking.observe(&pcm) {
                                        let _ = events.try_send(CallEvent::PeerSpeaking {
                                            peer_id: from.clone(),
                                            speaking: is_speaking,
                                        });
                                    }
                                    // 制御イベント用に余白を残し、詰まったら落とす。
                                    if events.capacity() > 32 {
                                        let _ = events.try_send(CallEvent::RemoteAudio {
                                            from: from.clone(),
                                            pcm,
                                        });
                                    }
                                }
                            }
                        }
                        RTPCodecType::Video => {
                            if let Some(annexb) = depacketizer.push(
                                &packet.payload,
                                packet.header.timestamp,
                                packet.header.marker,
                            ) {
                                if events.capacity() > 32 {
                                    let _ = events.try_send(CallEvent::RemoteVideo {
                                        from: from.clone(),
                                        annexb,
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if speaking.reset().is_some() {
                    let _ = events.try_send(CallEvent::PeerSpeaking {
                        peer_id: from,
                        speaking: false,
                    });
                }
            });
        })
    }));

    Ok(PeerConn {
        pc,
        audio_track,
        video_track,
        remote_set: false,
        pending_ice: Vec::new(),
        write_error_reported: false,
        is_offerer: false,
        restart_attempts: 0,
        last_restart_at: None,
        disconnected_since: None,
        restart_due: false,
    })
}

#[allow(clippy::too_many_arguments)]
async fn start_offer(
    api: &Arc<webrtc::api::API>,
    config: &CallConfig,
    peers: &mut HashMap<PeerId, PeerConn>,
    ice_tx: &mpsc::Sender<(PeerId, SignalPayload)>,
    notify: &PeerNotify,
    events: &mpsc::Sender<CallEvent>,
    out_tx: &mpsc::Sender<ClientMessage>,
    to: &PeerId,
) -> Result<(), String> {
    if !peers.contains_key(to) {
        let peer = create_peer(api, config, to, ice_tx, notify, events).await?;
        peers.insert(to.clone(), peer);
    }
    peers.get_mut(to).unwrap().is_offerer = true;
    let peer = &peers[to];
    let offer = peer
        .pc
        .create_offer(None)
        .await
        .map_err(|e| e.to_string())?;
    let sdp = offer.sdp.clone();
    peer.pc
        .set_local_description(offer)
        .await
        .map_err(|e| e.to_string())?;
    send_signal(out_tx, to, SignalPayload::Offer { sdp }).await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn deliver_signal(
    api: &Arc<webrtc::api::API>,
    config: &CallConfig,
    peers: &mut HashMap<PeerId, PeerConn>,
    ice_tx: &mpsc::Sender<(PeerId, SignalPayload)>,
    notify: &PeerNotify,
    events: &mpsc::Sender<CallEvent>,
    out_tx: &mpsc::Sender<ClientMessage>,
    from: &PeerId,
    payload: SignalPayload,
) -> Result<(), String> {
    match payload {
        SignalPayload::Offer { sdp } => {
            if !peers.contains_key(from) {
                let peer = create_peer(api, config, from, ice_tx, notify, events).await?;
                peers.insert(from.clone(), peer);
            }
            let peer = peers.get_mut(from).unwrap();
            peer.pc
                .set_remote_description(
                    RTCSessionDescription::offer(sdp).map_err(|e| e.to_string())?,
                )
                .await
                .map_err(|e| e.to_string())?;
            peer.remote_set = true;
            flush_ice(peer).await;
            let answer = peer
                .pc
                .create_answer(None)
                .await
                .map_err(|e| e.to_string())?;
            let sdp = answer.sdp.clone();
            peer.pc
                .set_local_description(answer)
                .await
                .map_err(|e| e.to_string())?;
            send_signal(out_tx, from, SignalPayload::Answer { sdp }).await;
        }
        SignalPayload::Answer { sdp } => {
            if let Some(peer) = peers.get_mut(from) {
                peer.pc
                    .set_remote_description(
                        RTCSessionDescription::answer(sdp).map_err(|e| e.to_string())?,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                peer.remote_set = true;
                flush_ice(peer).await;
            }
        }
        SignalPayload::IceCandidate {
            candidate,
            sdp_mid,
            sdp_mline_index,
        } => {
            if let Some(peer) = peers.get_mut(from) {
                let init = RTCIceCandidateInit {
                    candidate,
                    sdp_mid,
                    sdp_mline_index,
                    username_fragment: None,
                };
                if peer.remote_set {
                    if let Err(e) = peer.pc.add_ice_candidate(init).await {
                        let _ = events.try_send(CallEvent::Error(format!("ICE候補エラー: {e}")));
                    }
                } else if peer.pending_ice.len() < 100 {
                    // remote description 前の ICE 候補も上限付きで保留する。
                    peer.pending_ice.push(init);
                }
            }
        }
    }
    Ok(())
}

async fn flush_ice(peer: &mut PeerConn) {
    for init in peer.pending_ice.drain(..) {
        let _ = peer.pc.add_ice_candidate(init).await;
    }
}

async fn send_signal(out_tx: &mpsc::Sender<ClientMessage>, to: &PeerId, payload: SignalPayload) {
    let _ = out_tx.try_send(ClientMessage::Signal {
        to: to.clone(),
        payload,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_delay_backs_off_and_caps() {
        assert_eq!(reconnect_delay_secs(1), 1);
        assert_eq!(reconnect_delay_secs(2), 2);
        assert_eq!(reconnect_delay_secs(3), 4);
        assert_eq!(reconnect_delay_secs(4), 8);
        assert_eq!(reconnect_delay_secs(5), 15);
        assert_eq!(reconnect_delay_secs(100), 15);
    }

    #[test]
    fn pcm_buffer_is_capped_and_drops_oldest() {
        let mut buffer = Vec::new();
        // 1秒分を一気に積んでも上限（200ms）までしか残らない。
        push_pcm_capped(&mut buffer, &vec![1i16; 48_000]);
        assert_eq!(buffer.len(), MAX_PCM_BUFFER_SAMPLES);
        // 新しい音声が優先され、古い方は捨てられる。
        push_pcm_capped(&mut buffer, &vec![2i16; MAX_PCM_BUFFER_SAMPLES]);
        assert!(buffer.iter().all(|&s| s == 2));
    }

    #[test]
    fn mute_gate_invalidates_queued_audio() {
        // キューに滞留した音声の世代は、ミュートで無効になる。
        let gate = MediaGate::new(ScreenShareProfile::HD_60);
        let queued_generation = gate.audio_generation.load(Ordering::SeqCst);
        assert!(!gate.muted.load(Ordering::SeqCst));
        gate.muted.store(true, Ordering::SeqCst);
        gate.audio_generation.fetch_add(1, Ordering::SeqCst);
        assert_ne!(
            queued_generation,
            gate.audio_generation.load(Ordering::SeqCst)
        );
        // ミュート解除後の新しい音声は新世代で通る。
        gate.muted.store(false, Ordering::SeqCst);
        gate.audio_generation.fetch_add(1, Ordering::SeqCst);
        let fresh_generation = gate.audio_generation.load(Ordering::SeqCst);
        assert_ne!(queued_generation, fresh_generation);
    }

    #[test]
    fn pcm_level_range() {
        assert_eq!(pcm_level(&[]), 0.0);
        assert_eq!(pcm_level(&[0; 960]), 0.0);
        let loud = pcm_level(&[i16::MAX; 960]);
        assert!(loud > 0.99);
        let quiet = pcm_level(&[100; 960]);
        assert!(quiet > 0.0 && quiet < loud);
    }
}
