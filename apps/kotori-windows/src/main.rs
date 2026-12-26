//! Kotori Call Windows 11 クライアント。
//!
//! シグナリング接続・WebRTC 通話・画面共有（最大60fps）は
//! kotori-client が担当し、ここは UI とデバイス入出力だけを持つ。

// Windows では GUI サブシステムで起動し、コンソール窓を出さない。
// cfg_attr なので Linux / macOS での開発起動には影響しない。
#![cfg_attr(windows, windows_subsystem = "windows")]

#[allow(dead_code)] // audio feature 無効時は変換関数のみ（テスト対象）
mod audio;
mod screen;

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender};
use std::sync::Arc;

use eframe::egui;
use kotori_client::{CallConfig, CallEvent};
use kotori_core::{
    is_tailscale_ipv4, pick_invite_ipv4, AdaptiveController, DeviceTier, InviteKind,
    ScreenShareProfile,
};
use kotori_protocol::{Invite, PeerInfo, RoomCode, PUBLIC_SIGNALING_URL};

/// 内蔵シグナリングサーバーのポート（「部屋を作る」用）。
const HOST_PORT: u16 = 8080;
/// winget が使えない／失敗した時の公式ダウンロードページ。
const TAILSCALE_DOWNLOAD_URL: &str = "https://tailscale.com/download";
/// Tailscale IP の再検出間隔（インストール・ログイン後に自動で気づくため）。
const TAILSCALE_RECHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
/// マイクPCMキュー（cpalコールバック→転送スレッド）の上限。満杯なら捨てる。
#[cfg_attr(not(feature = "audio"), allow(dead_code))]
const MIC_PCM_QUEUE: usize = 4;
/// 転送済みで通話スレッド未処理のマイクPCM上限（無制限チャネルでも溜めない）。
const MIC_IN_FLIGHT: usize = 8;
/// マイク音量メーター通知キューの上限（満杯なら捨てる。表示は次で追いつく）。
#[cfg_attr(not(feature = "audio"), allow(dead_code))]
const MIC_LEVEL_QUEUE: usize = 4;
/// 画面フレームキュー（キャプチャ→転送スレッド）の上限。BGRAは大きいので
/// 少なくし、転送側で最新フレームだけ残して古い分を捨てる。
const SCREEN_FRAME_QUEUE: usize = 2;
/// 転送済みで通話スレッド未処理の画面フレーム上限。
const SCREEN_IN_FLIGHT: usize = 1;

// Kotori 本体（軽くて、静かな、みんなの巣）に寄せた配色:
// 温かい生成り色の背景、墨色の文字、葉っぱの緑のアクセント、巣の茶色。
const BG: egui::Color32 = egui::Color32::from_rgb(250, 246, 238);
const CARD: egui::Color32 = egui::Color32::from_rgb(255, 253, 248);
const INK: egui::Color32 = egui::Color32::from_rgb(46, 42, 38);
const MUTED: egui::Color32 = egui::Color32::from_rgb(122, 114, 104);
const LEAF: egui::Color32 = egui::Color32::from_rgb(95, 122, 94);
const NEST: egui::Color32 = egui::Color32::from_rgb(166, 124, 82);
/// 警告・エラー表示用（生成り背景でも読める赤茶）。
const WARN: egui::Color32 = egui::Color32::from_rgb(176, 64, 48);

/// 日本語フォント候補（優先順）。Windows 11 標準の游ゴシック→メイリオ→
/// MS ゴシックを最優先にし、Linux/macOS 開発環境向け候補を後ろに置く。
/// exeにフォントを同梱せず、OSのフォントを起動時に読むので
/// exeサイズは増えない（軽さ維持）。
const JAPANESE_FONT_FILES: &[&str] = &[
    "YuGothM.ttc",  // 游ゴシック Medium（Windows 10/11 標準）
    "YuGothR.ttc",  // 游ゴシック Regular
    "meiryo.ttc",   // メイリオ
    "msgothic.ttc", // MS ゴシック
    "BIZ-UDGothicR.ttc",
    // Linux（/usr/share/fonts/opentype/noto/ など配下に置かれる）
    "NotoSansCJK-Regular.ttc",
    "NotoSansCJKjp-Regular.otf",
    "NotoSansJP-Regular.otf",
    "NotoSansJP-Regular.ttf",
    "NotoSansJP[wght].ttf",
    "ipaexg.ttf", // IPAexゴシック
    "ipag.ttf",   // IPAゴシック
    "ipagp.ttf",  // IPA Pゴシック
    "TakaoGothic.ttf",
    "VL-Gothic-Regular.ttf",
    // macOS
    "Hiragino Sans GB.ttc",
];
/// 絵文字フォント候補（🐦🟢🎙などの表示用）。
const EMOJI_FONT_FILES: &[&str] = &["seguiemj.ttf"];

/// フォントを探すディレクトリ候補。Windowsは %WINDIR%\Fonts が本命。
fn font_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(windir) = std::env::var("WINDIR") {
        dirs.push(std::path::PathBuf::from(windir).join("Fonts"));
    }
    dirs.push(std::path::PathBuf::from(r"C:\Windows\Fonts"));
    // 開発用フォールバック（Linux/macOSで起動した場合）。
    // Linuxは /usr/share/fonts/opentype/noto/ のように一段深い場所に
    // 置かれるため、配下を再帰探索する（find_font 参照）。
    dirs.push(std::path::PathBuf::from("/usr/share/fonts"));
    dirs.push(std::path::PathBuf::from("/usr/local/share/fonts"));
    if let Ok(home) = std::env::var("HOME") {
        let home = std::path::PathBuf::from(home);
        dirs.push(home.join(".local/share/fonts"));
        dirs.push(home.join(".fonts"));
    }
    dirs.push(std::path::PathBuf::from("/System/Library/Fonts"));
    dirs.push(std::path::PathBuf::from("/Library/Fonts"));
    dirs
}

/// フォント探索で潜る深さの上限（シンボリックリンクの循環でも止まる）。
const FONT_SEARCH_MAX_DEPTH: usize = 6;

/// ディレクトリ配下を再帰探索し、候補に一致したファイルを全部集める。
/// Linux の /usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc のように
/// サブディレクトリに置かれたフォントも見つける。
fn collect_fonts_in_tree(
    root: &std::path::Path,
    file_names: &[&str],
    found: &mut Vec<(usize, std::path::PathBuf)>,
) {
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if depth < FONT_SEARCH_MAX_DEPTH {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Some(priority) = file_names.iter().position(|candidate| *candidate == name) {
                found.push((priority, path));
            }
        }
    }
}

/// 全ディレクトリを再帰探索し、見つかった候補を優先順位順に全部返す。
/// Windows候補（游ゴシック等）がどこかにあれば Linux候補より優先する。
/// 同じ候補が複数あればパスの辞書順（決定的に選ぶ）。
/// 先頭が読めない／壊れている場合に次の候補へ進めるよう、1件に絞らない。
fn find_font_candidates(
    dirs: &[std::path::PathBuf],
    file_names: &[&str],
) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for dir in dirs {
        collect_fonts_in_tree(dir, file_names, &mut found);
    }
    found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut seen = HashSet::new();
    found
        .into_iter()
        .map(|(_, path)| path)
        .filter(|path| seen.insert(path.clone()))
        .collect()
}

/// 候補のうち優先順位が最も高いフォントを返す（テスト・単純な用途向け）。
#[cfg(test)]
fn find_font(dirs: &[std::path::PathBuf], file_names: &[&str]) -> Option<std::path::PathBuf> {
    find_font_candidates(dirs, file_names).into_iter().next()
}

/// フォントファイルらしい先頭バイトか（TTC / OpenType / TrueType）。
/// 空ファイルや壊れたファイルを egui に渡すと描画時に落ちる恐れがあるため、
/// 登録前にここで弾いて次の候補へ進む。
fn is_font_bytes(bytes: &[u8]) -> bool {
    let Some(magic) = bytes.get(..4) else {
        return false;
    };
    magic == b"ttcf" || magic == b"OTTO" || magic == b"true" || magic == [0, 1, 0, 0]
}

/// 候補を優先順に試し、最初に読めたフォントの中身を返す。
/// 読めない／壊れている候補は飛ばして次を試す（全滅したら None）。
fn load_first_font(candidates: &[std::path::PathBuf]) -> Option<Vec<u8>> {
    candidates.iter().find_map(|path| {
        let bytes = std::fs::read(path).ok()?;
        is_font_bytes(&bytes).then_some(bytes)
    })
}

/// OSの日本語フォントを egui に登録する。egui既定フォントには日本語グリフが
/// 無く、そのままだと全部□（豆腐）になるため必須。
/// 候補は優先順に全部試し、読めない／壊れているものは飛ばして次へ進む。
/// 日本語フォントが全滅したら、UIに出す警告文を返す（起動は止めない）。
/// 警告文に英語も併記するのは、日本語が豆腐でも理由が読めるようにするため。
fn install_japanese_fonts(ctx: &egui::Context) -> Option<String> {
    let dirs = font_dirs();
    let mut fonts = egui::FontDefinitions::default();
    let mut loaded = false;
    let japanese = load_first_font(&find_font_candidates(&dirs, JAPANESE_FONT_FILES));
    let japanese_loaded = japanese.is_some();
    if let Some(bytes) = japanese {
        fonts.font_data.insert(
            "kotori-japanese".to_owned(),
            egui::FontData::from_owned(bytes),
        );
        // 日本語を最優先に（英数字も游ゴシックで統一され見た目が揃う）
        if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            family.insert(0, "kotori-japanese".to_owned());
        }
        if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
            family.push("kotori-japanese".to_owned());
        }
        loaded = true;
    }
    if let Some(bytes) = load_first_font(&find_font_candidates(&dirs, EMOJI_FONT_FILES)) {
        fonts
            .font_data
            .insert("kotori-emoji".to_owned(), egui::FontData::from_owned(bytes));
        for family in fonts.families.values_mut() {
            family.push("kotori-emoji".to_owned());
        }
        loaded = true;
    }
    if loaded {
        ctx.set_fonts(fonts);
    }
    if japanese_loaded {
        None
    } else {
        Some(
            "⚠ Japanese font could not be loaded. 日本語フォントを読み込めませんでした。             文字が□で表示される場合は、游ゴシックやメイリオが入っているか確認してね"
                .into(),
        )
    }
}

fn apply_kotori_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::light();
    visuals.panel_fill = BG;
    visuals.window_fill = CARD;
    visuals.extreme_bg_color = CARD;
    visuals.faint_bg_color = egui::Color32::from_rgb(243, 236, 224);
    visuals.override_text_color = Some(INK);
    visuals.hyperlink_color = LEAF;
    visuals.selection.bg_fill = egui::Color32::from_rgb(214, 226, 208);
    visuals.selection.stroke.color = LEAF;
    for w in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        w.rounding = egui::Rounding::same(10.0);
        w.fg_stroke.color = INK;
    }
    visuals.widgets.inactive.bg_fill = CARD;
    visuals.widgets.inactive.bg_stroke.color = egui::Color32::from_rgb(222, 212, 194);
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(238, 243, 232);
    visuals.widgets.hovered.bg_stroke.color = LEAF;
    visuals.widgets.active.bg_fill = LEAF;
    visuals.widgets.active.fg_stroke.color = egui::Color32::WHITE;
    ctx.set_visuals(visuals);
    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 10.0);
    style.spacing.button_padding = egui::vec2(14.0, 8.0);
    ctx.set_style(style);
}

/// 小鳥と巣のアイコンをその場で描く（画像ファイル不要で軽く）。
fn kotori_icon() -> egui::IconData {
    let size = 64usize;
    let mut rgba = vec![0u8; size * size * 4];
    let mut put = |x: i32, y: i32, c: (u8, u8, u8)| {
        if x >= 0 && y >= 0 && (x as usize) < size && (y as usize) < size {
            let i = (y as usize * size + x as usize) * 4;
            rgba[i..i + 4].copy_from_slice(&[c.0, c.1, c.2, 255]);
        }
    };
    for y in 0..size as i32 {
        for x in 0..size as i32 {
            let (dx, dy) = (x - 32, y - 32);
            if dx * dx + dy * dy <= 30 * 30 {
                put(x, y, (250, 246, 238)); // 生成りの丸背景
            }
            // 巣（下部の茶色い弧）
            let nest = ((x - 32) as f32 / 20.0).powi(2) + ((y - 42) as f32 / 9.0).powi(2);
            if nest <= 1.0 && y >= 40 {
                put(x, y, (166, 124, 82));
            }
            // 小鳥の体（葉っぱ色の楕円）と頭
            let body = ((x - 30) as f32 / 13.0).powi(2) + ((y - 34) as f32 / 11.0).powi(2);
            let head = (x - 40).pow(2) + (y - 24).pow(2);
            if body <= 1.0 || head <= 81 {
                put(x, y, (95, 122, 94));
            }
            // お腹
            let belly = ((x - 33) as f32 / 8.0).powi(2) + ((y - 38) as f32 / 7.0).powi(2);
            if belly <= 1.0 {
                put(x, y, (250, 246, 238));
            }
            if (x - 43).pow(2) + (y - 22).pow(2) <= 4 {
                put(x, y, (46, 42, 38)); // 目
            }
            if (48..=53).contains(&x) && (y - 25).abs() <= 53 - x {
                put(x, y, (217, 164, 65)); // くちばし
            }
        }
    }
    egui::IconData {
        rgba,
        width: size as u32,
        height: size as u32,
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([560.0, 640.0])
            .with_title("Kotori Call — 軽くて、静かな、みんなの巣。")
            .with_icon(kotori_icon()),
        ..Default::default()
    };
    eframe::run_native(
        "Kotori Call",
        options,
        Box::new(|cc| {
            let font_warning = install_japanese_fonts(&cc.egui_ctx);
            apply_kotori_theme(&cc.egui_ctx);
            let app = KotoriApp {
                font_warning,
                ..Default::default()
            };
            Ok(Box::new(app))
        }),
    )
}

/// マイク／画面の送信ゲート。入室・共有中だけ開き、セッション世代
/// （epoch）で「今のセッションで録れた分」だけを通す。未入室・接続中に
/// 録れた音声や、退出前の画面フレームが、入室・再入室後に遅れて相手へ
/// 届くことを防ぐ。
struct MediaGate {
    live: AtomicBool,
    epoch: Arc<AtomicU64>,
}

impl MediaGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            live: AtomicBool::new(false),
            epoch: Arc::new(AtomicU64::new(0)),
        })
    }

    /// キャプチャ側コールバックへ渡す世代カウンタ（取得時点の世代を付ける）。
    fn epoch_handle(&self) -> Arc<AtomicU64> {
        self.epoch.clone()
    }

    fn current_epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// 新しいセッションの世代を発行する（ゲートはまだ開けない）。
    /// 先に世代を通話スレッドへ伝えてから `open` することで、
    /// ミュート状態などの先行コマンドより音声が先に届かないようにする。
    fn begin(&self) -> u64 {
        self.epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn open(&self) {
        self.live.store(true, Ordering::SeqCst);
    }

    /// ゲートを閉じ、世代も進めて転送途中の分を無効化する。
    fn close(&self) {
        self.live.store(false, Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// この世代のメディアを相手へ送ってよいか。
    fn accepts(&self, epoch: u64) -> bool {
        self.live.load(Ordering::SeqCst) && self.current_epoch() == epoch
    }
}

/// 転送済み・未処理メディア数の上限。UIコマンド用チャネル自体は
/// 無制限でも、メディアだけはこの数を超えて溜まらない。
struct InFlightLimiter {
    limit: usize,
    count: AtomicUsize,
}

impl InFlightLimiter {
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            count: AtomicUsize::new(0),
        })
    }

    /// 枠を1つ取る。満杯なら false（呼び側はその分を捨てる）。
    fn try_acquire(&self) -> bool {
        let mut current = self.count.load(Ordering::SeqCst);
        loop {
            if current >= self.limit {
                return false;
            }
            match self.count.compare_exchange_weak(
                current,
                current + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    /// 通話スレッドが処理し終えたら枠を返す。
    fn release(&self) {
        let mut current = self.count.load(Ordering::SeqCst);
        loop {
            if current == 0 {
                return;
            }
            match self.count.compare_exchange_weak(
                current,
                current - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }
}

/// UI → 通話スレッドへの指示。
#[allow(dead_code)] // AudioPcm は audio feature 有効時に使う
enum UiCommand {
    Join {
        server_url: String,
        room_code: String,
        display_name: String,
    },
    /// 部屋を作る: 内蔵サーバーを起動（済みなら再利用）して生成コードで入室。
    CreateRoom {
        room_code: String,
        display_name: String,
    },
    /// 退出。接続中なら入室処理のキャンセルとして扱う。
    Leave,
    SetMuted(bool),
    /// 入室後に有効なマイク世代。これと合わないPCMは通話スレッドで捨てる。
    SetAudioEpoch(u64),
    /// 画面共有の開始/停止（開始時の世代と合わないフレームは捨てる）。
    SetSharing(bool, ScreenShareProfile, u64),
    AudioPcm(u64, Vec<i16>),
    ScreenBgra(u64, Vec<u8>, u32, u32),
}

/// 通話スレッド → UI への通知。
enum UiEvent {
    Joined(Vec<PeerInfo>),
    PeerJoined(PeerInfo),
    PeerLeft(String),
    PeerState(PeerInfo),
    SelfSpeaking(bool),
    SelfLevel(f32),
    PeerSpeaking(String, bool),
    /// 相手の画面（送信者の peer_id, 幅, 高さ, RGBA）。送信者ごとに分ける。
    RemoteVideo(String, u32, u32, Vec<u8>),
    Status(String),
    /// 友達に伝える接続先（ws://<このPCのIP>:8080/ws）と、その種類。
    InviteUrl(String, InviteKind),
    /// 切断。入室失敗などの理由があれば表示する（無ければ「切断しました」）。
    Disconnected(Option<String>),
}

struct KotoriApp {
    server_url: String,
    room_code: String,
    display_name: String,
    joined: bool,
    /// 入室処理中（連打で二重入室・幽霊参加者を作らないようボタンを止める）。
    connecting: bool,
    /// 自分が部屋を作った（内蔵サーバーでホスト中）か。
    hosting: bool,
    invite_url: Option<String>,
    invite_kind: Option<InviteKind>,
    /// 検出済みの Tailscale IP（100.64.0.0/10）。無ければインストールボタンを出す。
    tailscale_ip: Option<std::net::Ipv4Addr>,
    tailscale_checked_at: Option<std::time::Instant>,
    /// winget インストーラー実行中（連打で二重に開かない）。
    tailscale_installing: bool,
    tailscale_status: Option<String>,
    tailscale_install_tx: Sender<String>,
    tailscale_install_rx: Receiver<String>,
    muted: bool,
    sharing: bool,
    /// マイク確認結果（起動時/入室時に実際に開いて確かめる）。
    mic_status: Option<String>,
    mic_ok: bool,
    /// 起動直後に一度だけマイク確認を走らせるためのフラグ。
    mic_checked_at_start: bool,
    /// ローカルで測ったマイク音量（入室前でもメーターが動く）。
    mic_level_rx: Option<Receiver<f32>>,
    /// 画面共有を開始した時刻（フレームが来ない場合の警告用）。
    share_started_at: Option<std::time::Instant>,
    fps_cap: u32,
    controller: AdaptiveController,
    status: String,
    peers: BTreeMap<String, PeerInfo>,
    self_speaking: bool,
    self_level: f32,
    invite_paste: String,
    speaking_peers: HashSet<String>,
    cmd_tx: Sender<UiCommand>,
    event_rx: Receiver<UiEvent>,
    /// マイク送信ゲート（入室中だけ開く。音量メーターは閉じていても動く）。
    mic_gate: Arc<MediaGate>,
    /// 画面送信ゲート（共有中だけ開く）。
    screen_gate: Arc<MediaGate>,
    #[cfg_attr(not(feature = "audio"), allow(dead_code))]
    mic_in_flight: Arc<InFlightLimiter>,
    screen_in_flight: Arc<InFlightLimiter>,
    #[allow(dead_code)] // audio feature 有効時に使う
    playback: audio::PlaybackBuffer,
    #[cfg(feature = "audio")]
    audio_io: Option<audio::AudioIo>,
    screen_capture: Option<screen::ScreenCapture>,
    /// 選択できるモニタと、共有対象の index。
    displays: Vec<screen::DisplayInfo>,
    selected_display: usize,
    /// 静止画面の再送要求（新規ピア接続時に通話スレッドが立て、
    /// キャプチャスレッドが保持フレームを送り直す）。
    screen_resend: Arc<AtomicBool>,
    /// 相手の画面テクスチャ（送信者ごと。2人同時共有でも混線しない）。
    remote_textures: BTreeMap<String, egui::TextureHandle>,
    /// デコード済みで未描画の相手画面（送信者ごと）。
    remote_frames: BTreeMap<String, (u32, u32, Vec<u8>)>,
    /// 音声状態の前回表示分（デバイス切替・復帰を検知して表示を更新する）。
    #[cfg_attr(not(feature = "audio"), allow(dead_code))]
    audio_status_cache: Option<audio::AudioStatus>,
    #[cfg_attr(not(feature = "audio"), allow(dead_code))]
    audio_checked_at: Option<std::time::Instant>,
    /// 相手の画面フレームを最後に受け取った時刻（受信中は再描画を速くする）。
    last_remote_frame_at: Option<std::time::Instant>,
    /// 日本語フォントが全滅した時の警告（画面上部に出す）。
    font_warning: Option<String>,
    /// 表示名が空のまま作成／入室しようとした時のエラー（入力欄のすぐ下に出す）。
    name_error: Option<String>,
}

impl Default for KotoriApp {
    fn default() -> Self {
        let (cmd_tx, cmd_rx) = channel::<UiCommand>();
        let (event_tx, event_rx) = channel::<UiEvent>();
        let (tailscale_install_tx, tailscale_install_rx) = channel::<String>();
        let playback = audio::new_playback_buffer();
        let mic_in_flight = InFlightLimiter::new(MIC_IN_FLIGHT);
        let screen_in_flight = InFlightLimiter::new(SCREEN_IN_FLIGHT);
        let screen_resend = Arc::new(AtomicBool::new(false));
        spawn_call_thread(
            cmd_rx,
            event_tx,
            playback.clone(),
            mic_in_flight.clone(),
            screen_in_flight.clone(),
            screen_resend.clone(),
        );
        Self {
            server_url: PUBLIC_SIGNALING_URL.into(),
            room_code: String::new(),
            display_name: String::new(),
            joined: false,
            connecting: false,
            hosting: false,
            invite_url: None,
            invite_kind: None,
            tailscale_ip: tailscale_ip(),
            tailscale_checked_at: Some(std::time::Instant::now()),
            tailscale_installing: false,
            tailscale_status: None,
            tailscale_install_tx,
            tailscale_install_rx,
            muted: false,
            sharing: false,
            mic_status: None,
            mic_ok: false,
            mic_checked_at_start: false,
            mic_level_rx: None,
            share_started_at: None,
            fps_cap: 60,
            controller: AdaptiveController::new(DeviceTier::Modest),
            status: "未接続".into(),
            peers: BTreeMap::new(),
            self_speaking: false,
            self_level: 0.0,
            invite_paste: String::new(),
            speaking_peers: HashSet::new(),
            cmd_tx,
            event_rx,
            mic_gate: MediaGate::new(),
            screen_gate: MediaGate::new(),
            mic_in_flight,
            screen_in_flight,
            playback,
            #[cfg(feature = "audio")]
            audio_io: None,
            screen_capture: None,
            displays: screen::list_displays(),
            selected_display: 0,
            screen_resend,
            remote_textures: BTreeMap::new(),
            remote_frames: BTreeMap::new(),
            audio_status_cache: None,
            audio_checked_at: None,
            last_remote_frame_at: None,
            font_warning: None,
            name_error: None,
        }
    }
}

/// 友達に伝える接続先IPを選ぶ。Tailscale IP（100.64.0.0/10）があれば最優先
/// （ポート開放なしでインターネット越しの友達とつながれる）、
/// 無ければLAN IP。インターフェース列挙に失敗したらUDP connectの定番手口で補う。
fn invite_ip() -> Option<(std::net::Ipv4Addr, InviteKind)> {
    let mut candidates: Vec<std::net::Ipv4Addr> = Vec::new();
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if let std::net::IpAddr::V4(ip) = iface.ip() {
                candidates.push(ip);
            }
        }
    }
    if let Some(picked) = pick_invite_ipv4(candidates) {
        return Some(picked);
    }
    // フォールバック: パケットは送らず、OSが選ぶ送信元アドレスを取り出す
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) => pick_invite_ipv4([ip]),
        std::net::IpAddr::V6(_) => None,
    }
}

/// Tailscale IP（100.64.0.0/10）が付いていれば返す。無ければ None
/// （未インストールか、インストール済みでも未ログイン／未接続）。
fn tailscale_ip() -> Option<std::net::Ipv4Addr> {
    let ifaces = if_addrs::get_if_addrs().ok()?;
    ifaces.into_iter().find_map(|iface| match iface.ip() {
        std::net::IpAddr::V4(ip) if is_tailscale_ipv4(ip) => Some(ip),
        _ => None,
    })
}

/// URL を既定ブラウザで開く。
fn open_in_browser(url: &str) -> std::io::Result<()> {
    #[cfg(windows)]
    let mut command = {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut command = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };
    command.spawn().map(|_| ())
}

/// winget で Tailscale のインストーラーを別ウィンドウで開き、終わるまで待つ。
/// 無言インストールはしない（インストーラー画面で本人が進める）。
fn run_winget_install() -> std::io::Result<std::process::ExitStatus> {
    let mut command = std::process::Command::new("winget");
    command.args(["install", "Tailscale.Tailscale"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NEW_CONSOLE: winget の進捗・同意画面が見える別ウィンドウで開く
        command.creation_flags(0x0000_0010);
    }
    command.spawn()?.wait()
}

/// インストールを別スレッドで試し、結果メッセージを UI へ返す。
/// winget が無い／失敗したら公式ダウンロードページをブラウザで開く。
fn spawn_tailscale_install(result_tx: Sender<String>) {
    std::thread::spawn(move || {
        let message = match run_winget_install() {
            Ok(status) if status.success() => {
                "インストールが終わったよ。Tailscaleを開いてログインして、\
                 友達と同じtailnetに入ってね（接続できたら自動で表示が変わります）"
                    .to_string()
            }
            _ => match open_in_browser(TAILSCALE_DOWNLOAD_URL) {
                Ok(()) => "wingetで入れられなかったので、公式ダウンロードページを開きました。\
                           入れたあとTailscaleを開いてログインしてね"
                    .to_string(),
                Err(_) => format!(
                    "wingetでもブラウザでも開けませんでした。{TAILSCALE_DOWNLOAD_URL} \
                     から入れて、ログインしてね"
                ),
            },
        };
        let _ = result_tx.send(message);
    });
}

/// マイクが使えない時の案内文（理由＋直し方）。黙って無視しないための表示。
#[cfg_attr(not(feature = "audio"), allow(dead_code))]
fn mic_guidance(error: &str) -> String {
    format!(
        "⚠ マイクが使えません: {error}\n直し方: Windowsの設定 > プライバシーとセキュリティ > マイク で「マイクへのアクセス」と「デスクトップアプリがマイクにアクセスできるようにする」をオンにして、このアプリを再起動してね"
    )
}

/// 表示名を検証する。前後の空白を除いて空なら None
/// （空白だけの名前で入室して、友達側で誰か分からなくなるのを防ぐ）。
fn validate_display_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// 次の再描画までの間隔。相手の画面を受信中は約60fpsで描き直さないと
/// 共有映像がカクつく（100ms間隔だと実質10fpsに落ちる）ため短くする。
/// それ以外はイベント待ちなので軽く100ms。
fn repaint_delay(remote_frame_active: bool) -> std::time::Duration {
    if remote_frame_active {
        std::time::Duration::from_millis(16)
    } else {
        std::time::Duration::from_millis(100)
    }
}

/// PCMの音量レベル 0.0〜1.0（メーター表示用）。
#[cfg_attr(not(feature = "audio"), allow(dead_code))]
fn pcm_level(pcm: &[i16]) -> f32 {
    if pcm.is_empty() {
        return 0.0;
    }
    let rms = (pcm.iter().map(|s| (*s as f64).powi(2)).sum::<f64>() / pcm.len() as f64).sqrt();
    ((rms / i16::MAX as f64) * 4.0).clamp(0.0, 1.0) as f32
}

/// 入室タスクの結果。内蔵サーバーと招待先は、キャンセルされても
/// 通話スレッド側で回収できるよう結果に含めて返す。
struct JoinOutcome {
    result: Result<kotori_client::CallHandle, String>,
    invite: Option<(String, InviteKind)>,
    embedded: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
}

/// 入室処理の管理。入室は別タスクで走らせ、通話スレッドの select を
/// 止めない（接続中でも退出＝キャンセルを受け付けられる）。
///
/// キャンセル時にタスクを abort しない理由: join_room の内部では
/// 通話アクターが別タスクで動いており、入室 future を捨てても
/// アクターは部屋に入り続けて幽霊参加者になる。代わりに
/// 「孤児」として完了まで見届け、成功していたら即 leave する。
struct JoinManager {
    active: Option<tokio::task::JoinHandle<JoinOutcome>>,
    orphaned: Vec<tokio::task::JoinHandle<JoinOutcome>>,
}

impl JoinManager {
    fn new() -> Self {
        Self {
            active: None,
            orphaned: Vec::new(),
        }
    }

    fn is_connecting(&self) -> bool {
        self.active.is_some()
    }

    fn has_pending(&self) -> bool {
        self.active.is_some() || !self.orphaned.is_empty()
    }

    /// 入室タスクを開始する。接続中なら開始せず false
    /// （spawn 自体をしないので、捨てたタスクが幽霊入室することもない）。
    fn start_with(&mut self, spawn: impl FnOnce() -> tokio::task::JoinHandle<JoinOutcome>) -> bool {
        if self.active.is_some() {
            return false;
        }
        self.active = Some(spawn());
        true
    }

    /// 接続中の入室をキャンセル扱いにする。タスク自体は孤児として
    /// 完了まで見届ける（成功していたら回収時に即退出させる）。
    fn cancel_active(&mut self) -> bool {
        match self.active.take() {
            Some(task) => {
                self.orphaned.push(task);
                true
            }
            None => false,
        }
    }

    /// 終わった入室タスクを回収する。
    /// 戻り値は（現在の入室の結果, キャンセル済み入室の結果一覧）。
    async fn reap_finished(&mut self) -> (Option<Result<JoinOutcome, String>>, Vec<JoinOutcome>) {
        let mut active_outcome = None;
        if self
            .active
            .as_ref()
            .map(|task| task.is_finished())
            .unwrap_or(false)
        {
            if let Some(task) = self.active.take() {
                active_outcome = Some(
                    task.await
                        .map_err(|e| format!("入室処理が異常終了しました: {e}")),
                );
            }
        }
        let mut orphaned_outcomes = Vec::new();
        let mut i = 0;
        while i < self.orphaned.len() {
            if self.orphaned[i].is_finished() {
                let task = self.orphaned.remove(i);
                if let Ok(outcome) = task.await {
                    orphaned_outcomes.push(outcome);
                }
            } else {
                i += 1;
            }
        }
        (active_outcome, orphaned_outcomes)
    }
}

/// キーフレームを強制するためのプロファイル変種。
///
/// kotori-client にはキーフレーム要求 API が無いため、ビットレートを
/// 1bps だけ変えたプロファイルを `set_sharing` へ渡してエンコーダを
/// 再生成させ、次のフレームを IDR（キーフレーム）にさせる。
/// 画質・fps への影響は無い。crates 側に request_keyframe が
/// 追加されたらそちらへ置き換えること。
fn keyframe_variant_profile(profile: ScreenShareProfile, variant: bool) -> ScreenShareProfile {
    ScreenShareProfile {
        max_bitrate_bps: profile.max_bitrate_bps + u32::from(variant),
        ..profile
    }
}

/// 通話スレッド: tokio ランタイムで kotori-client を回す。
fn spawn_call_thread(
    cmd_rx: Receiver<UiCommand>,
    event_tx: Sender<UiEvent>,
    #[allow(dead_code)] // audio feature 有効時に使う
    playback: audio::PlaybackBuffer,
    mic_in_flight: Arc<InFlightLimiter>,
    screen_in_flight: Arc<InFlightLimiter>,
    screen_resend: Arc<AtomicBool>,
) {
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        runtime.block_on(async move {
            let mut handle: Option<kotori_client::CallHandle> = None;
            // 内蔵シグナリングサーバー（部屋を作った時に起動し、退出後も再利用する）
            let mut embedded_server: Option<tokio::task::JoinHandle<std::io::Result<()>>> = None;
            let mut joins = JoinManager::new();
            // 今のセッションで有効なメディア世代。合わない分は捨てる
            // （接続中・退出前に録れた音声/画面が遅れて届かないため）。
            let mut audio_epoch: Option<u64> = None;
            let mut screen_epoch: Option<u64> = None;
            // 共有中プロファイルと世代（新規ピア接続時のキーフレーム強制用）。
            let mut sharing_state: Option<(ScreenShareProfile, u64)> = None;
            let mut keyframe_variant = false;
            // 送信者ごとのデコーダ。1つを共有すると2人同時共有で
            // 互いの P フレームを参照して映像が混線・崩壊する。
            let mut decoders: BTreeMap<String, kotori_client::media::H264Decoder> =
                BTreeMap::new();
            // std mpsc を tokio 側で受けるための橋渡し
            let (bridge_tx, mut bridge_rx) = tokio::sync::mpsc::unbounded_channel();
            std::thread::spawn(move || {
                while let Ok(cmd) = cmd_rx.recv() {
                    if bridge_tx.send(cmd).is_err() {
                        break;
                    }
                }
            });
            loop {
                tokio::select! {
                    cmd = bridge_rx.recv() => {
                        match cmd {
                            Some(UiCommand::Join { server_url, room_code, display_name }) => {
                                if handle.is_none() && !joins.is_connecting() {
                                    audio_epoch = None;
                                    screen_epoch = None;
                                    sharing_state = None;
                                    decoders.clear();
                                    // 入室は別タスク。await 中も select が回るので
                                    // 接続中に退出（キャンセル）を受け付けられる。
                                    joins.start_with(|| {
                                        tokio::spawn(async move {
                                            JoinOutcome {
                                                result: kotori_client::join_room(
                                                    &server_url,
                                                    &room_code,
                                                    &display_name,
                                                    CallConfig::default(),
                                                )
                                                .await,
                                                invite: None,
                                                embedded: None,
                                            }
                                        })
                                    });
                                }
                            }
                            Some(UiCommand::CreateRoom { room_code, display_name }) => {
                                if handle.is_none() && !joins.is_connecting() {
                                    audio_epoch = None;
                                    screen_epoch = None;
                                    sharing_state = None;
                                    decoders.clear();
                                    let embedded = embedded_server.take();
                                    joins.start_with(|| {
                                        tokio::spawn(async move {
                                            let mut embedded = embedded;
                                            if embedded.is_none() {
                                                match kotori_signaling::start_embedded(HOST_PORT)
                                                    .await
                                                {
                                                    Ok(task) => embedded = Some(task),
                                                    Err(e)
                                                        if e.kind()
                                                            == std::io::ErrorKind::AddrInUse =>
                                                    {
                                                        // 既に起動済み（前回の自分など）。
                                                        // そのまま再利用する
                                                    }
                                                    Err(e) => {
                                                        return JoinOutcome {
                                                            result: Err(format!(
                                                                "内蔵サーバーを起動できませんでした: {e}"
                                                            )),
                                                            invite: None,
                                                            embedded: None,
                                                        };
                                                    }
                                                }
                                            }
                                            let invite = invite_ip().map(|(ip, kind)| {
                                                (format!("ws://{ip}:{HOST_PORT}/ws"), kind)
                                            });
                                            let server_url =
                                                format!("ws://127.0.0.1:{HOST_PORT}/ws");
                                            JoinOutcome {
                                                result: kotori_client::join_room(
                                                    &server_url,
                                                    &room_code,
                                                    &display_name,
                                                    CallConfig::default(),
                                                )
                                                .await,
                                                invite,
                                                embedded,
                                            }
                                        })
                                    });
                                }
                            }
                            Some(UiCommand::Leave) => {
                                audio_epoch = None;
                                screen_epoch = None;
                                sharing_state = None;
                                decoders.clear();
                                if let Some(h) = handle.take() { h.leave(); }
                                // 接続中なら入室をキャンセル扱いにし、UIは即
                                // 切断表示へ戻す。入室が後から成功しても
                                // 回収時に即退出させるので幽霊入室しない。
                                joins.cancel_active();
                                let _ = event_tx.send(UiEvent::Disconnected(None));
                            }
                            Some(UiCommand::SetMuted(m)) => {
                                if let Some(h) = &handle { h.set_muted(m); }
                            }
                            Some(UiCommand::SetAudioEpoch(epoch)) => {
                                if handle.is_some() {
                                    audio_epoch = Some(epoch);
                                }
                            }
                            Some(UiCommand::SetSharing(s, profile, epoch)) => {
                                screen_epoch = if s && handle.is_some() {
                                    Some(epoch)
                                } else {
                                    None
                                };
                                if s && handle.is_some() {
                                    // 共有開始・モニタ切替（世代変更）では
                                    // エンコーダを再生成して最初のフレームを
                                    // キーフレームにする（途中参加者・解像度
                                    // 変更でもすぐ映る）。fps変更は同世代なので
                                    // ここでは切り替えない。
                                    let restarted = sharing_state
                                        .map(|(_, prev_epoch)| prev_epoch != epoch)
                                        .unwrap_or(true);
                                    if restarted {
                                        keyframe_variant = !keyframe_variant;
                                    }
                                    sharing_state = Some((profile, epoch));
                                    if let Some(h) = &handle {
                                        h.set_sharing(
                                            true,
                                            keyframe_variant_profile(profile, keyframe_variant),
                                        );
                                    }
                                } else {
                                    if !s {
                                        sharing_state = None;
                                    }
                                    if let Some(h) = &handle { h.set_sharing(s, profile); }
                                }
                            }
                            Some(UiCommand::AudioPcm(epoch, pcm)) => {
                                mic_in_flight.release();
                                if audio_epoch == Some(epoch) {
                                    if let Some(h) = &handle { h.send_audio_pcm(pcm); }
                                }
                            }
                            Some(UiCommand::ScreenBgra(epoch, data, w, h)) => {
                                screen_in_flight.release();
                                if screen_epoch == Some(epoch) {
                                    if let Some(handle) = &handle {
                                        handle.send_screen_bgra(data, w, h);
                                    }
                                }
                            }
                            None => break,
                        }
                    }
                    // 入室タスクの完了を見張る（接続中・キャンセル済みの間だけ）。
                    // コマンド/イベントの受信はこの待ちで止まらない。
                    _ = tokio::time::sleep(std::time::Duration::from_millis(10)),
                        if joins.has_pending() =>
                    {
                        let (active_outcome, orphaned_outcomes) =
                            joins.reap_finished().await;
                        for outcome in orphaned_outcomes {
                            if embedded_server.is_none() {
                                embedded_server = outcome.embedded;
                            }
                            // キャンセル後に成功していた入室は即退出する。
                            if let Ok(h) = outcome.result {
                                h.leave();
                            }
                        }
                        if let Some(outcome) = active_outcome {
                            match outcome {
                                Ok(JoinOutcome { result: Ok(h), invite, embedded }) => {
                                    if embedded_server.is_none() {
                                        embedded_server = embedded;
                                    }
                                    let peers = h.peers.clone();
                                    handle = Some(h);
                                    let _ = event_tx.send(UiEvent::Joined(peers));
                                    if let Some((url, kind)) = invite {
                                        let _ = event_tx.send(UiEvent::InviteUrl(url, kind));
                                    }
                                }
                                Ok(JoinOutcome { result: Err(e), embedded, .. }) => {
                                    if embedded_server.is_none() {
                                        embedded_server = embedded;
                                    }
                                    audio_epoch = None;
                                    screen_epoch = None;
                                    let _ = event_tx
                                        .send(UiEvent::Disconnected(Some(e)));
                                }
                                Err(e) => {
                                    audio_epoch = None;
                                    screen_epoch = None;
                                    let _ = event_tx
                                        .send(UiEvent::Disconnected(Some(e)));
                                }
                            }
                        }
                    }
                    event = async {
                        match &mut handle {
                            Some(h) => h.events.recv().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        match event {
                            Some(CallEvent::PeerJoined(peer)) => {
                                let _ = event_tx.send(UiEvent::PeerJoined(peer));
                            }
                            Some(CallEvent::PeerLeft(id)) => {
                                decoders.remove(&id);
                                let _ = event_tx.send(UiEvent::PeerLeft(id));
                            }
                            Some(CallEvent::PeerState(peer)) => {
                                let _ = event_tx.send(UiEvent::PeerState(peer));
                            }
                            Some(CallEvent::SelfSpeaking(speaking)) => {
                                let _ = event_tx.send(UiEvent::SelfSpeaking(speaking));
                            }
                            Some(CallEvent::SelfLevel(level)) => {
                                let _ = event_tx.send(UiEvent::SelfLevel(level));
                            }
                            Some(CallEvent::Reconnecting { attempt, delay_secs }) => {
                                let _ = event_tx.send(UiEvent::Status(format!(
                                    "切断されました。自動で再接続します…（{attempt}回目、{delay_secs}秒後）"
                                )));
                            }
                            Some(CallEvent::PeerSpeaking { peer_id, speaking }) => {
                                let _ = event_tx.send(UiEvent::PeerSpeaking(peer_id, speaking));
                            }
                            Some(CallEvent::RemoteAudio { pcm, .. }) => {
                                audio::push_playback(&playback, &pcm);
                            }
                            Some(CallEvent::RemoteVideo { from, annexb }) => {
                                // 送信者専用のデコーダで復号する。
                                if !decoders.contains_key(&from) {
                                    if let Ok(dec) =
                                        kotori_client::media::H264Decoder::new()
                                    {
                                        decoders.insert(from.clone(), dec);
                                    }
                                }
                                if let Some(dec) = decoders.get_mut(&from) {
                                    if let Some((w, h, rgba)) = dec.decode_rgba(&annexb) {
                                        let _ = event_tx
                                            .send(UiEvent::RemoteVideo(from, w, h, rgba));
                                    }
                                }
                            }
                            Some(CallEvent::PeerConnected(_)) => {
                                let _ = event_tx.send(UiEvent::Status("通話接続できました".into()));
                                // 新しくつながった相手へ静止画面も届くよう、
                                // キーフレームを強制し、保持フレームを
                                // 送り直させる（画面が止まっていると
                                // キャプチャ側から新規フレームが来ないため）。
                                if let (Some((profile, _)), Some(h)) =
                                    (sharing_state, &handle)
                                {
                                    keyframe_variant = !keyframe_variant;
                                    h.set_sharing(
                                        true,
                                        keyframe_variant_profile(profile, keyframe_variant),
                                    );
                                    screen_resend.store(true, Ordering::SeqCst);
                                }
                            }
                            Some(CallEvent::Error(e)) => {
                                let _ = event_tx.send(UiEvent::Status(e));
                            }
                            Some(CallEvent::Disconnected) => {
                                handle = None;
                                audio_epoch = None;
                                screen_epoch = None;
                                sharing_state = None;
                                decoders.clear();
                                let _ = event_tx.send(UiEvent::Disconnected(None));
                            }
                            Some(CallEvent::Joined { peers, .. }) => {
                                // 再入室では peer_id が変わるのでデコーダも作り直す
                                decoders.clear();
                                // 自動再接続で再入室したとき参加者一覧を更新する
                                let _ = event_tx.send(UiEvent::Joined(peers));
                            }
                            None => {
                                // イベントが尽きたら UI を入室中のまま固まらせない
                                if handle.take().is_some() {
                                    audio_epoch = None;
                                    screen_epoch = None;
                                    sharing_state = None;
                                    decoders.clear();
                                    let _ = event_tx.send(UiEvent::Disconnected(None));
                                }
                            }
                        }
                    }
                }
            }
        });
    });
}

impl KotoriApp {
    fn drain_events(&mut self, ctx: &egui::Context) {
        while let Ok(event) = self.event_rx.try_recv() {
            match event {
                UiEvent::Joined(peers) => {
                    self.joined = true;
                    self.connecting = false;
                    // 入室前にミュートしていた／前回ミュートで退出した場合は
                    // 新しいセッション（既定はミュート解除）へ状態を合わせる。
                    // 合わせないと UI はミュート表示なのに声が相手へ届く。
                    // マイクゲートを開くより先に送って順序を保証する。
                    if self.muted {
                        let _ = self.cmd_tx.send(UiCommand::SetMuted(true));
                    }
                    // 新しい世代を発行して通話スレッドへ伝えてからゲートを開く。
                    // 接続中・入室前に録れたPCMは世代が合わず捨てられるので、
                    // 古い音声が入室後に遅れて相手へ届かない。
                    let epoch = self.mic_gate.begin();
                    let _ = self.cmd_tx.send(UiCommand::SetAudioEpoch(epoch));
                    self.mic_gate.open();
                    self.self_speaking = false;
                    self.speaking_peers.clear();
                    self.peers = peers.into_iter().map(|p| (p.peer_id.clone(), p)).collect();
                    // 再入室では peer_id が変わるため前の画面は捨てる
                    self.remote_textures.clear();
                    self.remote_frames.clear();
                    self.status = format!("部屋 {} に入室しました", self.room_code);
                    self.start_audio();
                }
                UiEvent::PeerJoined(peer) => {
                    self.status = format!("{} が入室しました", peer.display_name);
                    self.peers.insert(peer.peer_id.clone(), peer);
                }
                UiEvent::PeerLeft(id) => {
                    self.speaking_peers.remove(&id);
                    self.remote_textures.remove(&id);
                    self.remote_frames.remove(&id);
                    if let Some(peer) = self.peers.remove(&id) {
                        self.status = format!("{} が退出しました", peer.display_name);
                    }
                }
                UiEvent::PeerState(peer) => {
                    if peer.muted {
                        self.speaking_peers.remove(&peer.peer_id);
                    }
                    if !peer.sharing {
                        // 共有を止めた相手の画面は残さない
                        self.remote_textures.remove(&peer.peer_id);
                        self.remote_frames.remove(&peer.peer_id);
                    }
                    self.peers.insert(peer.peer_id.clone(), peer);
                }
                UiEvent::SelfSpeaking(speaking) => {
                    self.self_speaking = speaking && !self.muted;
                }
                UiEvent::SelfLevel(level) => {
                    self.self_level = if self.muted { 0.0 } else { level };
                }
                UiEvent::PeerSpeaking(id, speaking) => {
                    if speaking {
                        self.speaking_peers.insert(id);
                    } else {
                        self.speaking_peers.remove(&id);
                    }
                }
                UiEvent::RemoteVideo(peer_id, w, h, rgba) => {
                    self.remote_frames.insert(peer_id, (w, h, rgba));
                    self.last_remote_frame_at = Some(std::time::Instant::now());
                }
                UiEvent::Status(s) => self.status = s,
                UiEvent::InviteUrl(url, kind) => {
                    self.invite_url = Some(url);
                    self.invite_kind = Some(kind);
                }
                UiEvent::Disconnected(reason) => {
                    // マイク・画面の送信を止める（音量メーターは動き続ける）。
                    // 世代も進むので、転送途中の分も相手へ届かない。
                    self.mic_gate.close();
                    self.screen_gate.close();
                    self.joined = false;
                    self.connecting = false;
                    self.hosting = false;
                    self.invite_url = None;
                    self.invite_kind = None;
                    self.sharing = false;
                    self.screen_capture = None;
                    self.share_started_at = None;
                    self.peers.clear();
                    self.self_speaking = false;
                    self.self_level = 0.0;
                    self.speaking_peers.clear();
                    // 退出後に前の相手の画面を残さない
                    self.remote_frames.clear();
                    self.remote_textures.clear();
                    self.last_remote_frame_at = None;
                    self.status = reason.unwrap_or_else(|| "切断しました".into());
                }
            }
            ctx.request_repaint();
        }
        // 送信者ごとにテクスチャを更新する（同時共有でも上書きし合わない）。
        for (peer_id, (w, h, rgba)) in std::mem::take(&mut self.remote_frames) {
            let image = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
            match self.remote_textures.get_mut(&peer_id) {
                Some(texture) => texture.set(image, egui::TextureOptions::LINEAR),
                None => {
                    let texture = ctx.load_texture(
                        format!("remote-screen-{peer_id}"),
                        image,
                        egui::TextureOptions::LINEAR,
                    );
                    self.remote_textures.insert(peer_id, texture);
                }
            }
        }
    }

    /// 作成／入室の前に表示名を検証する。空なら入力欄のすぐ下に出る
    /// エラーをセットして None を返す。呼び側はこれが Some の時だけ
    /// ルームコード生成などの招待情報の上書きへ進むこと
    /// （失敗した時に貼ってあった招待情報まで消さないため）。
    fn validated_display_name(&mut self) -> Option<String> {
        match validate_display_name(&self.display_name) {
            Some(name) => {
                self.name_error = None;
                Some(name)
            }
            None => {
                self.name_error = Some("⚠ 表示名を入れてね（友達に表示される名前だよ）".into());
                None
            }
        }
    }

    /// Tailscale の接続状態を定期的に再検出し、インストール結果を取り込む。
    fn refresh_tailscale(&mut self) {
        while let Ok(message) = self.tailscale_install_rx.try_recv() {
            self.tailscale_installing = false;
            self.tailscale_status = Some(message);
            self.tailscale_checked_at = None; // すぐに再検出する
        }
        let due = self
            .tailscale_checked_at
            .map(|at| at.elapsed() >= TAILSCALE_RECHECK_INTERVAL)
            .unwrap_or(true);
        if due {
            let was_connected = self.tailscale_ip.is_some();
            self.tailscale_ip = tailscale_ip();
            self.tailscale_checked_at = Some(std::time::Instant::now());
            if self.tailscale_ip.is_some() && !was_connected {
                self.tailscale_installing = false;
                self.tailscale_status = None;
            }
        }
    }

    fn start_tailscale_install(&mut self) {
        if self.tailscale_installing || self.tailscale_ip.is_some() {
            return;
        }
        self.tailscale_installing = true;
        self.tailscale_status = Some(
            "Tailscaleのインストーラーを開いています。無言では入らないので、\
             開いた画面で進めてね。終わったらログインしてね"
                .into(),
        );
        spawn_tailscale_install(self.tailscale_install_tx.clone());
    }

    /// マイク/スピーカーを実際に開いて確認する。起動直後と入室時に呼ぶ。
    /// 開けなければ理由と直し方を mic_status に残して画面に出す。
    fn start_audio(&mut self) {
        #[cfg(feature = "audio")]
        {
            if self.audio_io.is_some() {
                return;
            }
            // 上限付きキュー。cpalコールバックは満杯なら捨てるので、
            // 接続中・未入室の間に古い音声が無制限に溜まることはない。
            let (tx, rx) = sync_channel::<(u64, Vec<i16>)>(MIC_PCM_QUEUE);
            let (level_tx, level_rx) = sync_channel::<f32>(MIC_LEVEL_QUEUE);
            self.mic_level_rx = Some(level_rx);
            let cmd_tx = self.cmd_tx.clone();
            let mic_gate = self.mic_gate.clone();
            let mic_in_flight = self.mic_in_flight.clone();
            std::thread::spawn(move || {
                while let Ok((epoch, pcm)) = rx.recv() {
                    // 入室前でもメーターが動くようローカルで音量を測る
                    // （満杯なら捨てる。表示は次の通知で追いつく）。
                    let _ = level_tx.try_send(pcm_level(&pcm));
                    // 未入室・接続中（ゲートが閉じている／世代が古い）は破棄。
                    // 入室後に古い音声が遅れて届かないようにする。
                    if !mic_gate.accepts(epoch) {
                        continue;
                    }
                    if !mic_in_flight.try_acquire() {
                        continue;
                    }
                    if cmd_tx.send(UiCommand::AudioPcm(epoch, pcm)).is_err() {
                        mic_in_flight.release();
                        break;
                    }
                }
            });
            // 監視スレッドがデバイス消失・既定変更を検知して開き直す。
            // ここでは初回の結果を表示し、以降の変化は
            // refresh_audio_status が拾って表示を更新する。
            let io = audio::start(tx, self.mic_gate.epoch_handle(), self.playback.clone());
            let status = io.status();
            self.audio_io = Some(io);
            self.apply_audio_status(status);
        }
        #[cfg(not(feature = "audio"))]
        {
            self.mic_ok = false;
            self.mic_status = Some("⚠ このビルドはマイク機能なしです（audio feature 無効）".into());
        }
    }

    /// 音声状態を表示へ反映する（初回・デバイス切替・復帰で共通）。
    #[cfg_attr(not(feature = "audio"), allow(dead_code))]
    fn apply_audio_status(&mut self, status: audio::AudioStatus) {
        if let Some(error) = &status.input_error {
            self.mic_ok = false;
            self.mic_status = Some(mic_guidance(error));
        } else {
            self.mic_ok = true;
            self.mic_status = Some(format!(
                "🎙 マイクOK（{}）。話すと下のメーターが動くよ",
                status.input_name.as_deref().unwrap_or("マイク")
            ));
        }
        if let Some(error) = &status.output_error {
            let note = format!("⚠ スピーカーが使えません: {error}");
            self.mic_status = Some(match self.mic_status.take() {
                Some(prev) => format!("{prev}\n{note}"),
                None => note,
            });
        }
        self.audio_status_cache = Some(status);
    }

    /// デバイス切替・消失・復帰を定期的に確認し、表示を追従させる。
    fn refresh_audio_status(&mut self) {
        #[cfg(feature = "audio")]
        {
            let due = self
                .audio_checked_at
                .map(|at| at.elapsed() >= std::time::Duration::from_millis(500))
                .unwrap_or(true);
            if !due {
                return;
            }
            self.audio_checked_at = Some(std::time::Instant::now());
            if let Some(io) = &self.audio_io {
                let status = io.status();
                if self.audio_status_cache.as_ref() != Some(&status) {
                    self.apply_audio_status(status);
                }
            }
        }
    }

    /// マイクを閉じて開き直す（権限を直した後の再確認用）。
    /// 通常は監視スレッドが自動で復帰するので、これは最後の手段。
    fn recheck_mic(&mut self) {
        #[cfg(feature = "audio")]
        {
            self.audio_io = None;
            self.audio_status_cache = None;
        }
        self.start_audio();
    }

    /// 画面共有のfps上限（30/60）を切り替える。共有中ならキャプチャと
    /// クライアント側プロファイルの両方へ即反映する（60へ戻す場合も同じ）。
    fn set_fps_cap(&mut self, fps: u32) {
        self.fps_cap = fps;
        self.controller.set_user_fps_cap(fps);
        let profile = self.controller.profile();
        if let Some(capture) = &self.screen_capture {
            capture.set_fps(profile.max_fps);
        }
        if self.sharing {
            let epoch = self.screen_gate.current_epoch();
            let _ = self
                .cmd_tx
                .send(UiCommand::SetSharing(true, profile, epoch));
        }
    }

    /// キャプチャを開始する。成功したら共有世代を返す。
    /// 失敗したらゲートを閉じた状態で理由を返す（共有中表示にしない）。
    fn start_capture(&mut self, profile: ScreenShareProfile) -> Result<u64, String> {
        // 上限付きキュー＋最新優先: BGRAは大きいので古いフレームを溜めない。
        let epoch = self.screen_gate.begin();
        self.screen_gate.open();
        self.screen_resend.store(false, Ordering::SeqCst);
        let (tx, rx) = sync_channel::<screen::ScreenFrame>(SCREEN_FRAME_QUEUE);
        let cmd_tx = self.cmd_tx.clone();
        let screen_gate = self.screen_gate.clone();
        let screen_in_flight = self.screen_in_flight.clone();
        std::thread::spawn(move || {
            while let Ok(mut frame) = rx.recv() {
                // 溜まっていたら最新フレームだけ残し、古い分は捨てる。
                while let Ok(newer) = rx.try_recv() {
                    frame = newer;
                }
                let (epoch, data, w, h) = frame;
                if !screen_gate.accepts(epoch) {
                    continue;
                }
                if !screen_in_flight.try_acquire() {
                    continue;
                }
                // 実際に送る分だけ Arc からコピーする。
                if cmd_tx
                    .send(UiCommand::ScreenBgra(epoch, (*data).clone(), w, h))
                    .is_err()
                {
                    screen_in_flight.release();
                    break;
                }
            }
        });
        match screen::start(screen::CaptureRequest {
            tx,
            fps: profile.max_fps,
            epoch: self.screen_gate.epoch_handle(),
            display_index: self.selected_display,
            resend: self.screen_resend.clone(),
        }) {
            Ok(capture) => {
                self.screen_capture = Some(capture);
                self.share_started_at = Some(std::time::Instant::now());
                Ok(epoch)
            }
            Err(e) => {
                self.screen_gate.close();
                self.screen_capture = None;
                Err(e)
            }
        }
    }

    fn toggle_sharing(&mut self) {
        let profile = self.controller.profile();
        if self.sharing {
            self.sharing = false;
            self.screen_capture = None;
            self.share_started_at = None;
            // 先にゲートを閉じて、転送途中のフレームも届かないようにする。
            self.screen_gate.close();
            let _ = self.cmd_tx.send(UiCommand::SetSharing(false, profile, 0));
            self.status = "画面共有を止めました".into();
            return;
        }
        // 先に実際にキャプチャを開始し、成功してから「共有中」にする。
        match self.start_capture(profile) {
            Ok(epoch) => {
                self.sharing = true;
                let _ = self
                    .cmd_tx
                    .send(UiCommand::SetSharing(true, profile, epoch));
                self.status = "画面共有を開始しました".into();
            }
            Err(e) => {
                self.sharing = false;
                self.status = format!(
                    "⚠ 画面共有を開始できませんでした: {e}（他のアプリが画面を使っていないか確認してね）"
                );
            }
        }
    }

    /// 共有するモニタを切り替える。共有中ならキャプチャを開き直し、
    /// 新しい世代で送り直す（解像度変更に合わせてキーフレームも出る）。
    fn select_display(&mut self, index: usize) {
        if index == self.selected_display {
            return;
        }
        self.selected_display = index;
        if !self.sharing {
            return;
        }
        let profile = self.controller.profile();
        self.screen_capture = None;
        self.screen_gate.close();
        match self.start_capture(profile) {
            Ok(epoch) => {
                let _ = self
                    .cmd_tx
                    .send(UiCommand::SetSharing(true, profile, epoch));
                self.status = format!("モニタ{}の共有に切り替えました", index + 1);
            }
            Err(e) => {
                self.sharing = false;
                self.share_started_at = None;
                let _ = self.cmd_tx.send(UiCommand::SetSharing(false, profile, 0));
                self.status = format!("⚠ モニタを切り替えられませんでした: {e}");
            }
        }
    }

    /// モニタ一覧を再検出する（抜き差し後など）。
    fn refresh_displays(&mut self) {
        self.displays = screen::list_displays();
        if self.selected_display >= self.displays.len() {
            self.selected_display = 0;
        }
    }
}

impl eframe::App for KotoriApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_events(ctx);
        self.refresh_audio_status();
        if !self.mic_checked_at_start {
            // 起動直後にマイクを実際に開いて確認する（権限なしを入室前に知らせる）
            self.mic_checked_at_start = true;
            self.start_audio();
        }
        if let Some(rx) = &self.mic_level_rx {
            while let Ok(level) = rx.try_recv() {
                if !self.joined {
                    self.self_level = if self.muted { 0.0 } else { level };
                }
            }
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            // 既定ウィンドウ高さでは参加者・状態・予備方式が下に切れるため、
            // 全体を縦スクロール可能にする。
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
            ui.heading(
                egui::RichText::new(concat!("🐦 Kotori Call v", env!("CARGO_PKG_VERSION")))
                    .color(LEAF),
            );
            ui.label(
                egui::RichText::new("軽くて、静かな、みんなの巣。Kotoriの通話用だよ")
                    .color(MUTED),
            );
            ui.label(
                egui::RichText::new("ここは、あなたの巣。友達と軽く話そう")
                    .color(NEST)
                    .small(),
            );
            if let Some(font_warning) = &self.font_warning {
                ui.label(egui::RichText::new(font_warning).color(WARN).small());
            }
            ui.separator();

            // 入室中／接続中は入力欄と招待貼り付けを無効化する。
            // 途中で書き換えても今の通話には反映されず、表示と実態が
            // ずれて混乱するため（変える時は一度退出してもらう）。
            let inputs_enabled = !self.joined && !self.connecting;
            ui.add_enabled_ui(inputs_enabled, |ui| {
                ui.label("招待文を貼る（サーバーとコードを自動で入れる）");
                ui.horizontal(|ui| {
                    ui.text_edit_singleline(&mut self.invite_paste);
                    if ui.button("招待を読み取る").clicked() {
                        match Invite::parse(&self.invite_paste) {
                            Some(invite) => {
                                self.server_url = invite.server_url;
                                self.room_code = invite.room_code.as_str().to_string();
                                self.invite_paste.clear();
                                self.status =
                                    "招待を読み取りました。「部屋に入る」を押してね".into();
                            }
                            None => {
                                self.status =
                                    "招待文からサーバーとコードを読み取れませんでした".into();
                            }
                        }
                    }
                });
                ui.label("シグナリングサーバー");
                ui.add(
                    egui::TextEdit::singleline(&mut self.server_url)
                        .desired_width(f32::INFINITY),
                );
                ui.label("ルームコード（友達と共有）");
                ui.add(
                    egui::TextEdit::singleline(&mut self.room_code)
                        .desired_width(f32::INFINITY),
                );
                ui.label("表示名");
                ui.add(
                    egui::TextEdit::singleline(&mut self.display_name)
                        .id(egui::Id::new("kotori-display-name"))
                        .hint_text("例: あお（友達に表示される名前）")
                        .desired_width(f32::INFINITY),
                );
            });
            if !inputs_enabled {
                ui.small("入室中／接続中は変更できないよ。変える時は一度退出してね");
            }
            // 名前が入ったらエラーは消す。エラー自体はボタンのすぐ上で
            // 必ず目に入る位置に出す（画面下のステータスだと見落とすため）。
            if validate_display_name(&self.display_name).is_some() {
                self.name_error = None;
            }
            if let Some(name_error) = &self.name_error {
                ui.label(egui::RichText::new(name_error).color(WARN).strong());
            }

            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !self.joined && !self.connecting,
                        egui::Button::new(egui::RichText::new("🐦 部屋を作る").size(18.0)),
                    )
                    .clicked()
                {
                    // 表示名の検証が先。空ならここで止め、貼ってあった
                    // 招待情報（サーバー／コード）を上書きしない。
                    if let Some(display_name) = self.validated_display_name() {
                        // ログイン不要モード: 秘密コードを生成し公開ブローカー経由で入室。
                        // 友達は招待文を貼るだけ（アカウントもポート開放も不要）。
                        self.room_code = RoomCode::generate_secret().as_str().to_string();
                        self.server_url = PUBLIC_SIGNALING_URL.into();
                        self.hosting = true;
                        self.invite_url = Some(PUBLIC_SIGNALING_URL.into());
                        self.invite_kind = Some(InviteKind::Public);
                        self.mic_gate.close();
                        self.screen_gate.close();
                        self.connecting = true;
                        self.status = "ログイン不要モードで部屋を作っています…".into();
                        let _ = self.cmd_tx.send(UiCommand::Join {
                            server_url: self.server_url.clone(),
                            room_code: self.room_code.clone(),
                            display_name,
                        });
                    } else {
                        ui.memory_mut(|m| m.request_focus(egui::Id::new("kotori-display-name")));
                    }
                }
                if ui
                    .add_enabled(
                        !self.joined && !self.connecting,
                        egui::Button::new("部屋に入る"),
                    )
                    .clicked()
                {
                    if let Some(display_name) = self.validated_display_name() {
                        self.status = "接続中…".into();
                        self.mic_gate.close();
                        self.screen_gate.close();
                        self.connecting = true;
                        let _ = self.cmd_tx.send(UiCommand::Join {
                            server_url: self.server_url.clone(),
                            room_code: self.room_code.clone(),
                            display_name,
                        });
                    } else {
                        ui.memory_mut(|m| m.request_focus(egui::Id::new("kotori-display-name")));
                    }
                }
                // 接続中も押せる（入室キャンセル）。通話スレッドは入室を
                // 別タスクで回しているので、接続待ちでも即受け付ける。
                let leave_label = if self.connecting && !self.joined {
                    "キャンセル"
                } else {
                    "退出"
                };
                if ui
                    .add_enabled(
                        self.joined || self.connecting,
                        egui::Button::new(leave_label),
                    )
                    .clicked()
                {
                    self.mic_gate.close();
                    self.screen_gate.close();
                    if self.connecting && !self.joined {
                        self.status = "接続をキャンセルしています…".into();
                    }
                    let _ = self.cmd_tx.send(UiCommand::Leave);
                }
            });

            if self.joined && !self.room_code.is_empty() {
                ui.separator();
                ui.label("ルームコード（友達に伝えてね）");
                ui.horizontal(|ui| {
                    let code_size = if self.room_code.len() > 8 { 18.0 } else { 32.0 };
                    ui.label(egui::RichText::new(&self.room_code).size(code_size).strong());
                    if ui.button("コードをコピー").clicked() {
                        ctx.copy_text(self.room_code.clone());
                        self.status = "ルームコードをコピーしました".into();
                    }
                });
                if self.hosting {
                    if let Some(url) = &self.invite_url {
                        let kind_label = match self.invite_kind {
                            Some(InviteKind::Public) => {
                                "（ログイン不要・ポート開放不要）"
                            }
                            Some(InviteKind::Tailscale) => {
                                "（Tailscale経由・ポート開放不要）"
                            }
                            _ => "（同じWi-Fi/LAN内向け）",
                        };
                        ui.label(format!("友達の接続先サーバー: {url} {kind_label}"));
                        if ui.button("招待文をコピー").clicked() {
                            ctx.copy_text(format!(
                                "Kotori Callで話そう🐦 サーバー: {url} ルームコード: {}",
                                self.room_code
                            ));
                            self.status = "招待文をコピーしました".into();
                        }
                    }
                    match (self.invite_kind, self.tailscale_ip) {
                        (Some(InviteKind::Public), _) => {
                            ui.small(
                                "友達は招待文を貼って「部屋に入る」だけ。ログインもポート開放も不要です。接続情報は公開ブローカーを経由し、音声・画面は直接、つながりにくい回線ではTURN中継で届きます。招待文は友達以外に渡さないでね。",
                            );
                        }
                        (Some(InviteKind::Tailscale), _) => {
                            ui.small(
                                "Tailscale経由なのでポート開放は不要です。同じtailnetの友達は、招待文の接続先とコードでそのまま入れます。",
                            );
                        }
                        // 部屋を作った後にTailscaleへつないだ場合、この部屋の接続先はLAN用のまま
                        (_, Some(_)) => {
                            ui.small(
                                "Tailscale接続済みだけど、この部屋の接続先はLAN用です。退出して部屋を作り直すと、Tailscale経由の接続先になります。",
                            );
                        }
                        _ => {
                            ui.small(
                                "同じWi-Fi/LAN内の友達は上の接続先でそのまま入れます。インターネット越しの友達とは、ポート開放なしでつながれるTailscaleがおすすめです（全員が入れて同じtailnetに入るだけ。上のボタンから入れられます）。",
                            );
                        }
                    }
                    ui.small(
                        "LAN／Tailscaleで作った場合は、初回にWindowsファイアウォールでこのアプリの許可が必要なことがあります。直接つながらない回線ではTURN中継が使われるので、ポート開放は不要です。",
                    );
                }
            }

            ui.separator();
            ui.horizontal(|ui| {
                let mute_label = if self.muted {
                    "ミュート解除"
                } else {
                    "ミュート"
                };
                if ui.button(mute_label).clicked() {
                    self.muted = !self.muted;
                    if self.muted {
                        self.self_speaking = false;
                    }
                    let _ = self.cmd_tx.send(UiCommand::SetMuted(self.muted));
                }
                let share_label = if self.sharing {
                    "画面共有を止める"
                } else {
                    "画面を共有"
                };
                if ui
                    .add_enabled(self.joined, egui::Button::new(share_label))
                    .clicked()
                {
                    self.toggle_sharing();
                }
            });

            ui.horizontal(|ui| {
                ui.label("🎙 マイク音量");
                ui.add(
                    egui::ProgressBar::new(if self.muted { 0.0 } else { self.self_level })
                        .desired_width(160.0),
                );
                if self.muted {
                    ui.small("ミュート中");
                }
            });

            if let Some(mic_status) = &self.mic_status {
                let color = if self.mic_ok { LEAF } else { NEST };
                ui.label(egui::RichText::new(mic_status).color(color).small());
            }
            if !self.mic_ok && ui.button("マイクを再確認").clicked() {
                self.recheck_mic();
            }
            if self.sharing {
                let frames = self
                    .screen_capture
                    .as_ref()
                    .map(|c| c.frames_sent())
                    .unwrap_or(0);
                let capture_error = self.screen_capture.as_ref().and_then(|c| c.error());
                if let Some(error) = capture_error {
                    ui.label(egui::RichText::new(format!("⚠ {error}")).color(NEST).small());
                } else if frames == 0
                    && self
                        .share_started_at
                        .map(|at| at.elapsed() > std::time::Duration::from_secs(2))
                        .unwrap_or(false)
                {
                    ui.label(
                        egui::RichText::new(
                            "⚠ 画面共有中のはずなのにフレームが送れていません。一度止めて、もう一度開始してね",
                        )
                        .color(NEST)
                        .small(),
                    );
                } else {
                    ui.label(
                        egui::RichText::new(format!("🖥 画面共有中（送信フレーム {frames}）"))
                            .color(LEAF)
                            .small(),
                    );
                }
            } else if !self.joined {
                ui.small("画面共有は部屋に入ってから開始できるよ");
            }

            if self.displays.len() > 1 {
                let mut clicked_display = None;
                ui.horizontal(|ui| {
                    ui.label("共有するモニタ:");
                    for display in &self.displays {
                        let label = format!(
                            "モニタ{} ({}x{})",
                            display.index + 1,
                            display.width,
                            display.height
                        );
                        if ui
                            .selectable_label(self.selected_display == display.index, label)
                            .clicked()
                        {
                            clicked_display = Some(display.index);
                        }
                    }
                    if ui.small_button("再検出").clicked() {
                        self.refresh_displays();
                    }
                });
                if let Some(index) = clicked_display {
                    self.select_display(index);
                }
            }

            ui.horizontal(|ui| {
                ui.label("画面共有の上限:");
                if ui.selectable_label(self.fps_cap == 30, "30fps").clicked() {
                    self.set_fps_cap(30);
                }
                if ui.selectable_label(self.fps_cap == 60, "60fps").clicked() {
                    self.set_fps_cap(60);
                }
            });
            let p = self.controller.profile();
            ui.label(format!(
                "現在の共有プロファイル: {}x{} / 最大{}fps / {}kbps",
                p.max_width,
                p.max_height,
                p.max_fps,
                p.max_bitrate_bps / 1000
            ));

            ui.separator();
            ui.label("参加者");
            if self.joined {
                let mut label = if self.display_name.is_empty() {
                    "自分".to_string()
                } else {
                    format!("{}（自分）", self.display_name)
                };
                if self.self_speaking && !self.muted {
                    label = format!("🟢 {label} 🎙 話してます");
                }
                if self.muted {
                    label.push_str(" 🔇");
                }
                if self.sharing {
                    label.push_str(" 🖥 画面共有中");
                }
                if self.self_speaking && !self.muted {
                    ui.label(egui::RichText::new(label).color(LEAF).strong());
                } else {
                    ui.label(label);
                }
            }
            if self.peers.is_empty() {
                ui.small("（まだ誰もいません）");
            }
            for peer in self.peers.values() {
                let speaking = self.speaking_peers.contains(&peer.peer_id) && !peer.muted;
                let mut label = peer.display_name.clone();
                if speaking {
                    label = format!("🟢 {label} 🎙 話してます");
                }
                if peer.muted {
                    label.push_str(" 🔇");
                }
                if peer.sharing {
                    label.push_str(" 🖥 画面共有中");
                }
                if speaking {
                    ui.label(egui::RichText::new(label).color(LEAF).strong());
                } else {
                    ui.label(label);
                }
            }

            // 共有中の相手ごとに画面を表示する（同時共有でも並んで見える）。
            // 共有状態が届く前に来たフレームは、状態が届くまで出さない。
            let mut shown_screen = false;
            for (peer_id, texture) in &self.remote_textures {
                let Some(peer) = self.peers.get(peer_id) else {
                    continue;
                };
                if !peer.sharing {
                    continue;
                }
                if !shown_screen {
                    ui.separator();
                    shown_screen = true;
                }
                ui.label(format!("🖥 {} の画面", peer.display_name));
                let size = texture.size_vec2();
                let max_w = ui.available_width();
                let scale = (max_w / size.x).clamp(0.0, 1.0);
                ui.image((texture.id(), size * scale));
            }

            ui.separator();
            // 予備方式は普段の導線から外して折りたたむ。
            // 既定はログイン不要モードで「部屋を作る」一択。
            egui::CollapsingHeader::new("予備の接続方法（通常は使わない）")
                .default_open(false)
                .show(ui, |ui| {
                    ui.small(
                        "通常は上の「部屋を作る」だけでOK（ログイン・メール・ポート開放すべて不要）。下は公開ブローカーが使えない時などの予備だよ。",
                    );
                    ui.small(
                        "LANで作る: 同じWi-Fi内の友達専用。このPCが受付サーバーになるので、家の外の友達は入れないよ。",
                    );
                    if ui
                        .add_enabled(
                            !self.joined && !self.connecting,
                            egui::Button::new("🏠 LANで作る（同じWi-Fi内専用）"),
                        )
                        .clicked()
                    {
                        if let Some(display_name) = self.validated_display_name() {
                            self.room_code = RoomCode::generate().as_str().to_string();
                            self.hosting = true;
                            self.mic_gate.close();
                            self.screen_gate.close();
                            self.connecting = true;
                            self.status = "LANで部屋を作っています…".into();
                            let _ = self.cmd_tx.send(UiCommand::CreateRoom {
                                room_code: self.room_code.clone(),
                                display_name,
                            });
                        } else {
                            ui.memory_mut(|m| {
                                m.request_focus(egui::Id::new("kotori-display-name"))
                            });
                        }
                    }
                    ui.small(
                        "Tailscale: 全員がログインして同じtailnetに入る場合だけ使える予備方式。友達がログインできないなら使わないでね。",
                    );
                    self.refresh_tailscale();
                    match self.tailscale_ip {
                        Some(ip) => {
                            ui.small(format!("✅ Tailscale接続済み（{ip}）"));
                        }
                        None => {
                            let install_label = if self.tailscale_installing {
                                "Tailscaleをインストール中…"
                            } else {
                                "Tailscaleをインストール（任意）"
                            };
                            if ui
                                .add_enabled(
                                    !self.tailscale_installing,
                                    egui::Button::new(install_label),
                                )
                                .clicked()
                            {
                                self.start_tailscale_install();
                            }
                        }
                    }
                    if let Some(status) = &self.tailscale_status {
                        ui.small(egui::RichText::new(status).color(NEST));
                    }
                });
            ui.separator();
            ui.label(&self.status);
                });
        });
        // イベントを拾うため定期的に再描画（軽く）。
        // 相手の画面を受信中だけ約60fps間隔にして、共有映像を滑らかに出す。
        let remote_frame_active = !self.remote_textures.is_empty()
            && self
                .last_remote_frame_at
                .map(|at| at.elapsed() < std::time::Duration::from_secs(2))
                .unwrap_or(false);
        ctx.request_repaint_after(repaint_delay(remote_frame_active));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// テスト用の一時フォントツリーを作る（相対パス一覧の空ファイル）。
    fn font_tree(name: &str, files: &[&str]) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "kotori-call-font-test-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for file in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"").unwrap();
        }
        if files.is_empty() {
            std::fs::create_dir_all(&root).unwrap();
        }
        root
    }

    #[test]
    fn picks_yu_gothic_first_when_present() {
        let root = font_tree(
            "yu",
            &[
                "YuGothM.ttc",
                "meiryo.ttc",
                "opentype/noto/NotoSansCJK-Regular.ttc",
            ],
        );
        let picked = find_font(std::slice::from_ref(&root), JAPANESE_FONT_FILES).unwrap();
        assert!(picked.ends_with("YuGothM.ttc"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn falls_back_to_meiryo_when_yu_gothic_missing() {
        let root = font_tree("meiryo", &["meiryo.ttc", "msgothic.ttc"]);
        let picked = find_font(std::slice::from_ref(&root), JAPANESE_FONT_FILES).unwrap();
        assert!(picked.ends_with("meiryo.ttc"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn finds_noto_cjk_in_linux_subdirectory() {
        // この環境の配置: /usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc
        let root = font_tree(
            "noto",
            &[
                "opentype/noto/NotoSansCJK-Regular.ttc",
                "truetype/ipafont/ipag.ttf",
            ],
        );
        let picked = find_font(std::slice::from_ref(&root), JAPANESE_FONT_FILES).unwrap();
        assert!(picked.ends_with("NotoSansCJK-Regular.ttc"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn finds_ipa_gothic_when_no_noto() {
        let root = font_tree("ipa", &["truetype/ipafont/ipag.ttf"]);
        let picked = find_font(std::slice::from_ref(&root), JAPANESE_FONT_FILES).unwrap();
        assert!(picked.ends_with("ipag.ttf"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_font_wins_over_linux_font_across_dirs() {
        let linux = font_tree("linux-first", &["opentype/noto/NotoSansCJK-Regular.ttc"]);
        let windows = font_tree("windows-second", &["YuGothR.ttc"]);
        let picked = find_font(&[linux.clone(), windows.clone()], JAPANESE_FONT_FILES).unwrap();
        assert!(picked.ends_with("YuGothR.ttc"));
        let _ = std::fs::remove_dir_all(&linux);
        let _ = std::fs::remove_dir_all(&windows);
    }

    #[test]
    fn returns_none_when_no_japanese_font() {
        let root = font_tree("empty", &[]);
        assert!(find_font(std::slice::from_ref(&root), JAPANESE_FONT_FILES).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn font_candidates_are_in_priority_order() {
        let root = font_tree(
            "order",
            &["msgothic.ttc", "meiryo.ttc", "YuGothR.ttc", "YuGothM.ttc"],
        );
        let candidates = find_font_candidates(std::slice::from_ref(&root), JAPANESE_FONT_FILES);
        let names: Vec<String> = candidates
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            ["YuGothM.ttc", "YuGothR.ttc", "meiryo.ttc", "msgothic.ttc"]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn load_first_font_skips_corrupt_and_missing_candidates() {
        let root = font_tree("corrupt", &["YuGothM.ttc", "meiryo.ttc"]);
        // 先頭候補は壊れている（フォントのマジックバイトでない）
        std::fs::write(root.join("YuGothM.ttc"), b"not a font").unwrap();
        let mut valid = b"ttcf".to_vec();
        valid.extend_from_slice(&[0u8; 64]);
        std::fs::write(root.join("meiryo.ttc"), &valid).unwrap();
        let candidates = vec![
            root.join("does-not-exist.ttc"),
            root.join("YuGothM.ttc"),
            root.join("meiryo.ttc"),
        ];
        assert_eq!(load_first_font(&candidates), Some(valid));
        // 全滅したら None（呼び側がUI警告を出す）
        assert_eq!(load_first_font(&candidates[..2]), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn is_font_bytes_accepts_known_magics_only() {
        assert!(is_font_bytes(b"ttcf...."));
        assert!(is_font_bytes(b"OTTO...."));
        assert!(is_font_bytes(b"true...."));
        assert!(is_font_bytes(&[0, 1, 0, 0, 9, 9]));
        assert!(!is_font_bytes(b""));
        assert!(!is_font_bytes(b"ttc"));
        assert!(!is_font_bytes(b"not a font"));
    }

    #[test]
    fn validate_display_name_trims_and_rejects_blank() {
        assert_eq!(validate_display_name(""), None);
        assert_eq!(validate_display_name("   "), None);
        assert_eq!(validate_display_name("　"), None);
        assert_eq!(validate_display_name(" あお "), Some("あお".to_string()));
    }

    #[test]
    fn keyframe_variant_profile_only_toggles_bitrate_by_one() {
        let base = ScreenShareProfile::HD_60;
        let variant = keyframe_variant_profile(base, true);
        // エンコーダ再生成の条件（プロファイル不一致）を満たしつつ、
        // fps・解像度は変えない
        assert_ne!(variant, base);
        assert_eq!(variant.max_bitrate_bps, base.max_bitrate_bps + 1);
        assert_eq!(variant.max_fps, base.max_fps);
        assert_eq!(variant.max_width, base.max_width);
        assert_eq!(keyframe_variant_profile(base, false), base);
    }

    /// Annex B に IDR（キーフレーム、NAL type 5）が含まれるか。
    fn has_idr(annexb: &[u8]) -> bool {
        let mut i = 0;
        while i + 3 < annexb.len() {
            if annexb[i..i + 3] == [0, 0, 1] {
                if annexb[i + 3] & 0x1f == 5 {
                    return true;
                }
                i += 3;
            } else {
                i += 1;
            }
        }
        false
    }

    fn solid_bgra(w: u32, h: u32, bgr: [u8; 3]) -> Vec<u8> {
        let mut frame = vec![0u8; (w * h * 4) as usize];
        for px in frame.chunks_exact_mut(4) {
            px.copy_from_slice(&[bgr[0], bgr[1], bgr[2], 255]);
        }
        frame
    }

    #[test]
    fn recreated_encoder_emits_keyframe_for_static_screen() {
        // 静止画面＋新規ピア対策の前提: エンコーダ再生成後の最初の
        // フレームは、同じ絵でもキーフレーム（IDR）になる。
        let profile = ScreenShareProfile::HD_30;
        let frame = solid_bgra(320, 240, [30, 120, 200]);
        let mut enc = kotori_client::media::H264Encoder::new(profile).unwrap();
        let first = enc.encode_bgra(&frame, 320, 240).unwrap();
        assert!(has_idr(&first), "初回はキーフレームのはず");
        // プロファイル変種で作り直すと静止画でも IDR が出る
        let mut enc2 =
            kotori_client::media::H264Encoder::new(keyframe_variant_profile(profile, true))
                .unwrap();
        let resent = enc2.encode_bgra(&frame, 320, 240).unwrap();
        assert!(!resent.is_empty());
        assert!(has_idr(&resent), "再生成後は静止画でもキーフレームのはず");
    }

    #[test]
    fn separate_decoders_do_not_cross_talk() {
        // 2人同時共有の前提: 送信者ごとにデコーダを分ければ、
        // 交互に届いても互いの映像（ここでは寸法）が混ざらない。
        let profile = ScreenShareProfile::HD_30;
        let mut enc_a = kotori_client::media::H264Encoder::new(profile).unwrap();
        let mut enc_b = kotori_client::media::H264Encoder::new(profile).unwrap();
        let mut dec_a = kotori_client::media::H264Decoder::new().unwrap();
        let mut dec_b = kotori_client::media::H264Decoder::new().unwrap();
        let frame_a = solid_bgra(320, 240, [200, 30, 30]);
        let frame_b = solid_bgra(160, 120, [30, 30, 200]);
        let mut dims_a = None;
        let mut dims_b = None;
        for _ in 0..5 {
            let a = enc_a.encode_bgra(&frame_a, 320, 240).unwrap();
            let b = enc_b.encode_bgra(&frame_b, 160, 120).unwrap();
            if let Some((w, h, _)) = dec_a.decode_rgba(&a) {
                dims_a = Some((w, h));
            }
            if let Some((w, h, _)) = dec_b.decode_rgba(&b) {
                dims_b = Some((w, h));
            }
        }
        assert_eq!(dims_a, Some((320, 240)));
        assert_eq!(dims_b, Some((160, 120)));
    }

    #[test]
    fn repaint_delay_is_fast_only_while_remote_video_arrives() {
        assert_eq!(repaint_delay(true), std::time::Duration::from_millis(16));
        assert_eq!(repaint_delay(false), std::time::Duration::from_millis(100));
    }

    #[test]
    fn mic_guidance_includes_reason_and_fix() {
        let text = mic_guidance("マイクが見つかりません");
        assert!(text.contains("マイクが見つかりません"));
        assert!(text.contains("プライバシーとセキュリティ"));
        assert!(text.contains("マイクへのアクセス"));
    }

    #[test]
    fn pcm_level_silence_and_loud() {
        assert_eq!(pcm_level(&[]), 0.0);
        assert_eq!(pcm_level(&[0; 960]), 0.0);
        assert!(pcm_level(&[16_000; 960]) > 0.5);
        assert!(pcm_level(&[i16::MAX; 960]) <= 1.0);
    }

    #[test]
    fn media_gate_drops_pre_join_and_stale_epoch() {
        let gate = MediaGate::new();
        // 未入室: どの世代も通さない
        assert!(!gate.accepts(gate.current_epoch()));
        // 接続中に録れた分（世代0）は、入室後に届いても捨てる
        let stale = gate.current_epoch();
        let epoch = gate.begin();
        assert!(!gate.accepts(epoch), "open前は通さない");
        gate.open();
        assert!(gate.accepts(epoch));
        assert!(!gate.accepts(stale), "入室前の音声は入室後に届かない");
        // 退出で閉じると転送途中（同じ世代）も通さない
        gate.close();
        assert!(!gate.accepts(epoch));
        // 再入室は新しい世代だけ通す
        let epoch2 = gate.begin();
        gate.open();
        assert!(gate.accepts(epoch2));
        assert!(!gate.accepts(epoch));
    }

    #[test]
    fn in_flight_limiter_caps_and_releases() {
        let limiter = InFlightLimiter::new(2);
        assert!(limiter.try_acquire());
        assert!(limiter.try_acquire());
        assert!(!limiter.try_acquire(), "上限を超えたら捨てる");
        limiter.release();
        assert!(limiter.try_acquire());
        limiter.release();
        limiter.release();
        limiter.release(); // 余分なreleaseでも壊れない
        assert!(limiter.try_acquire());
    }

    fn err_outcome(message: &str) -> JoinOutcome {
        JoinOutcome {
            result: Err(message.to_string()),
            invite: None,
            embedded: None,
        }
    }

    #[tokio::test]
    async fn join_manager_reaps_active_outcome() {
        let mut joins = JoinManager::new();
        assert!(joins.start_with(|| tokio::spawn(async { err_outcome("done") })));
        assert!(joins.is_connecting());
        // 接続中の二重開始は spawn 自体しない
        let spawned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let spawned_clone = spawned.clone();
        assert!(!joins.start_with(move || {
            spawned_clone.store(true, Ordering::SeqCst);
            tokio::spawn(async { err_outcome("dup") })
        }));
        assert!(!spawned.load(Ordering::SeqCst));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let (active, orphaned) = joins.reap_finished().await;
        assert!(orphaned.is_empty());
        match active {
            Some(Ok(outcome)) => assert_eq!(outcome.result.err().unwrap(), "done"),
            _ => panic!("active outcome が返るはず"),
        }
        assert!(!joins.has_pending());
    }

    #[tokio::test]
    async fn join_manager_cancel_keeps_task_as_orphan_until_done() {
        let mut joins = JoinManager::new();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        assert!(joins.start_with(|| {
            tokio::spawn(async move {
                // 入室処理が長引いている状態を再現する
                let _ = release_rx.await;
                err_outcome("joined-late")
            })
        }));
        // 接続中にキャンセル: 即座に接続中ではなくなる（再入室可能）
        assert!(joins.cancel_active());
        assert!(!joins.is_connecting());
        assert!(joins.has_pending(), "孤児は完了まで見届ける");
        // キャンセル後すぐ新しい入室を開始できる
        assert!(joins.start_with(|| tokio::spawn(async { err_outcome("second") })));
        // 先にキャンセルした入室が後から成功しても、孤児として回収され
        // 呼び側で即退出させられる（幽霊入室しない）
        let _ = release_tx.send(());
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let (active, orphaned) = joins.reap_finished().await;
        assert_eq!(orphaned.len(), 1);
        assert_eq!(orphaned[0].result.as_ref().err().unwrap(), "joined-late");
        match active {
            Some(Ok(outcome)) => assert_eq!(outcome.result.err().unwrap(), "second"),
            _ => panic!("active outcome が返るはず"),
        }
        assert!(!joins.has_pending());
    }

    #[tokio::test]
    async fn join_manager_cancel_without_active_is_noop() {
        let mut joins = JoinManager::new();
        assert!(!joins.cancel_active());
        let (active, orphaned) = joins.reap_finished().await;
        assert!(active.is_none());
        assert!(orphaned.is_empty());
    }
}
