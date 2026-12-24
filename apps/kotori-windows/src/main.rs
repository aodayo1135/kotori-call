//! Kotori Call Windows 11 クライアント。
//!
//! シグナリング接続・WebRTC 通話・画面共有（最大60fps）は
//! kotori-client が担当し、ここは UI とデバイス入出力だけを持つ。

#[allow(dead_code)] // audio feature 無効時は変換関数のみ（テスト対象）
mod audio;
mod screen;

use std::collections::BTreeMap;
use std::sync::mpsc::{channel, Receiver, Sender};

use eframe::egui;
use kotori_client::{CallConfig, CallEvent};
use kotori_core::{AdaptiveController, DeviceTier, ScreenShareProfile};
use kotori_protocol::{PeerInfo, RoomCode};

/// 内蔵シグナリングサーバーのポート（「部屋を作る」用）。
const HOST_PORT: u16 = 8080;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([560.0, 640.0])
            .with_title("Kotori Call"),
        ..Default::default()
    };
    eframe::run_native(
        "Kotori Call",
        options,
        Box::new(|_cc| Ok(Box::new(KotoriApp::default()))),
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
    RemoteVideo(u32, u32, Vec<u8>),
    Status(String),
    /// 友達に伝える接続先（ws://<このPCのIP>:8080/ws）。
    InviteUrl(String),
    Disconnected,
}

struct KotoriApp {
    server_url: String,
    room_code: String,
    display_name: String,
    joined: bool,
    /// 自分が部屋を作った（内蔵サーバーでホスト中）か。
    hosting: bool,
    invite_url: Option<String>,
    muted: bool,
    sharing: bool,
    fps_cap: u32,
    controller: AdaptiveController,
    status: String,
    peers: BTreeMap<String, PeerInfo>,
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
        let playback = audio::new_playback_buffer();
        spawn_call_thread(cmd_rx, event_tx, playback.clone());
        Self {
            server_url: "ws://localhost:8080/ws".into(),
            room_code: String::new(),
            display_name: String::new(),
            joined: false,
            hosting: false,
            invite_url: None,
            muted: false,
            sharing: false,
            fps_cap: 60,
            controller: AdaptiveController::new(DeviceTier::Modest),
            status: "未接続".into(),
            peers: BTreeMap::new(),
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

/// このPCのLAN内IPアドレス（友達に伝える接続先用）。
/// UDPソケットを外部宛てに connect するだけでパケットは送らず、
/// OSが選ぶ送信元アドレスを取り出す定番の方法。
fn lan_ip() -> Option<std::net::IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    socket.local_addr().ok().map(|addr| addr.ip())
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
                                        let _ = event_tx.send(UiEvent::Status(e));
                                        let _ = event_tx.send(UiEvent::Disconnected);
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
                                            let _ = event_tx.send(UiEvent::Status(format!(
                                                "内蔵サーバーを起動できませんでした: {e}"
                                            )));
                                            let _ = event_tx.send(UiEvent::Disconnected);
                                            continue;
                                        }
                                    }
                                }
                                if let Some(ip) = lan_ip() {
                                    let _ = event_tx.send(UiEvent::InviteUrl(format!(
                                        "ws://{ip}:{HOST_PORT}/ws"
                                    )));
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
                                        let _ = event_tx.send(UiEvent::Status(e));
                                        let _ = event_tx.send(UiEvent::Disconnected);
                                    }
                                }
                            }
                            Some(UiCommand::Leave) => {
                                if let Some(h) = handle.take() { h.leave(); }
                                let _ = event_tx.send(UiEvent::Disconnected);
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
                                let _ = event_tx.send(UiEvent::Disconnected);
                            }
                            Some(CallEvent::Joined { .. }) => {}
                            None => { handle = None; }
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
                    self.peers = peers.into_iter().map(|p| (p.peer_id.clone(), p)).collect();
                    self.status = format!("部屋 {} に入室しました", self.room_code);
                    self.start_audio();
                }
                UiEvent::PeerJoined(peer) => {
                    self.status = format!("{} が入室しました", peer.display_name);
                    self.peers.insert(peer.peer_id.clone(), peer);
                }
                UiEvent::PeerLeft(id) => {
                    if let Some(peer) = self.peers.remove(&id) {
                        self.status = format!("{} が退出しました", peer.display_name);
                    }
                }
                UiEvent::PeerState(peer) => {
                    self.peers.insert(peer.peer_id.clone(), peer);
                }
                UiEvent::RemoteVideo(w, h, rgba) => {
                    self.remote_frame = Some((w, h, rgba));
                }
                UiEvent::Status(s) => self.status = s,
                UiEvent::InviteUrl(url) => self.invite_url = Some(url),
                UiEvent::Disconnected => {
                    self.joined = false;
                    self.hosting = false;
                    self.invite_url = None;
                    self.sharing = false;
                    self.screen_capture = None;
                    self.peers.clear();
                    self.status = "切断しました".into();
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

    fn start_audio(&mut self) {
        #[cfg(feature = "audio")]
        {
            if self.audio_io.is_some() {
                return;
            }
            let (tx, rx) = channel::<Vec<i16>>();
            let cmd_tx = self.cmd_tx.clone();
            std::thread::spawn(move || {
                while let Ok(pcm) = rx.recv() {
                    if cmd_tx.send(UiCommand::AudioPcm(pcm)).is_err() {
                        break;
                    }
                }
            });
            match audio::start(tx, self.playback.clone()) {
                Ok(io) => self.audio_io = Some(io),
                Err(e) => self.status = e,
            }
        }
    }

    fn toggle_sharing(&mut self) {
        self.sharing = !self.sharing;
        let profile = self.controller.profile();
        let _ = self
            .cmd_tx
            .send(UiCommand::SetSharing(self.sharing, profile));
        if self.sharing {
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
                Ok(capture) => self.screen_capture = Some(capture),
                Err(e) => {
                    self.status = e;
                    self.sharing = false;
                    let _ = self.cmd_tx.send(UiCommand::SetSharing(false, profile));
                }
            }
        } else {
            self.screen_capture = None;
        }
    }
}

impl eframe::App for KotoriApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_events(ctx);
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Kotori Call");
            ui.label("友達と軽く話すための、小さな通話アプリ");
            ui.separator();

            ui.label("シグナリングサーバー");
            ui.text_edit_singleline(&mut self.server_url);
            ui.label("ルームコード（友達と共有）");
            ui.text_edit_singleline(&mut self.room_code);
            ui.label("表示名");
            ui.text_edit_singleline(&mut self.display_name);

            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !self.joined,
                        egui::Button::new(egui::RichText::new("🐦 部屋を作る").size(18.0)),
                    )
                    .clicked()
                {
                    // コードを自動生成して、内蔵サーバーでそのまま入室する
                    self.room_code = RoomCode::generate().as_str().to_string();
                    self.hosting = true;
                    self.status = "部屋を作っています…".into();
                    let _ = self.cmd_tx.send(UiCommand::CreateRoom {
                        room_code: self.room_code.clone(),
                        display_name: self.display_name.clone(),
                    });
                }
                if ui
                    .add_enabled(!self.joined, egui::Button::new("部屋に入る"))
                    .clicked()
                {
                    self.status = "接続中…".into();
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
                    ui.label(egui::RichText::new(&self.room_code).size(32.0).strong());
                    if ui.button("コードをコピー").clicked() {
                        ctx.copy_text(self.room_code.clone());
                        self.status = "ルームコードをコピーしました".into();
                    }
                });
                if self.hosting {
                    if let Some(url) = &self.invite_url {
                        ui.label(format!("友達の接続先サーバー: {url}"));
                        if ui.button("招待文をコピー").clicked() {
                            ctx.copy_text(format!(
                                "Kotori Callで話そう🐦 サーバー: {url} ルームコード: {}",
                                self.room_code
                            ));
                            self.status = "招待文をコピーしました".into();
                        }
                    }
                    ui.small(
                        "同じWi-Fi/LAN内の友達は上の接続先でそのまま入れます。                         インターネット越しの友達には、ルーターのポート開放（8080）と                         Windowsファイアウォールの許可が必要です。                         NATによっては音声がつながらない場合もあります（TURN未対応）。",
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
                ui.label("画面共有の上限:");
                if ui.selectable_label(self.fps_cap == 30, "30fps").clicked() {
                    self.fps_cap = 30;
                    self.controller.set_user_fps_cap(30);
                    if let Some(capture) = &self.screen_capture {
                        capture.set_fps(30);
                    }
                    if self.sharing {
                        let _ = self
                            .cmd_tx
                            .send(UiCommand::SetSharing(true, self.controller.profile()));
                    }
                }
                if ui.selectable_label(self.fps_cap == 60, "60fps").clicked() {
                    self.fps_cap = 60;
                    self.controller.set_user_fps_cap(60);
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
            if self.peers.is_empty() {
                ui.small("（まだ誰もいません）");
            }
            for peer in self.peers.values() {
                let mut label = peer.display_name.clone();
                if peer.muted {
                    label.push_str(" 🔇");
                }
                if peer.sharing {
                    label.push_str(" 🖥 画面共有中");
                }
                ui.label(label);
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
            ui.label(&self.status);
        });
        // イベントを拾うため定期的に再描画（軽く）
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }
}
