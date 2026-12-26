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
use std::sync::Arc;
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

enum Command {
    SetMuted(bool),
    SetSharing(bool, ScreenShareProfile),
    AudioPcm(Vec<i16>),
    ScreenBgra {
        data: Vec<u8>,
        width: u32,
        height: u32,
    },
    Leave,
}

/// 通話中の操作ハンドル。イベントは `events` から受け取る。
pub struct CallHandle {
    cmd: mpsc::UnboundedSender<Command>,
    pub events: mpsc::UnboundedReceiver<CallEvent>,
    pub peer_id: PeerId,
    pub peers: Vec<PeerInfo>,
}

impl CallHandle {
    pub fn set_muted(&self, muted: bool) {
        let _ = self.cmd.send(Command::SetMuted(muted));
    }

    pub fn set_sharing(&self, sharing: bool, profile: ScreenShareProfile) {
        let _ = self.cmd.send(Command::SetSharing(sharing, profile));
    }

    /// マイク PCM（48kHz モノラル）を渡す。20ms 単位に切って送る。
    pub fn send_audio_pcm(&self, pcm: Vec<i16>) {
        let _ = self.cmd.send(Command::AudioPcm(pcm));
    }

    /// 画面フレーム（BGRA）を渡す。60fps 上限で間引かれる。
    pub fn send_screen_bgra(&self, data: Vec<u8>, width: u32, height: u32) {
        let _ = self.cmd.send(Command::ScreenBgra {
            data,
            width,
            height,
        });
    }

    pub fn leave(&self) {
        let _ = self.cmd.send(Command::Leave);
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
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (joined_tx, joined_rx) = oneshot::channel();
    tokio::spawn(run_actor(
        server_url.to_string(),
        join_msg,
        config,
        cmd_rx,
        event_tx,
        joined_tx,
    ));
    let (peer_id, peers) = tokio::time::timeout(Duration::from_secs(20), joined_rx)
        .await
        .map_err(|_| "入室がタイムアウトしました".to_string())?
        .map_err(|_| "接続が切れました".to_string())??;
    Ok(CallHandle {
        cmd: cmd_tx,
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
}

/// PeerConnection のコールバックからメインループへの通知口。
#[derive(Clone)]
struct PeerNotify {
    ice_failed: mpsc::UnboundedSender<PeerId>,
    connected: mpsc::UnboundedSender<PeerId>,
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
    mut cmd_rx: mpsc::UnboundedReceiver<Command>,
    events: mpsc::UnboundedSender<CallEvent>,
    joined_tx: oneshot::Sender<Result<(PeerId, Vec<PeerInfo>), String>>,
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
                let _ = events.send(CallEvent::Reconnecting {
                    attempt,
                    delay_secs: delay,
                });
                if wait_or_leave(&mut cmd_rx, &mut muted, &mut sharing, &mut pacer, delay).await {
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
        let (ice_tx, mut ice_rx) = mpsc::unbounded_channel::<(PeerId, SignalPayload)>();
        let (failed_tx, mut failed_rx) = mpsc::unbounded_channel::<PeerId>();
        let (connected_tx, mut connected_rx) = mpsc::unbounded_channel::<PeerId>();
        let notify = PeerNotify {
            ice_failed: failed_tx,
            connected: connected_tx,
        };
        let mut join_rejected = false;
        let mut leave_requested = false;

        loop {
            tokio::select! {
                incoming = in_rx.recv() => {
                    let Some(msg) = incoming else { break };
                    if let ServerMessage::Joined { peer_id, peers: existing, .. } = &msg {
                        attempt = 0;
                        if let Some(tx) = joined_tx.take() {
                            let _ = tx.send(Ok((peer_id.clone(), existing.clone())));
                        }
                        let _ = events.send(CallEvent::Joined {
                            peer_id: peer_id.clone(),
                            peers: existing.clone(),
                        });
                        // 再入室時はミュート/共有状態を相手へ伝え直す。
                        if muted {
                            if let Some(m) = session.set_muted(true) {
                                let _ = out_tx.send(m);
                            }
                        }
                        if sharing {
                            if let Some(m) = session.set_sharing(true) {
                                let _ = out_tx.send(m);
                            }
                        }
                    }
                    if let ServerMessage::Error { message, .. } = &msg {
                        if let Some(tx) = joined_tx.take() {
                            let _ = tx.send(Err(message.clone()));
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
                    let _ = out_tx.send(msg);
                }
                Some(peer_id) = connected_rx.recv() => {
                    if let Some(peer) = peers.get_mut(&peer_id) {
                        peer.restart_attempts = 0;
                        peer.write_error_reported = false;
                    }
                }
                Some(peer_id) = failed_rx.recv() => {
                    // ICE が失敗したら offer 側が ICE restart で張り直す
                    // （最大3回、5秒間隔）。answer 側は相手の再 offer を待つ。
                    let should_restart = peers.get(&peer_id).is_some_and(|peer| {
                        peer.is_offerer
                            && peer.restart_attempts < 3
                            && peer
                                .last_restart_at
                                .map_or(true, |at| at.elapsed() >= Duration::from_secs(5))
                    });
                    if should_restart {
                        let peer = peers.get_mut(&peer_id).unwrap();
                        peer.restart_attempts += 1;
                        peer.last_restart_at = Some(Instant::now());
                        let attempt = peer.restart_attempts;
                        let _ = events.send(CallEvent::Error(format!(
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
                                    send_signal(&out_tx, &peer_id, SignalPayload::Offer { sdp })
                                        .await;
                                }
                            }
                            Err(e) => {
                                let _ = events
                                    .send(CallEvent::Error(format!("再接続に失敗しました: {e}")));
                            }
                        }
                    } else if peers
                        .get(&peer_id)
                        .is_some_and(|peer| peer.is_offerer && peer.restart_attempts >= 3)
                    {
                        let _ = events.send(CallEvent::Error(
                            "相手と接続できませんでした。回線を変えるか、入り直してみてね"
                                .to_string(),
                        ));
                    }
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(Command::SetMuted(m)) => {
                            muted = m;
                            if m {
                                pcm_buffer.clear();
                                if let Some(speaking) = self_speaking.reset() {
                                    let _ = events.send(CallEvent::SelfSpeaking(speaking));
                                }
                                let _ = events.send(CallEvent::SelfLevel(0.0));
                            }
                            if let Some(msg) = session.set_muted(m) {
                                let _ = out_tx.send(msg);
                            }
                        }
                        Some(Command::SetSharing(s, profile)) => {
                            sharing = s;
                            pacer.set_profile(profile);
                            if s && h264_enc.as_ref().map(|e| e.profile()) != Some(pacer.profile()) {
                                h264_enc = H264Encoder::new(pacer.profile()).ok();
                            }
                            if let Some(msg) = session.set_sharing(s) {
                                let _ = out_tx.send(msg);
                            }
                        }
                        Some(Command::AudioPcm(pcm)) => {
                            if muted {
                                if let Some(speaking) = self_speaking.reset() {
                                    let _ = events.send(CallEvent::SelfSpeaking(speaking));
                                }
                                continue;
                            }
                            if last_level_at.elapsed() >= Duration::from_millis(100) {
                                last_level_at = Instant::now();
                                let _ = events.send(CallEvent::SelfLevel(pcm_level(&pcm)));
                            }
                            if let Some(speaking) = self_speaking.observe(&pcm) {
                                let _ = events.send(CallEvent::SelfSpeaking(speaking));
                            }
                            if peers.is_empty() { continue; }
                            pcm_buffer.extend_from_slice(&pcm);
                            while pcm_buffer.len() >= media::OPUS_FRAME_SAMPLES {
                                let frame: Vec<i16> = pcm_buffer.drain(..media::OPUS_FRAME_SAMPLES).collect();
                                let Some(enc) = opus_enc.as_mut() else { break };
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
                                            let _ = events.send(CallEvent::Error(format!(
                                                "音声送信エラー: {e}"
                                            )));
                                        }
                                    }
                                }
                            }
                        }
                        Some(Command::ScreenBgra { data, width, height }) => {
                            if !sharing || peers.is_empty() { continue; }
                            if !pacer.should_send(Instant::now()) { continue; }
                            if h264_enc.as_ref().map(|e| e.profile()) != Some(pacer.profile()) {
                                h264_enc = H264Encoder::new(pacer.profile()).ok();
                            }
                            let Some(enc) = h264_enc.as_mut() else { continue };
                            match enc.encode_bgra(&data, width, height) {
                                Ok(annexb) if !annexb.is_empty() => {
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
                                                let _ = events.send(CallEvent::Error(format!(
                                                    "画面送信エラー: {e}"
                                                )));
                                            }
                                        }
                                    }
                                }
                                Ok(_) => {}
                                Err(e) => { let _ = events.send(CallEvent::Error(e)); }
                            }
                        }
                        Some(Command::Leave) | None => {
                            leave_requested = true;
                            let msg = session.leave();
                            let _ = out_tx.send(msg);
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
            let _ = events.send(CallEvent::SelfSpeaking(speaking));
        }
        let _ = events.send(CallEvent::SelfLevel(0.0));
        attempt += 1;
        let delay = reconnect_delay_secs(attempt);
        let _ = events.send(CallEvent::Reconnecting {
            attempt,
            delay_secs: delay,
        });
        if wait_or_leave(&mut cmd_rx, &mut muted, &mut sharing, &mut pacer, delay).await {
            break 'reconnect;
        }
    }

    let _ = events.send(CallEvent::Disconnected);
}

/// 再接続の待ち時間。Leave が来たら true。ミュート/共有の変更は覚えておく。
async fn wait_or_leave(
    cmd_rx: &mut mpsc::UnboundedReceiver<Command>,
    muted: &mut bool,
    sharing: &mut bool,
    pacer: &mut FramePacer,
    delay_secs: u64,
) -> bool {
    let deadline = tokio::time::sleep(Duration::from_secs(delay_secs));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => return false,
            cmd = cmd_rx.recv() => match cmd {
                Some(Command::Leave) | None => return true,
                Some(Command::SetMuted(m)) => *muted = m,
                Some(Command::SetSharing(s, profile)) => {
                    *sharing = s;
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
    ice_tx: &mpsc::UnboundedSender<(PeerId, SignalPayload)>,
    notify: &PeerNotify,
    events: &mpsc::UnboundedSender<CallEvent>,
    out_tx: &mpsc::UnboundedSender<ClientMessage>,
) {
    match action {
        SessionAction::CreateOffer { to } => {
            if let Err(e) =
                start_offer(api, config, peers, ice_tx, notify, events, out_tx, &to).await
            {
                let _ = events.send(CallEvent::Error(e));
            }
        }
        SessionAction::DeliverSignal { from, payload } => {
            if let Err(e) = deliver_signal(
                api, config, peers, ice_tx, notify, events, out_tx, &from, payload,
            )
            .await
            {
                let _ = events.send(CallEvent::Error(e));
            }
        }
        SessionAction::PeerJoined { peer } => {
            let _ = events.send(CallEvent::PeerJoined(peer));
        }
        SessionAction::ClosePeer { peer_id } => {
            if let Some(peer) = peers.remove(&peer_id) {
                let _ = peer.pc.close().await;
            }
            let _ = events.send(CallEvent::PeerLeft(peer_id));
        }
        SessionAction::PeerStateChanged { peer } => {
            let _ = events.send(CallEvent::PeerState(peer));
        }
        SessionAction::ShowError { message } => {
            let _ = events.send(CallEvent::Error(message));
        }
    }
}

async fn create_peer(
    api: &Arc<webrtc::api::API>,
    config: &CallConfig,
    peer_id: &PeerId,
    ice_tx: &mpsc::UnboundedSender<(PeerId, SignalPayload)>,
    notify: &PeerNotify,
    events: &mpsc::UnboundedSender<CallEvent>,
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
                    let _ = ice_tx.send((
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
    let id_state = peer_id.clone();
    pc.on_peer_connection_state_change(Box::new(move |state| {
        let events = events_state.clone();
        let connected = connected.clone();
        let id = id_state.clone();
        Box::pin(async move {
            if std::env::var("KOTORI_DEBUG").is_ok() {
                eprintln!("[client] pc state {id}: {state:?}");
            }
            if state == RTCPeerConnectionState::Connected {
                let _ = connected.send(id.clone());
                let _ = events.send(CallEvent::PeerConnected(id));
            }
        })
    }));

    let ice_failed = notify.ice_failed.clone();
    let id_ice = peer_id.clone();
    pc.on_ice_connection_state_change(Box::new(move |state| {
        let ice_failed = ice_failed.clone();
        let id = id_ice.clone();
        Box::pin(async move {
            use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
            // Disconnected は一時的なことがあるので様子見。
            // Failed のときだけメインループへ知らせて ICE restart する。
            if state == RTCIceConnectionState::Failed {
                let _ = ice_failed.send(id.clone());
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
                                        let _ = events.send(CallEvent::PeerSpeaking {
                                            peer_id: from.clone(),
                                            speaking: is_speaking,
                                        });
                                    }
                                    let _ = events.send(CallEvent::RemoteAudio {
                                        from: from.clone(),
                                        pcm,
                                    });
                                }
                            }
                        }
                        RTPCodecType::Video => {
                            if let Some(annexb) = depacketizer.push(
                                &packet.payload,
                                packet.header.timestamp,
                                packet.header.marker,
                            ) {
                                let _ = events.send(CallEvent::RemoteVideo {
                                    from: from.clone(),
                                    annexb,
                                });
                            }
                        }
                        _ => {}
                    }
                }
                if speaking.reset().is_some() {
                    let _ = events.send(CallEvent::PeerSpeaking {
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
    })
}

#[allow(clippy::too_many_arguments)]
async fn start_offer(
    api: &Arc<webrtc::api::API>,
    config: &CallConfig,
    peers: &mut HashMap<PeerId, PeerConn>,
    ice_tx: &mpsc::UnboundedSender<(PeerId, SignalPayload)>,
    notify: &PeerNotify,
    events: &mpsc::UnboundedSender<CallEvent>,
    out_tx: &mpsc::UnboundedSender<ClientMessage>,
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
    ice_tx: &mpsc::UnboundedSender<(PeerId, SignalPayload)>,
    notify: &PeerNotify,
    events: &mpsc::UnboundedSender<CallEvent>,
    out_tx: &mpsc::UnboundedSender<ClientMessage>,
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
                        let _ = events.send(CallEvent::Error(format!("ICE候補エラー: {e}")));
                    }
                } else {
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

async fn send_signal(
    out_tx: &mpsc::UnboundedSender<ClientMessage>,
    to: &PeerId,
    payload: SignalPayload,
) {
    let _ = out_tx.send(ClientMessage::Signal {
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
    fn pcm_level_range() {
        assert_eq!(pcm_level(&[]), 0.0);
        assert_eq!(pcm_level(&[0; 960]), 0.0);
        let loud = pcm_level(&[i16::MAX; 960]);
        assert!(loud > 0.99);
        let quiet = pcm_level(&[100; 960]);
        assert!(quiet > 0.0 && quiet < loud);
    }
}
