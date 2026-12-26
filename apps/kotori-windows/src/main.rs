//! Kotori Call Windows 11 クライアント。
//!
//! シグナリング接続・WebRTC 通話・画面共有（最大60fps）は
//! kotori-client が担当し、ここは UI とデバイス入出力だけを持つ。

#[allow(dead_code)] // audio feature 無効時は変換関数のみ（テスト対象）
mod audio;
mod screen;

use std::collections::{BTreeMap, HashSet};
use std::sync::mpsc::{channel, Receiver, Sender};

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

// Kotori 本体（軽くて、静かな、みんなの巣）に寄せた配色:
// 温かい生成り色の背景、墨色の文字、葉っぱの緑のアクセント、巣の茶色。
const BG: egui::Color32 = egui::Color32::from_rgb(250, 246, 238);
const CARD: egui::Color32 = egui::Color32::from_rgb(255, 253, 248);
const INK: egui::Color32 = egui::Color32::from_rgb(46, 42, 38);
const MUTED: egui::Color32 = egui::Color32::from_rgb(122, 114, 104);
const LEAF: egui::Color32 = egui::Color32::from_rgb(95, 122, 94);
const NEST: egui::Color32 = egui::Color32::from_rgb(166, 124, 82);

/// 日本語フォント候補（優先順）。Windows 11 標準の游ゴシック→メイリオ→
/// MS ゴシック。exeにフォントを同梱せず、OSのフォントを起動時に読むので
/// exeサイズは増えない（軽さ維持）。
const JAPANESE_FONT_FILES: &[&str] = &[
    "YuGothM.ttc",  // 游ゴシック Medium（Windows 10/11 標準）
    "YuGothR.ttc",  // 游ゴシック Regular
    "meiryo.ttc",   // メイリオ
    "msgothic.ttc", // MS ゴシック
    "BIZ-UDGothicR.ttc",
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
    // 開発用フォールバック（Linux/macOSで起動した場合）
    dirs.push(std::path::PathBuf::from("/usr/share/fonts"));
    dirs.push(std::path::PathBuf::from("/System/Library/Fonts"));
    dirs
}

/// 候補ファイル名のうち最初に存在するものを返す。
fn first_existing_font(
    dirs: &[std::path::PathBuf],
    file_names: &[&str],
    exists: impl Fn(&std::path::Path) -> bool,
) -> Option<std::path::PathBuf> {
    file_names.iter().find_map(|name| {
        dirs.iter()
            .map(|dir| dir.join(name))
            .find(|path| exists(path))
    })
}

/// OSの日本語フォントを egui に登録する。egui既定フォントには日本語グリフが
/// 無く、そのままだと全部□（豆腐）になるため必須。
/// 見つからなければ既定のまま（起動は止めない）。
fn install_japanese_fonts(ctx: &egui::Context) {
    let dirs = font_dirs();
    let mut fonts = egui::FontDefinitions::default();
    let mut loaded = false;
    if let Some(path) = first_existing_font(&dirs, JAPANESE_FONT_FILES, |p| p.is_file()) {
        if let Ok(bytes) = std::fs::read(&path) {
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
    }
    if let Some(path) = first_existing_font(&dirs, EMOJI_FONT_FILES, |p| p.is_file()) {
        if let Ok(bytes) = std::fs::read(&path) {
            fonts
                .font_data
                .insert("kotori-emoji".to_owned(), egui::FontData::from_owned(bytes));
            for family in fonts.families.values_mut() {
                family.push("kotori-emoji".to_owned());
            }
            loaded = true;
        }
    }
    if loaded {
        ctx.set_fonts(fonts);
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
            install_japanese_fonts(&cc.egui_ctx);
            apply_kotori_theme(&cc.egui_ctx);
            Ok(Box::new(KotoriApp::default()))
        }),
    )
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
    Leave,
    SetMuted(bool),
    SetSharing(bool, ScreenShareProfile),
    AudioPcm(Vec<i16>),
    ScreenBgra(Vec<u8>, u32, u32),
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
    RemoteVideo(u32, u32, Vec<u8>),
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
    #[allow(dead_code)] // audio feature 有効時に使う
    playback: audio::PlaybackBuffer,
    #[cfg(feature = "audio")]
    audio_io: Option<audio::AudioIo>,
    screen_capture: Option<screen::ScreenCapture>,
    remote_texture: Option<egui::TextureHandle>,
    remote_frame: Option<(u32, u32, Vec<u8>)>,
}

impl Default for KotoriApp {
    fn default() -> Self {
        let (cmd_tx, cmd_rx) = channel::<UiCommand>();
        let (event_tx, event_rx) = channel::<UiEvent>();
        let (tailscale_install_tx, tailscale_install_rx) = channel::<String>();
        let playback = audio::new_playback_buffer();
        spawn_call_thread(cmd_rx, event_tx, playback.clone());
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
            playback,
            #[cfg(feature = "audio")]
            audio_io: None,
            screen_capture: None,
            remote_texture: None,
            remote_frame: None,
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

/// PCMの音量レベル 0.0〜1.0（メーター表示用）。
#[cfg_attr(not(feature = "audio"), allow(dead_code))]
fn pcm_level(pcm: &[i16]) -> f32 {
    if pcm.is_empty() {
        return 0.0;
    }
    let rms = (pcm.iter().map(|s| (*s as f64).powi(2)).sum::<f64>() / pcm.len() as f64).sqrt();
    ((rms / i16::MAX as f64) * 4.0).clamp(0.0, 1.0) as f32
}

/// 通話スレッド: tokio ランタイムで kotori-client を回す。
fn spawn_call_thread(
    cmd_rx: Receiver<UiCommand>,
    event_tx: Sender<UiEvent>,
    #[allow(dead_code)] // audio feature 有効時に使う
    playback: audio::PlaybackBuffer,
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
            let mut decoder = kotori_client::media::H264Decoder::new().ok();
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
                                match kotori_client::join_room(
                                    &server_url, &room_code, &display_name, CallConfig::default(),
                                ).await {
                                    Ok(h) => {
                                        let _ = event_tx.send(UiEvent::Joined(h.peers.clone()));
                                        handle = Some(h);
                                    }
                                    Err(e) => {
                                        let _ = event_tx.send(UiEvent::Disconnected(Some(e)));
                                    }
                                }
                            }
                            Some(UiCommand::CreateRoom { room_code, display_name }) => {
                                if embedded_server.is_none() {
                                    match kotori_signaling::start_embedded(HOST_PORT).await {
                                        Ok(task) => embedded_server = Some(task),
                                        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                                            // 既に起動済み（前回の自分など）。そのまま再利用する
                                        }
                                        Err(e) => {
                                            let _ = event_tx.send(UiEvent::Disconnected(Some(
                                                format!(
                                                    "内蔵サーバーを起動できませんでした: {e}"
                                                ),
                                            )));
                                            continue;
                                        }
                                    }
                                }
                                if let Some((ip, kind)) = invite_ip() {
                                    let _ = event_tx.send(UiEvent::InviteUrl(
                                        format!("ws://{ip}:{HOST_PORT}/ws"),
                                        kind,
                                    ));
                                }
                                let server_url = format!("ws://127.0.0.1:{HOST_PORT}/ws");
                                match kotori_client::join_room(
                                    &server_url, &room_code, &display_name, CallConfig::default(),
                                ).await {
                                    Ok(h) => {
                                        let _ = event_tx.send(UiEvent::Joined(h.peers.clone()));
                                        handle = Some(h);
                                    }
                                    Err(e) => {
                                        let _ = event_tx.send(UiEvent::Disconnected(Some(e)));
                                    }
                                }
                            }
                            Some(UiCommand::Leave) => {
                                if let Some(h) = handle.take() { h.leave(); }
                                let _ = event_tx.send(UiEvent::Disconnected(None));
                            }
                            Some(UiCommand::SetMuted(m)) => {
                                if let Some(h) = &handle { h.set_muted(m); }
                            }
                            Some(UiCommand::SetSharing(s, profile)) => {
                                if let Some(h) = &handle { h.set_sharing(s, profile); }
                            }
                            Some(UiCommand::AudioPcm(pcm)) => {
                                if let Some(h) = &handle { h.send_audio_pcm(pcm); }
                            }
                            Some(UiCommand::ScreenBgra(data, w, h)) => {
                                if let Some(handle) = &handle {
                                    handle.send_screen_bgra(data, w, h);
                                }
                            }
                            None => break,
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
                            Some(CallEvent::RemoteVideo { annexb, .. }) => {
                                if let Some(dec) = decoder.as_mut() {
                                    if let Some((w, h, rgba)) = dec.decode_rgba(&annexb) {
                                        let _ = event_tx.send(UiEvent::RemoteVideo(w, h, rgba));
                                    }
                                }
                            }
                            Some(CallEvent::PeerConnected(_)) => {
                                let _ = event_tx.send(UiEvent::Status("通話接続できました".into()));
                            }
                            Some(CallEvent::Error(e)) => {
                                let _ = event_tx.send(UiEvent::Status(e));
                            }
                            Some(CallEvent::Disconnected) => {
                                handle = None;
                                let _ = event_tx.send(UiEvent::Disconnected(None));
                            }
                            Some(CallEvent::Joined { peers, .. }) => {
                                // 自動再接続で再入室したとき参加者一覧を更新する
                                let _ = event_tx.send(UiEvent::Joined(peers));
                            }
                            None => {
                                // イベントが尽きたら UI を入室中のまま固まらせない
                                if handle.take().is_some() {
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
                    // マイク開始より先に送って順序を保証する。
                    if self.muted {
                        let _ = self.cmd_tx.send(UiCommand::SetMuted(true));
                    }
                    self.self_speaking = false;
                    self.speaking_peers.clear();
                    self.peers = peers.into_iter().map(|p| (p.peer_id.clone(), p)).collect();
                    self.status = format!("部屋 {} に入室しました", self.room_code);
                    self.start_audio();
                }
                UiEvent::PeerJoined(peer) => {
                    self.status = format!("{} が入室しました", peer.display_name);
                    self.peers.insert(peer.peer_id.clone(), peer);
                }
                UiEvent::PeerLeft(id) => {
                    self.speaking_peers.remove(&id);
                    if let Some(peer) = self.peers.remove(&id) {
                        self.status = format!("{} が退出しました", peer.display_name);
                    }
                }
                UiEvent::PeerState(peer) => {
                    if peer.muted {
                        self.speaking_peers.remove(&peer.peer_id);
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
                UiEvent::RemoteVideo(w, h, rgba) => {
                    self.remote_frame = Some((w, h, rgba));
                }
                UiEvent::Status(s) => self.status = s,
                UiEvent::InviteUrl(url, kind) => {
                    self.invite_url = Some(url);
                    self.invite_kind = Some(kind);
                }
                UiEvent::Disconnected(reason) => {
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
                    self.remote_frame = None;
                    self.remote_texture = None;
                    self.status = reason.unwrap_or_else(|| "切断しました".into());
                }
            }
            ctx.request_repaint();
        }
        if let Some((w, h, rgba)) = self.remote_frame.take() {
            let image = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
            match &mut self.remote_texture {
                Some(texture) => texture.set(image, egui::TextureOptions::LINEAR),
                None => {
                    self.remote_texture = Some(ctx.load_texture(
                        "remote-screen",
                        image,
                        egui::TextureOptions::LINEAR,
                    ));
                }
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
            let (tx, rx) = channel::<Vec<i16>>();
            let (level_tx, level_rx) = channel::<f32>();
            self.mic_level_rx = Some(level_rx);
            let cmd_tx = self.cmd_tx.clone();
            std::thread::spawn(move || {
                while let Ok(pcm) = rx.recv() {
                    // 入室前でもメーターが動くようローカルで音量を測る。
                    // 音声自体は入室中だけ相手へ送られる（未入室時は破棄）。
                    let _ = level_tx.send(pcm_level(&pcm));
                    if cmd_tx.send(UiCommand::AudioPcm(pcm)).is_err() {
                        break;
                    }
                }
            });
            match audio::start(tx, self.playback.clone()) {
                Ok(io) => {
                    if let Some(error) = &io.input_error {
                        self.mic_ok = false;
                        self.mic_status = Some(mic_guidance(error));
                    } else {
                        self.mic_ok = true;
                        self.mic_status = Some(format!(
                            "🎙 マイクOK（{}）。話すと下のメーターが動くよ",
                            io.input_name.as_deref().unwrap_or("マイク")
                        ));
                    }
                    if let Some(error) = &io.output_error {
                        let note = format!("⚠ スピーカーが使えません: {error}");
                        self.mic_status = Some(match self.mic_status.take() {
                            Some(prev) => format!("{prev}\n{note}"),
                            None => note,
                        });
                    }
                    self.audio_io = Some(io);
                }
                Err(e) => {
                    self.mic_ok = false;
                    self.mic_status = Some(mic_guidance(&e));
                }
            }
        }
        #[cfg(not(feature = "audio"))]
        {
            self.mic_ok = false;
            self.mic_status = Some("⚠ このビルドはマイク機能なしです（audio feature 無効）".into());
        }
    }

    /// マイクを閉じて開き直す（権限を直した後の再確認用）。
    fn recheck_mic(&mut self) {
        #[cfg(feature = "audio")]
        {
            self.audio_io = None;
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
            let _ = self.cmd_tx.send(UiCommand::SetSharing(true, profile));
        }
    }

    fn toggle_sharing(&mut self) {
        let profile = self.controller.profile();
        if self.sharing {
            self.sharing = false;
            self.screen_capture = None;
            self.share_started_at = None;
            let _ = self.cmd_tx.send(UiCommand::SetSharing(false, profile));
            self.status = "画面共有を止めました".into();
            return;
        }
        // 先に実際にキャプチャを開始し、成功してから「共有中」にする。
        // 失敗したら理由を表示し、共有中表示にはしない。
        let (tx, rx) = channel::<(Vec<u8>, u32, u32)>();
        let cmd_tx = self.cmd_tx.clone();
        std::thread::spawn(move || {
            while let Ok((data, w, h)) = rx.recv() {
                if cmd_tx.send(UiCommand::ScreenBgra(data, w, h)).is_err() {
                    break;
                }
            }
        });
        match screen::start(tx, profile.max_fps) {
            Ok(capture) => {
                self.screen_capture = Some(capture);
                self.sharing = true;
                self.share_started_at = Some(std::time::Instant::now());
                let _ = self.cmd_tx.send(UiCommand::SetSharing(true, profile));
                self.status = "画面共有を開始しました".into();
            }
            Err(e) => {
                self.sharing = false;
                self.screen_capture = None;
                self.status = format!(
                    "⚠ 画面共有を開始できませんでした: {e}（他のアプリが画面を使っていないか確認してね）"
                );
            }
        }
    }
}

impl eframe::App for KotoriApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_events(ctx);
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
            ui.heading(egui::RichText::new("🐦 Kotori Call").color(LEAF));
            ui.label(
                egui::RichText::new("軽くて、静かな、みんなの巣。Kotoriの通話用だよ")
                    .color(MUTED),
            );
            ui.label(
                egui::RichText::new("ここは、あなたの巣。友達と軽く話そう")
                    .color(NEST)
                    .small(),
            );
            ui.separator();

            ui.label("招待文を貼る（サーバーとコードを自動で入れる）");
            ui.horizontal(|ui| {
                ui.text_edit_singleline(&mut self.invite_paste);
                if ui.button("招待を読み取る").clicked() {
                    match Invite::parse(&self.invite_paste) {
                        Some(invite) => {
                            self.server_url = invite.server_url;
                            self.room_code = invite.room_code.as_str().to_string();
                            self.invite_paste.clear();
                            self.status = "招待を読み取りました。「部屋に入る」を押してね".into();
                        }
                        None => {
                            self.status = "招待文からサーバーとコードを読み取れませんでした".into();
                        }
                    }
                }
            });
            ui.label("シグナリングサーバー");
            ui.text_edit_singleline(&mut self.server_url);
            ui.label("ルームコード（友達と共有）");
            ui.text_edit_singleline(&mut self.room_code);
            ui.label("表示名");
            ui.text_edit_singleline(&mut self.display_name);

            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !self.joined && !self.connecting,
                        egui::Button::new(egui::RichText::new("🐦 部屋を作る").size(18.0)),
                    )
                    .clicked()
                {
                    // ログイン不要モード: 秘密コードを生成し公開ブローカー経由で入室。
                    // 友達は招待文を貼るだけ（アカウントもポート開放も不要）。
                    self.room_code = RoomCode::generate_secret().as_str().to_string();
                    self.server_url = PUBLIC_SIGNALING_URL.into();
                    self.hosting = true;
                    self.invite_url = Some(PUBLIC_SIGNALING_URL.into());
                    self.invite_kind = Some(InviteKind::Public);
                    self.connecting = true;
                    self.status = "ログイン不要モードで部屋を作っています…".into();
                    let _ = self.cmd_tx.send(UiCommand::Join {
                        server_url: self.server_url.clone(),
                        room_code: self.room_code.clone(),
                        display_name: self.display_name.clone(),
                    });
                }
                if ui
                    .add_enabled(
                        !self.joined && !self.connecting,
                        egui::Button::new("部屋に入る"),
                    )
                    .clicked()
                {
                    self.status = "接続中…".into();
                    self.connecting = true;
                    let _ = self.cmd_tx.send(UiCommand::Join {
                        server_url: self.server_url.clone(),
                        room_code: self.room_code.clone(),
                        display_name: self.display_name.clone(),
                    });
                }
                if ui
                    .add_enabled(self.joined, egui::Button::new("退出"))
                    .clicked()
                {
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
                                "友達は招待文を貼って「部屋に入る」だけ。ログインもポート開放も不要です。接続情報だけ公開ブローカーを経由し、音声・画面は直接届きます。招待文は友達以外に渡さないでね。回線（NAT）によっては音声がつながらない場合もあります（TURN未対応）。",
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
                        "初回はWindowsファイアウォールでこのアプリの許可が必要です。NATによっては音声がつながらない場合もあります（TURN未対応）。",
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

            if let Some(texture) = &self.remote_texture {
                ui.separator();
                ui.label("相手の画面");
                let size = texture.size_vec2();
                let max_w = ui.available_width();
                let scale = (max_w / size.x).min(1.0);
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
                        self.room_code = RoomCode::generate().as_str().to_string();
                        self.hosting = true;
                        self.connecting = true;
                        self.status = "LANで部屋を作っています…".into();
                        let _ = self.cmd_tx.send(UiCommand::CreateRoom {
                            room_code: self.room_code.clone(),
                            display_name: self.display_name.clone(),
                        });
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
        // イベントを拾うため定期的に再描画（軽く）
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }
}

#[cfg(test)]
mod font_tests {
    use super::*;

    #[test]
    fn picks_yu_gothic_first_when_present() {
        let dirs = vec![std::path::PathBuf::from(r"C:\Windows\Fonts")];
        let picked = first_existing_font(&dirs, JAPANESE_FONT_FILES, |_| true).unwrap();
        assert!(picked.ends_with("YuGothM.ttc"));
    }

    #[test]
    fn falls_back_to_meiryo_when_yu_gothic_missing() {
        let dirs = vec![std::path::PathBuf::from(r"C:\Windows\Fonts")];
        let picked = first_existing_font(&dirs, JAPANESE_FONT_FILES, |p| {
            p.ends_with("meiryo.ttc") || p.ends_with("msgothic.ttc")
        })
        .unwrap();
        assert!(picked.ends_with("meiryo.ttc"));
    }

    #[test]
    fn returns_none_when_no_japanese_font() {
        let dirs = vec![std::path::PathBuf::from(r"C:\Windows\Fonts")];
        assert!(first_existing_font(&dirs, JAPANESE_FONT_FILES, |_| false).is_none());
    }

    #[test]
    fn searches_all_dirs_in_order() {
        let dirs = vec![
            std::path::PathBuf::from(r"D:\Fonts"),
            std::path::PathBuf::from(r"C:\Windows\Fonts"),
        ];
        let picked = first_existing_font(&dirs, JAPANESE_FONT_FILES, |p| {
            p.to_string_lossy().contains("Windows") && p.ends_with("YuGothM.ttc")
        })
        .unwrap();
        assert!(picked.to_string_lossy().contains("Windows"));
        assert!(picked.ends_with("YuGothM.ttc"));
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
}
