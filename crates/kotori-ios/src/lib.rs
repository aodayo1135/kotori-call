//! Kotori Call iOS / iPadOS ネイティブコア。
//!
//! SwiftUI シェル（ios/）は権限・AVAudioEngine（マイク/スピーカー）・
//! ReplayKit 画面取得など Apple 固有の最小限だけを担当し、
//! 通話ロジックは共通クライアント（kotori-client）に置く。
//! ここはその C ABI ブリッジで、ios/KotoriCall/kotori_ios.h と対応する
//! （Android 版 crates/kotori-android の JNI 実装と対になる構成）。
//!
//! スレッド方針:
//! - kotori_join_room は接続完了までブロックする（最大15秒）。
//!   Swift 側はバックグラウンドキューから呼ぶこと。
//! - 受信イベントは tokio タスクで受け、共有状態（ステータス文字列の元、
//!   再生用PCMバッファ、最新RGBAフレーム）に溜める。
//! - Swift 側は kotori_poll_audio_pcm / kotori_poll_video_frame /
//!   kotori_status_text で取り出す。
//!
//! 所有権:
//! - kotori_version / kotori_generate_room_code / kotori_status_text が返す
//!   文字列は kotori_free_string で解放すること。
//! - kotori_poll_video_frame が返すバッファは kotori_free_buffer で解放すること。

use std::collections::{HashMap, VecDeque};
use std::ffi::{c_char, CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use kotori_client::media::H264Decoder;
use kotori_client::{join_room, CallConfig, CallEvent, CallHandle, ShareProfile};
use kotori_protocol::{PeerId, PeerInfo, RoomCode};
use tokio::runtime::Runtime;

/// 再生バッファの上限（48kHz で1秒分）。溜まりすぎたら古い方を捨てる。
const MAX_PLAYBACK_SAMPLES: usize = 48_000;
/// 画面フレームをクライアントへ渡す最小間隔（60fps上限。キュー肥大防止）。
const MIN_SCREEN_INTERVAL: Duration = Duration::from_millis(16);

/// イベント受信タスクと C ABI 関数で共有する状態。
struct Shared {
    /// 通話の世代番号。join / leave のたびに進む。古い世代の
    /// event_loop が遅れて届いたイベント（特に Disconnected）で
    /// 再入室後の状態を上書きしないための照合用。reset では戻さない。
    generation: u64,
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
    /// 最新の相手画面（RGBA）。poll で取り出したら消える。
    video: Option<(u32, u32, Vec<u8>)>,
    last_screen_sent: Option<Instant>,
}

impl Shared {
    const fn new() -> Self {
        Self {
            generation: 0,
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
            last_screen_sent: None,
        }
    }

    /// 表示・接続状態を初期化する。世代番号は照合用なので保持する。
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
/// join / leave 全体を直列化するロック。退出完了前に再入室すると
/// 古い leave の teardown が新しい通話を殺すため、片方が終わるまで
/// もう片方は待つ（Swift 側でも退出中は入室ボタンを止める）。
static LIFECYCLE: Mutex<()> = Mutex::new(());

fn lock_shared() -> MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_call() -> MutexGuard<'static, Option<CallState>> {
    CALL.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_lifecycle() -> MutexGuard<'static, ()> {
    LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner())
}

/// 世代が現行と一致するときだけ共有状態を返す。照合と反映を同じ
/// ロック区間で行うことで、確認後に再入室が割り込む隙をなくす。
/// 古い世代なら None（呼び出し側はイベントループを終了する）。
fn lock_shared_current(generation: u64) -> Option<MutexGuard<'static, Shared>> {
    let shared = lock_shared();
    (shared.generation == generation).then_some(shared)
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
/// 世代が古くなったら（退出・再入室済み）即終了し、遅れて届いた
/// Disconnected 等で新しい通話の状態を reset しない。
async fn event_loop(mut events: tokio::sync::mpsc::UnboundedReceiver<CallEvent>, generation: u64) {
    // 共有者が複数いてもデコードが混ざらないようピアごとに持つ。
    // 表示は最新フレーム1枚だけ（最後に届いた相手の画面）。
    let mut decoders: HashMap<PeerId, H264Decoder> = HashMap::new();
    while let Some(event) = events.recv().await {
        match event {
            CallEvent::Joined { peer_id, peers } => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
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
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                if !shared.peers.iter().any(|p| p.peer_id == peer.peer_id) {
                    shared.peers.push(peer);
                }
            }
            CallEvent::PeerLeft(peer_id) => {
                decoders.remove(&peer_id);
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                shared.peers.retain(|p| p.peer_id != peer_id);
                shared.connected.retain(|id| id != &peer_id);
                shared.speaking.retain(|id| id != &peer_id);
            }
            CallEvent::PeerState(peer) => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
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
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                shared.self_speaking = speaking && !shared.muted;
            }
            CallEvent::PeerSpeaking { peer_id, speaking } => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                if speaking {
                    if !shared.speaking.contains(&peer_id) {
                        shared.speaking.push(peer_id);
                    }
                } else {
                    shared.speaking.retain(|id| id != &peer_id);
                }
            }
            CallEvent::RemoteAudio { pcm, .. } => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                shared.push_audio(&pcm);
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
                    let Some(mut shared) = lock_shared_current(generation) else {
                        break;
                    };
                    shared.video = Some((width, height, rgba));
                }
            }
            CallEvent::PeerConnected(peer_id) => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                if !shared.connected.contains(&peer_id) {
                    shared.connected.push(peer_id);
                }
            }
            CallEvent::Error(message) => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                shared.note = format!("エラー: {message}");
            }
            CallEvent::SelfLevel(level) => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                shared.self_level = level;
            }
            CallEvent::Reconnecting {
                attempt,
                delay_secs,
            } => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                shared.self_speaking = false;
                shared.self_level = 0.0;
                shared.connected.clear();
                shared.note = format!(
                    "切断されました。自動で再接続します…（{attempt}回目、{delay_secs}秒後）"
                );
            }
            CallEvent::Disconnected => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                shared.reset("切断されました");
            }
        }
    }
}

/// LIFECYCLE ロック保持中に呼ぶこと（join / leave の直列化）。
fn join_room_blocking(server_url: &str, room_code: &str, display_name: &str) -> bool {
    teardown_call();
    // 世代を進めて旧 event_loop を無効化してから状態を初期化する。
    let generation = {
        let mut shared = lock_shared();
        shared.generation += 1;
        shared.reset("接続中…");
        shared.generation
    };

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
    runtime.spawn(event_loop(events, generation));

    *lock_call() = Some(CallState { runtime, handle });
    true
}

// ---- C ABI（ios/KotoriCall/kotori_ios.h と対応） ----

fn into_c_string(text: &str) -> *mut c_char {
    match CString::new(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// # Safety
/// `ptr` は NUL 終端の有効な UTF-8 文字列か NULL であること。
unsafe fn read_c_string(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .ok()
        .map(str::to_owned)
}

/// 疎通確認用バージョン文字列。kotori_free_string で解放すること。
#[no_mangle]
pub extern "C" fn kotori_version() -> *mut c_char {
    into_c_string(concat!("kotori-core ", env!("CARGO_PKG_VERSION")))
}

/// 「部屋を作る」用の秘密ルームコード（20文字、ログイン不要モード用）。
/// kotori_free_string で解放すること。
#[no_mangle]
pub extern "C" fn kotori_generate_room_code() -> *mut c_char {
    into_c_string(RoomCode::generate_secret().as_str())
}

/// 部屋へ入る。接続完了（または失敗）までブロックする（最大15秒）ので、
/// Swift 側はバックグラウンドキューから呼ぶこと。
/// server_url は "ws://host:8080/ws" 形式。成功したら true。
///
/// # Safety
/// 各ポインタは NUL 終端の有効な UTF-8 文字列か NULL であること。
#[no_mangle]
pub unsafe extern "C" fn kotori_join_room(
    server_url: *const c_char,
    room_code: *const c_char,
    display_name: *const c_char,
) -> bool {
    let (Some(server_url), Some(room_code), Some(display_name)) = (
        unsafe { read_c_string(server_url) },
        unsafe { read_c_string(room_code) },
        unsafe { read_c_string(display_name) },
    ) else {
        return false;
    };
    if JOINING.swap(true, Ordering::SeqCst) {
        return false; // 接続処理中
    }
    // 退出処理中なら完了まで待ってから入る（古い退出に殺されない）。
    let _lifecycle = lock_lifecycle();
    let ok = join_room_blocking(&server_url, &room_code, &display_name);
    JOINING.store(false, Ordering::SeqCst);
    ok
}

/// 部屋から出る。ランタイム終了を少し待つのでバックグラウンド推奨。
#[no_mangle]
pub extern "C" fn kotori_leave_room() {
    // 入室処理中なら完了まで待ってから出る。再入室側もこのロックで待つ。
    let _lifecycle = lock_lifecycle();
    // 先に世代を進め、退出に伴う Disconnected 等の遅延イベントを無効化する。
    lock_shared().generation += 1;
    teardown_call();
    lock_shared().reset("退出しました");
}

#[no_mangle]
pub extern "C" fn kotori_set_muted(muted: bool) {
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

/// 画面共有の開始/停止を伝える（フレーム送信とは別）。
/// プロファイルは iPad 向け 720p/60fps。
/// なお iOS で実際に画面フレームを取るには ReplayKit の
/// Broadcast Upload Extension が別途必要（ios/README.md 参照）。
#[no_mangle]
pub extern "C" fn kotori_set_sharing(sharing: bool) {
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

/// マイクPCM（48kHz モノラル PCM16）を送る。
///
/// # Safety
/// `pcm` は `len` 個の i16 を指す有効なポインタか NULL であること。
#[no_mangle]
pub unsafe extern "C" fn kotori_send_audio_pcm(pcm: *const i16, len: usize) {
    if pcm.is_null() || len == 0 {
        return;
    }
    let buf = unsafe { std::slice::from_raw_parts(pcm, len) }.to_vec();
    if let Some(state) = lock_call().as_ref() {
        state.handle.send_audio_pcm(buf);
    }
}

/// 画面フレーム（BGRA、width*height*4 バイト）を送る。60fps上限で間引かれる。
/// iOS の CVPixelBuffer（kCVPixelFormatType_32BGRA）からそのまま渡せる想定。
///
/// # Safety
/// `bgra` は `len` バイトを指す有効なポインタか NULL であること。
#[no_mangle]
pub unsafe extern "C" fn kotori_send_screen_bgra(
    bgra: *const u8,
    len: usize,
    width: u32,
    height: u32,
) {
    if bgra.is_null() || width == 0 || height == 0 {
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
    let expected = width as usize * height as usize * 4;
    if len < expected {
        return;
    }
    let data = unsafe { std::slice::from_raw_parts(bgra, expected) }.to_vec();
    if let Some(state) = lock_call().as_ref() {
        state.handle.send_screen_bgra(data, width, height);
    }
}

/// 再生用PCM（48kHz モノラル）を `out` へ最大 `capacity` サンプル書き、
/// 書いたサンプル数を返す。無ければ 0。
///
/// # Safety
/// `out` は `capacity` 個の i16 を書ける有効なポインタか NULL であること。
#[no_mangle]
pub unsafe extern "C" fn kotori_poll_audio_pcm(out: *mut i16, capacity: usize) -> usize {
    if out.is_null() || capacity == 0 {
        return 0;
    }
    let pcm: Vec<i16> = {
        let mut shared = lock_shared();
        let take = shared.audio.len().min(capacity);
        shared.audio.drain(..take).collect()
    };
    if !pcm.is_empty() {
        unsafe {
            std::ptr::copy_nonoverlapping(pcm.as_ptr(), out, pcm.len());
        }
    }
    pcm.len()
}

/// Rust側で入室中か。サーバー切断時にUIを未接続へ戻す同期用。
#[no_mangle]
pub extern "C" fn kotori_is_joined() -> bool {
    lock_shared().joined
}

/// 参加者・発話・接続状態の表示用文字列。kotori_free_string で解放すること。
#[no_mangle]
pub extern "C" fn kotori_status_text() -> *mut c_char {
    let text = lock_shared().status_text();
    into_c_string(&text)
}

/// 最新の相手画面RGBAを取り出す。新しいフレームが無ければ NULL を返し、
/// out_width / out_height / out_len には 0 を書く（NULL ポインタ可）。
/// 返ったバッファは kotori_free_buffer(ptr, len) で解放すること。
///
/// # Safety
/// out_* は書き込み可能な有効なポインタか NULL であること。
#[no_mangle]
pub unsafe extern "C" fn kotori_poll_video_frame(
    out_width: *mut u32,
    out_height: *mut u32,
    out_len: *mut usize,
) -> *mut u8 {
    let frame = lock_shared().video.take();
    let Some((width, height, mut rgba)) = frame else {
        unsafe {
            if !out_width.is_null() {
                *out_width = 0;
            }
            if !out_height.is_null() {
                *out_height = 0;
            }
            if !out_len.is_null() {
                *out_len = 0;
            }
        }
        return std::ptr::null_mut();
    };
    unsafe {
        if !out_width.is_null() {
            *out_width = width;
        }
        if !out_height.is_null() {
            *out_height = height;
        }
        if !out_len.is_null() {
            *out_len = rgba.len();
        }
    }
    let ptr = rgba.as_mut_ptr();
    std::mem::forget(rgba);
    ptr
}

/// kotori_poll_video_frame のバッファを解放する。
///
/// # Safety
/// `ptr` / `len` は kotori_poll_video_frame が返した組み合わせであること。
#[no_mangle]
pub unsafe extern "C" fn kotori_free_buffer(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    // poll 側は Vec<u8>（len == capacity の RGBA フレーム）を forget している。
    drop(unsafe { Vec::from_raw_parts(ptr, len, len) });
}

/// このクレートが返した文字列を解放する。NULL 可。
///
/// # Safety
/// `ptr` は kotori_version / kotori_generate_room_code / kotori_status_text
/// のいずれかが返したポインタか NULL であること。
#[no_mangle]
pub unsafe extern "C" fn kotori_free_string(ptr: *mut c_char) {
    if ptr.is_null() {
        return;
    }
    drop(unsafe { CString::from_raw(ptr) });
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

        for _ in 0..100 {
            shared.push_audio(&[0; 960]);
            shared.audio.drain(..480);
        }
        assert!(shared.audio.len() <= MAX_PLAYBACK_SAMPLES);
    }

    #[test]
    fn reset_clears_joined_state_so_user_can_rejoin() {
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

        shared.reset("切断されました");

        assert!(!shared.joined);
        assert!(!shared.muted);
        assert!(!shared.sharing);
        assert!(shared.peers.is_empty());
        assert!(shared.video.is_none());
        assert_eq!(shared.status_text(), "切断されました");
    }

    #[test]
    fn status_text_reflects_peers_and_speaking() {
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

    #[test]
    fn stale_generation_disconnected_does_not_reset_rejoined_state() {
        // 再入室後（世代42・入室中）に旧世代の Disconnected が遅れて
        // 届いても状態を reset しない。現行世代の切断は従来どおり効く。
        {
            let mut shared = lock_shared();
            shared.generation = 42;
            shared.joined = true;
            shared.note.clear();
        }
        let runtime = Runtime::new().unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(CallEvent::Disconnected).unwrap();
        drop(tx);
        runtime.block_on(event_loop(rx, 41));
        assert!(lock_shared().joined, "旧世代の切断で再入室後の状態が消えた");

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(CallEvent::Disconnected).unwrap();
        drop(tx);
        runtime.block_on(event_loop(rx, 42));
        let mut shared = lock_shared();
        assert!(!shared.joined);
        assert_eq!(shared.generation, 42, "reset で世代が戻ってはいけない");
        shared.reset("未接続");
    }

    #[test]
    fn c_abi_strings_roundtrip_and_free() {
        unsafe {
            let version = kotori_version();
            assert!(!version.is_null());
            let text = CStr::from_ptr(version).to_str().unwrap().to_owned();
            assert!(text.starts_with("kotori-core "));
            kotori_free_string(version);

            let code = kotori_generate_room_code();
            assert!(!code.is_null());
            let code_text = CStr::from_ptr(code).to_str().unwrap().to_owned();
            assert_eq!(code_text.len(), 20);
            assert!(RoomCode::parse(&code_text).is_ok());
            kotori_free_string(code);

            let status = kotori_status_text();
            assert!(!status.is_null());
            kotori_free_string(status);
            kotori_free_string(std::ptr::null_mut()); // NULL は無害
        }
    }

    #[test]
    fn c_abi_null_inputs_are_rejected() {
        unsafe {
            assert!(!kotori_join_room(
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null()
            ));
            kotori_send_audio_pcm(std::ptr::null(), 0);
            kotori_send_screen_bgra(std::ptr::null(), 0, 0, 0);
            assert_eq!(kotori_poll_audio_pcm(std::ptr::null_mut(), 0), 0);
            let mut w = 9u32;
            let mut h = 9u32;
            let mut len = 9usize;
            // フレームが無ければ NULL + 寸法0（他テストと並行でも video は空のはず）
            let ptr = kotori_poll_video_frame(&mut w, &mut h, &mut len);
            if ptr.is_null() {
                assert_eq!((w, h, len), (0, 0, 0));
            } else {
                kotori_free_buffer(ptr, len);
            }
        }
    }
}
