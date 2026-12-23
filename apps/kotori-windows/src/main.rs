//! Kotori Call Windows 11 クライアント（UIシェル）。
//!
//! 現状: 部屋コード入力・ミュート・画面共有トグル・fps上限選択のUIと、
//! feature 有効時のマイク/画面キャプチャ境界まで。
//! TODO(未実装): シグナリング接続と WebRTC メディア転送。
//! そのため、この画面だけではまだ通話・画面共有はできない（README参照）。

#[cfg(feature = "audio")]
#[allow(dead_code)] // TODO: UI/WebRTC接続時に使用する境界コード
mod audio;
#[cfg(feature = "screen")]
#[allow(dead_code)] // TODO: UI/WebRTC接続時に使用する境界コード
mod screen;

use eframe::egui;
use kotori_core::{AdaptiveController, DeviceTier};

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([420.0, 560.0])
            .with_title("Kotori Call"),
        ..Default::default()
    };
    eframe::run_native(
        "Kotori Call",
        options,
        Box::new(|_cc| Ok(Box::new(KotoriApp::default()))),
    )
}

struct KotoriApp {
    server_url: String,
    room_code: String,
    display_name: String,
    joined: bool,
    muted: bool,
    sharing: bool,
    /// 30 または 60。60が絶対上限（60fpsしか出ないPCでも無理をしない）。
    fps_cap: u32,
    controller: AdaptiveController,
    status: String,
}

impl Default for KotoriApp {
    fn default() -> Self {
        Self {
            server_url: "ws://localhost:8080/ws".into(),
            room_code: String::new(),
            display_name: String::new(),
            joined: false,
            muted: false,
            sharing: false,
            fps_cap: 60,
            controller: AdaptiveController::new(DeviceTier::Modest),
            status: "未接続".into(),
        }
    }
}

impl eframe::App for KotoriApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 描画自体も軽く保つ: 変化がないときは再描画を急がない。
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
                    .add_enabled(!self.joined, egui::Button::new("部屋に入る"))
                    .clicked()
                {
                    match kotori_protocol::RoomCode::parse(&self.room_code) {
                        Ok(code) => {
                            // TODO: ここで WebSocket 接続 + Join 送信を行う。
                            self.room_code = code.to_string();
                            self.joined = true;
                            self.status =
                                format!("部屋 {} に入室（UIのみ・通話は未実装）", self.room_code);
                        }
                        Err(e) => self.status = e.to_string(),
                    }
                }
                if ui
                    .add_enabled(self.joined, egui::Button::new("退出"))
                    .clicked()
                {
                    self.joined = false;
                    self.sharing = false;
                    self.status = "退出しました".into();
                }
            });

            ui.separator();
            ui.horizontal(|ui| {
                let mute_label = if self.muted {
                    "ミュート解除"
                } else {
                    "ミュート"
                };
                if ui.button(mute_label).clicked() {
                    self.muted = !self.muted;
                }
                let share_label = if self.sharing {
                    "画面共有を止める"
                } else {
                    "画面を共有"
                };
                if ui.button(share_label).clicked() {
                    self.sharing = !self.sharing;
                }
            });

            ui.horizontal(|ui| {
                ui.label("画面共有の上限:");
                if ui.selectable_label(self.fps_cap == 30, "30fps").clicked() {
                    self.fps_cap = 30;
                    self.controller.set_user_fps_cap(30);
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
            ui.label(&self.status);
            ui.small("※ 現在はUIの土台です。音声・画面の転送は今後の実装です。");
        });
    }
}
