//! Kotori Call Android ネイティブコア。
//!
//! Kotlin シェル（android/）は権限・MediaProjection・前面サービス・
//! マイク/スピーカー/画面フレーム取得など Android 固有の最小限だけを担当し、
//! 通話ロジックは共通クライアント（kotori-client）に置く。
//! ここはその JNI ブリッジ: NativeBridge.kt の各 external fun に対応する。
//!
//! スレッド方針:
//! - joinRoom は接続完了までブロックする（最大15秒）。Kotlin 側は
//!   バックグラウンドスレッドから呼ぶこと。
//! - 受信イベントは tokio タスクで受け、共有状態（ステータス文字列の元、
//!   再生用PCMバッファ、最新RGBAフレーム）に溜める。
//! - Kotlin 側は pollAudioPcm / pollVideoFrame / statusText で取り出す。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use jni::objects::{JByteArray, JObject, JShortArray, JString};
use jni::sys::{jboolean, jbyteArray, jint, jshortArray, jstring};
use jni::JNIEnv;
use kotori_client::media::H264Decoder;
use kotori_client::{join_room, CallConfig, CallEvent, CallHandle, ShareProfile};
use kotori_core::{AdaptiveController, DeviceTier};
use kotori_protocol::{PeerId, PeerInfo, RoomCode};
use tokio::runtime::Runtime;

/// MediaPad M5 (Kirin 960) は Modest 扱い: 720p/60fps から開始し、苦しければ落とす。
pub fn default_controller() -> AdaptiveController {
    AdaptiveController::new(DeviceTier::Modest)
}

/// 再生バッファの上限（48kHz で1秒分）。溜まりすぎたら古い方を捨てる。
const MAX_PLAYBACK_SAMPLES: usize = 48_000;
/// pollAudioPcm 1回で渡す最大サンプル数（100ms分）。
const MAX_POLL_SAMPLES: usize = 4_800;
/// 画面フレームをクライアントへ渡す最小間隔（60fps上限。キュー肥大防止）。
const MIN_SCREEN_INTERVAL: Duration = Duration::from_millis(16);

/// イベント受信タスクと JNI 関数で共有する状態。
struct Shared {
    /// 接続中・接続失敗・切断などの一言。入室中は空かエラー文。
    note: String,
    joined: bool,
    self_id: String,
    peers: Vec<PeerInfo>,
    connected: Vec<PeerId>,
    self_speaking: bool,
    self_level: f32,
    speaking: Vec<PeerId>,
    muted: bool,
    sharing: bool,
    /// 再生待ちPCM（48kHzモノラル、ミックス済み）。
    audio: VecDeque<i16>,
    /// 最新の相手画面（RGBA）。pollVideoFrame で取り出したら消える。
    video: Option<(u32, u32, Vec<u8>)>,
    /// 最新フレームの寸法。video を取り出した後も videoWidth/Height 用に残す。
    video_dims: (u32, u32),
    last_screen_sent: Option<Instant>,
}

impl Shared {
    const fn new() -> Self {
        Self {
            note: String::new(),
            joined: false,
            self_id: String::new(),
            peers: Vec::new(),
            connected: Vec::new(),
            self_speaking: false,
            self_level: 0.0,
            speaking: Vec::new(),
            muted: false,
            sharing: false,
            audio: VecDeque::new(),
            video: None,
            video_dims: (0, 0),
            last_screen_sent: None,
        }
    }

    fn reset(&mut self, note: &str) {
        self.note = note.to_string();
        self.joined = false;
        self.self_id.clear();
        self.peers.clear();
        self.connected.clear();
        self.self_speaking = false;
        self.self_level = 0.0;
        self.speaking.clear();
        self.muted = false;
        self.sharing = false;
        self.audio.clear();
        self.video = None;
        self.video_dims = (0, 0);
        self.last_screen_sent = None;
    }

    fn status_text(&self) -> String {
        if !self.joined {
            return if self.note.is_empty() {
                "未接続".to_string()
            } else {
                self.note.clone()
            };
        }
        let mut text = format!("入室中（参加者{}人）", self.peers.len() + 1);
        let mut me = if self.self_speaking && !self.muted {
            "🟢 自分・🎙話してます".to_string()
        } else {
            "自分".to_string()
        };
        if self.muted {
            me.push_str("・ミュート中");
        } else {
            // 音量メーター（マイクが届いているか目で分かる）
            let bars = (self.self_level * 8.0).round() as usize;
            me.push_str(&format!(" 🎙{}", "▮".repeat(bars.min(8))));
        }
        if self.sharing {
            me.push_str("・画面共有中");
        }
        text.push_str(&format!("\n{me}"));
        for peer in &self.peers {
            let speaking = self.speaking.contains(&peer.peer_id) && !peer.muted;
            let mut line = if speaking {
                format!("\n🟢 {}・🎙話してます", peer.display_name)
            } else {
                format!("\n{}", peer.display_name)
            };
            line.push_str(if self.connected.contains(&peer.peer_id) {
                "・接続済"
            } else {
                "・接続中…"
            });
            if peer.muted {
                line.push_str("・ミュート中");
            }
            if peer.sharing {
                line.push_str("・画面共有中");
            }
            text.push_str(&line);
        }
        if self.peers.is_empty() {
            text.push_str("\n相手の入室待ち");
        }
        if !self.note.is_empty() {
            text.push_str(&format!("\n{}", self.note));
        }
        text
    }

    /// 受信PCMを再生バッファへ入れる。複数人の声は重ねてミックスする。
    fn push_audio(&mut self, pcm: &[i16]) {
        // 直前のフレームとほぼ同じ位置に来た分は重ね合わせる（簡易ミックス）。
        // バッファが大きく溜まっているときは素直に末尾へ足す。
        if self.audio.len() >= pcm.len() && self.audio.len() <= pcm.len() * 2 {
            let start = self.audio.len() - pcm.len();
            for (i, &sample) in pcm.iter().enumerate() {
                let mixed = self.audio[start + i] as i32 + sample as i32;
                self.audio[start + i] = mixed.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            }
        } else {
            self.audio.extend(pcm.iter().copied());
        }
        if self.audio.len() > MAX_PLAYBACK_SAMPLES {
            let excess = self.audio.len() - MAX_PLAYBACK_SAMPLES;
            self.audio.drain(..excess);
        }
    }
}

static SHARED: Mutex<Shared> = Mutex::new(Shared::new());

struct CallState {
    runtime: Runtime,
    handle: CallHandle,
}

static CALL: Mutex<Option<CallState>> = Mutex::new(None);
static JOINING: AtomicBool = AtomicBool::new(false);

fn lock_shared() -> MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_call() -> MutexGuard<'static, Option<CallState>> {
    CALL.lock().unwrap_or_else(|e| e.into_inner())
}

/// 既存の通話があれば退出してランタイムを止める（最大300ms待つ）。
fn teardown_call() {
    let state = lock_call().take();
    if let Some(state) = state {
        state.handle.leave();
        state.runtime.shutdown_timeout(Duration::from_millis(300));
    }
}

/// 受信イベントを共有状態へ反映するタスク。
async fn event_loop(mut events: tokio::sync::mpsc::UnboundedReceiver<CallEvent>) {
    // 共有者が複数いてもデコードが混ざらないようピアごとに持つ。
    // 表示は最新フレーム1枚だけ（最後に届いた相手の画面）。
    let mut decoders: HashMap<PeerId, H264Decoder> = HashMap::new();
    while let Some(event) = events.recv().await {
        match event {
            CallEvent::Joined { peer_id, peers } => {
                let mut shared = lock_shared();
                shared.joined = true;
                shared.self_id = peer_id;
                shared.peers = peers;
                shared.self_speaking = false;
                shared.self_level = 0.0;
                shared.speaking.clear();
                shared.connected.clear();
                shared.note.clear();
            }
            CallEvent::PeerJoined(peer) => {
                let mut shared = lock_shared();
                if !shared.peers.iter().any(|p| p.peer_id == peer.peer_id) {
                    shared.peers.push(peer);
                }
            }
            CallEvent::PeerLeft(peer_id) => {
                decoders.remove(&peer_id);
                let mut shared = lock_shared();
                shared.peers.retain(|p| p.peer_id != peer_id);
                shared.connected.retain(|id| id != &peer_id);
                shared.speaking.retain(|id| id != &peer_id);
            }
            CallEvent::PeerState(peer) => {
                let mut shared = lock_shared();
                if peer.muted {
                    shared.speaking.retain(|id| id != &peer.peer_id);
                }
                if let Some(existing) = shared.peers.iter_mut().find(|p| p.peer_id == peer.peer_id)
                {
                    *existing = peer;
                } else {
                    shared.peers.push(peer);
                }
            }
            CallEvent::SelfSpeaking(speaking) => {
                let mut shared = lock_shared();
                shared.self_speaking = speaking && !shared.muted;
            }
            CallEvent::PeerSpeaking { peer_id, speaking } => {
                let mut shared = lock_shared();
                if speaking {
                    if !shared.speaking.contains(&peer_id) {
                        shared.speaking.push(peer_id);
                    }
                } else {
                    shared.speaking.retain(|id| id != &peer_id);
                }
            }
            CallEvent::RemoteAudio { pcm, .. } => {
                lock_shared().push_audio(&pcm);
            }
            CallEvent::RemoteVideo { from, annexb } => {
                let decoder = match decoders.entry(from) {
                    std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::hash_map::Entry::Vacant(e) => match H264Decoder::new() {
                        Ok(decoder) => e.insert(decoder),
                        Err(_) => continue,
                    },
                };
                if let Some((width, height, rgba)) = decoder.decode_rgba(&annexb) {
                    let mut shared = lock_shared();
                    shared.video_dims = (width, height);
                    shared.video = Some((width, height, rgba));
                }
            }
            CallEvent::PeerConnected(peer_id) => {
                let mut shared = lock_shared();
                if !shared.connected.contains(&peer_id) {
                    shared.connected.push(peer_id);
                }
            }
            CallEvent::Error(message) => {
                lock_shared().note = format!("エラー: {message}");
            }
            CallEvent::SelfLevel(level) => {
                lock_shared().self_level = level;
            }
            CallEvent::Reconnecting {
                attempt,
                delay_secs,
            } => {
                let mut shared = lock_shared();
                shared.self_speaking = false;
                shared.self_level = 0.0;
                shared.connected.clear();
                shared.note = format!(
                    "切断されました。自動で再接続します…（{attempt}回目、{delay_secs}秒後）"
                );
            }
            CallEvent::Disconnected => {
                lock_shared().reset("切断されました");
            }
        }
    }
}

fn java_string(env: &JNIEnv, text: &str) -> jstring {
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

fn read_string(env: &mut JNIEnv, value: &JString) -> Option<String> {
    env.get_string(value).ok().map(Into::into)
}

/// NativeBridge.version() に対応。JNI疎通確認用。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_version(
    env: JNIEnv,
    _this: JObject,
) -> jstring {
    java_string(&env, concat!("kotori-core ", env!("CARGO_PKG_VERSION")))
}

/// NativeBridge.generateRoomCode() に対応。「部屋を作る」用の秘密コード（20文字、ログイン不要モード用）。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_generateRoomCode(
    env: JNIEnv,
    _this: JObject,
) -> jstring {
    java_string(&env, RoomCode::generate_secret().as_str())
}

/// NativeBridge.joinRoom(serverUrl, roomCode, displayName) に対応。
/// 接続完了（または失敗）までブロックするので、Kotlin 側は別スレッドで呼ぶこと。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_joinRoom(
    mut env: JNIEnv,
    _this: JObject,
    server_url: JString,
    room_code: JString,
    display_name: JString,
) -> jboolean {
    let (Some(server_url), Some(room_code), Some(display_name)) = (
        read_string(&mut env, &server_url),
        read_string(&mut env, &room_code),
        read_string(&mut env, &display_name),
    ) else {
        return 0;
    };
    if JOINING.swap(true, Ordering::SeqCst) {
        return 0; // 接続処理中
    }
    let ok = join_room_blocking(&server_url, &room_code, &display_name);
    JOINING.store(false, Ordering::SeqCst);
    ok as jboolean
}

fn join_room_blocking(server_url: &str, room_code: &str, display_name: &str) -> bool {
    teardown_call();
    lock_shared().reset("接続中…");

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            lock_shared().reset(&format!("接続失敗: {e}"));
            return false;
        }
    };

    let mut handle = match runtime.block_on(join_room(
        server_url,
        room_code,
        display_name,
        CallConfig::default(),
    )) {
        Ok(handle) => handle,
        Err(e) => {
            lock_shared().reset(&format!("接続失敗: {e}"));
            runtime.shutdown_background();
            return false;
        }
    };

    {
        let mut shared = lock_shared();
        shared.joined = true;
        shared.self_id = handle.peer_id.clone();
        shared.peers = handle.peers.clone();
        shared.note.clear();
    }
    // CallHandle のコマンド用ハンドルは保持したまま、イベント受信だけ取り出す。
    let (_dummy_tx, dummy_rx) = tokio::sync::mpsc::unbounded_channel::<CallEvent>();
    let events = std::mem::replace(&mut handle.events, dummy_rx);
    runtime.spawn(event_loop(events));

    *lock_call() = Some(CallState { runtime, handle });
    true
}

/// NativeBridge.leaveRoom() に対応。ランタイム終了を少し待つので別スレッド推奨。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_leaveRoom(_env: JNIEnv, _this: JObject) {
    teardown_call();
    lock_shared().reset("退出しました");
}

/// NativeBridge.setMuted(muted) に対応。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_setMuted(
    _env: JNIEnv,
    _this: JObject,
    muted: jboolean,
) {
    let muted = muted != 0;
    {
        let mut shared = lock_shared();
        shared.muted = muted;
        if muted {
            shared.self_speaking = false;
        }
    }
    if let Some(state) = lock_call().as_ref() {
        state.handle.set_muted(muted);
    }
}

/// NativeBridge.setSharing(sharing) に対応。プロファイルは MediaPad M5 向け 720p/60fps。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_setSharing(
    _env: JNIEnv,
    _this: JObject,
    sharing: jboolean,
) {
    let sharing = sharing != 0;
    {
        let mut shared = lock_shared();
        shared.sharing = sharing;
        if !sharing {
            shared.last_screen_sent = None;
        }
    }
    if let Some(state) = lock_call().as_ref() {
        state.handle.set_sharing(sharing, ShareProfile::HD_60);
    }
}

/// NativeBridge.sendAudioPcm(pcm) に対応。48kHz モノラル PCM16。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_sendAudioPcm(
    env: JNIEnv,
    _this: JObject,
    pcm: JShortArray,
) {
    let Ok(len) = env.get_array_length(&pcm) else {
        return;
    };
    if len <= 0 {
        return;
    }
    let mut buf = vec![0i16; len as usize];
    if env.get_short_array_region(&pcm, 0, &mut buf).is_err() {
        return;
    }
    if let Some(state) = lock_call().as_ref() {
        state.handle.send_audio_pcm(buf);
    }
}

/// NativeBridge.sendScreenFrame(rgba, width, height) に対応。
/// Android の RGBA_8888 を BGRA へ変換してクライアントへ渡す。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_sendScreenFrame(
    env: JNIEnv,
    _this: JObject,
    rgba: JByteArray,
    width: jint,
    height: jint,
) {
    if width <= 0 || height <= 0 {
        return;
    }
    // 60fps上限で間引く（クライアント側のペーサより手前でキュー肥大を防ぐ）。
    {
        let mut shared = lock_shared();
        if !shared.sharing {
            return;
        }
        let now = Instant::now();
        if let Some(last) = shared.last_screen_sent {
            if now.duration_since(last) < MIN_SCREEN_INTERVAL {
                return;
            }
        }
        shared.last_screen_sent = Some(now);
    }
    let Ok(mut data) = env.convert_byte_array(&rgba) else {
        return;
    };
    let expected = width as usize * height as usize * 4;
    if data.len() < expected {
        return;
    }
    data.truncate(expected);
    for pixel in data.chunks_exact_mut(4) {
        pixel.swap(0, 2); // R <-> B
    }
    if let Some(state) = lock_call().as_ref() {
        state
            .handle
            .send_screen_bgra(data, width as u32, height as u32);
    }
}

/// NativeBridge.pollAudioPcm() に対応。再生用PCMを取り出す（無ければ空配列）。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_pollAudioPcm(
    env: JNIEnv,
    _this: JObject,
) -> jshortArray {
    let pcm: Vec<i16> = {
        let mut shared = lock_shared();
        let take = shared.audio.len().min(MAX_POLL_SAMPLES);
        shared.audio.drain(..take).collect()
    };
    let Ok(array) = env.new_short_array(pcm.len() as jint) else {
        return std::ptr::null_mut();
    };
    if !pcm.is_empty() && env.set_short_array_region(&array, 0, &pcm).is_err() {
        return std::ptr::null_mut();
    }
    array.into_raw()
}

/// NativeBridge.isJoined() に対応。サーバー側で切断された場合に
/// Kotlin 側の入室中表示・ボタンを戻すための同期用。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_isJoined(
    _env: JNIEnv,
    _this: JObject,
) -> jboolean {
    lock_shared().joined as jboolean
}

/// NativeBridge.statusText() に対応。参加者・接続状態の表示用文字列。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_statusText(
    env: JNIEnv,
    _this: JObject,
) -> jstring {
    let text = lock_shared().status_text();
    java_string(&env, &text)
}

/// NativeBridge.pollVideoFrame() に対応。最新の相手画面RGBA（無ければ null）。
/// 寸法は videoWidth() / videoHeight() で取得する。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_pollVideoFrame(
    env: JNIEnv,
    _this: JObject,
) -> jbyteArray {
    let frame = lock_shared().video.take();
    let Some((_width, _height, rgba)) = frame else {
        return std::ptr::null_mut();
    };
    match env.byte_array_from_slice(&rgba) {
        Ok(array) => array.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// NativeBridge.videoWidth() に対応。最新フレームの幅（無ければ0）。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_videoWidth(
    _env: JNIEnv,
    _this: JObject,
) -> jint {
    lock_shared().video_dims.0 as jint
}

/// NativeBridge.videoHeight() に対応。最新フレームの高さ（無ければ0）。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_videoHeight(
    _env: JNIEnv,
    _this: JObject,
) -> jint {
    lock_shared().video_dims.1 as jint
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_mixes_overlapping_frames_and_caps_buffer() {
        let mut shared = Shared::new();
        shared.push_audio(&[1000; 960]);
        shared.push_audio(&[2000; 960]); // 同じ位置に重なってミックスされる
        assert_eq!(shared.audio.len(), 960);
        assert_eq!(shared.audio[0], 3000);

        // 溜まりすぎたら上限で頭打ちになる
        for _ in 0..100 {
            shared.push_audio(&[0; 960]);
            // 再生が追いつかない状況を模すため手動で少しだけ排出
            shared.audio.drain(..480);
        }
        assert!(shared.audio.len() <= MAX_PLAYBACK_SAMPLES);
    }

    #[test]
    fn reset_clears_joined_state_so_user_can_rejoin() {
        // 切断・退出後は入室中フラグや参加者が残らず、再入室できる状態に戻ること
        let mut shared = Shared::new();
        shared.joined = true;
        shared.muted = true;
        shared.sharing = true;
        shared.peers.push(PeerInfo {
            peer_id: "p1".into(),
            display_name: "あお".into(),
            muted: false,
            sharing: true,
        });
        shared.video = Some((2, 2, vec![0; 16]));
        shared.video_dims = (2, 2);

        shared.reset("切断されました");

        assert!(!shared.joined);
        assert!(!shared.muted);
        assert!(!shared.sharing);
        assert!(shared.peers.is_empty());
        assert!(shared.video.is_none());
        assert_eq!(shared.status_text(), "切断されました");
    }

    #[test]
    fn status_text_reflects_peers() {
        let mut shared = Shared::new();
        assert_eq!(shared.status_text(), "未接続");
        shared.joined = true;
        shared.peers.push(PeerInfo {
            peer_id: "p1".into(),
            display_name: "あお".into(),
            muted: true,
            sharing: false,
        });
        let text = shared.status_text();
        assert!(text.contains("参加者2人"));
        assert!(text.contains("あお・接続中…・ミュート中"));

        shared.self_speaking = true;
        shared.peers[0].muted = false;
        shared.speaking.push("p1".into());
        let text = shared.status_text();
        assert!(text.contains("🟢 自分・🎙話してます"));
        assert!(text.contains("🟢 あお・🎙話してます・接続中…"));
    }
}
