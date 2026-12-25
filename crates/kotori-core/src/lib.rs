//! Kotori Call のプラットフォーム共通コア。
//!
//! ここには OS 依存コードを置かない:
//! - 画面共有の適応プロファイル（最大60fps、弱い端末では30fps/720pへ落とす）
//! - 音声・画面キャプチャ・WebRTC セッションの trait（境界）定義
//!
//! 実際のマイク/スピーカー/画面取得は各プラットフォーム側が実装し、
//! WebRTC のメディア転送は kotori-client クレートが担当する。

use serde::{Deserialize, Serialize};

pub mod session;

/// Tailscale のアドレス範囲（100.64.0.0/10）かどうか。
/// この範囲のIPが付いていれば Tailscale 経由で友達とつながれる目印になる。
pub fn is_tailscale_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (64..=127).contains(&o[1])
}

/// 招待文に載せる接続先の種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InviteKind {
    /// ログイン不要モード（公開ブローカー経由、ポート開放もログインも不要）
    Public,
    /// Tailscale経由（ポート開放不要、インターネット越しOK）
    Tailscale,
    /// 同じWi-Fi/LAN内向け
    Lan,
}

/// 候補IPの中から招待用に一番よいものを選ぶ。
/// Tailscale（100.64.0.0/10）を最優先し、無ければプライベートLAN IPを選ぶ。
pub fn pick_invite_ipv4(
    candidates: impl IntoIterator<Item = std::net::Ipv4Addr>,
) -> Option<(std::net::Ipv4Addr, InviteKind)> {
    let mut lan = None;
    for ip in candidates {
        if ip.is_loopback() || ip.is_unspecified() || ip.is_link_local() {
            continue;
        }
        if is_tailscale_ipv4(ip) {
            return Some((ip, InviteKind::Tailscale));
        }
        if lan.is_none() && ip.is_private() {
            lan = Some(ip);
        }
    }
    lan.map(|ip| (ip, InviteKind::Lan))
}

/// 画面共有の絶対上限。60fpsしか出ないPCでも無理をしないための上限でもある。
pub const MAX_SCREEN_FPS: u32 = 60;
/// 音声は Opus 48kHz モノラル想定。会話用途なら 32kbps で十分軽い。
pub const OPUS_SAMPLE_RATE_HZ: u32 = 48_000;
pub const OPUS_BITRATE_BPS: u32 = 32_000;
/// 1フレーム 20ms（Opus の標準的なフレーム長）。
pub const OPUS_FRAME_MS: u32 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenShareProfile {
    pub max_width: u32,
    pub max_height: u32,
    /// 必ず [`MAX_SCREEN_FPS`] 以下。
    pub max_fps: u32,
    pub max_bitrate_bps: u32,
}

impl ScreenShareProfile {
    /// フルHD・60fps。余裕のあるPC向けの上限プロファイル。
    pub const FULL_HD_60: Self = Self {
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
        max_bitrate_bps: 4_000_000,
    };
    /// 720p・60fps。60fpsしか出ないPCや MediaPad M5 での標準。
    pub const HD_60: Self = Self {
        max_width: 1280,
        max_height: 720,
        max_fps: 60,
        max_bitrate_bps: 2_500_000,
    };
    /// 720p・30fps。回線やCPUが苦しいときの落とし先。
    pub const HD_30: Self = Self {
        max_width: 1280,
        max_height: 720,
        max_fps: 30,
        max_bitrate_bps: 1_200_000,
    };
    /// 540p・15fps。最低限「何が映っているか分かる」プロファイル。
    pub const LOW_15: Self = Self {
        max_width: 960,
        max_height: 540,
        max_fps: 15,
        max_bitrate_bps: 600_000,
    };

    /// 段階を1つ落とす。最下段ではそのまま。
    pub fn downgrade(self) -> Self {
        match self {
            Self::FULL_HD_60 => Self::HD_60,
            Self::HD_60 => Self::HD_30,
            Self::HD_30 => Self::LOW_15,
            other => other,
        }
    }

    /// 段階を1つ上げる。最上段ではそのまま。
    pub fn upgrade(self) -> Self {
        match self {
            Self::LOW_15 => Self::HD_30,
            Self::HD_30 => Self::HD_60,
            Self::HD_60 => Self::FULL_HD_60,
            other => other,
        }
    }
}

/// 端末の余裕度。起動時の簡易判定やユーザー設定で決める。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceTier {
    /// 余裕のあるPC。
    Strong,
    /// 60fpsしか出ないPC、MediaPad M5 (Kirin 960) など。
    Modest,
    /// かなり弱い端末・回線。
    Weak,
}

impl DeviceTier {
    pub fn initial_profile(self) -> ScreenShareProfile {
        match self {
            Self::Strong => ScreenShareProfile::FULL_HD_60,
            Self::Modest => ScreenShareProfile::HD_60,
            Self::Weak => ScreenShareProfile::HD_30,
        }
    }
}

/// PCMの音量から「話しているか」を判定する軽量な発話検出器。
///
/// 開始しきい値より継続しきい値を低くし、静かになってから少し保持することで、
/// 語尾や短い無音で表示がちらつかないようにする。エコーキャンセルや
/// ノイズ抑制ではなく、参加者表示のための目印に使う。
#[derive(Debug, Clone)]
pub struct SpeakingDetector {
    speaking: bool,
    quiet_frames: u32,
}

impl Default for SpeakingDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl SpeakingDetector {
    const START_RMS: f32 = 650.0;
    const CONTINUE_RMS: f32 = 350.0;
    /// 20msフレームなら約240ms。短い間合いで表示を消さないための保持。
    const HOLD_QUIET_FRAMES: u32 = 12;

    pub fn new() -> Self {
        Self {
            speaking: false,
            quiet_frames: 0,
        }
    }

    pub fn is_speaking(&self) -> bool {
        self.speaking
    }

    /// PCMフレームを観測し、状態が変わったときだけ新しい状態を返す。
    pub fn observe(&mut self, pcm: &[i16]) -> Option<bool> {
        if pcm.is_empty() {
            return None;
        }
        let mean_square = pcm
            .iter()
            .map(|&sample| {
                let sample = sample as f32;
                sample * sample
            })
            .sum::<f32>()
            / pcm.len() as f32;
        let rms = mean_square.sqrt();

        if !self.speaking {
            if rms >= Self::START_RMS {
                self.speaking = true;
                self.quiet_frames = 0;
                return Some(true);
            }
            return None;
        }

        if rms >= Self::CONTINUE_RMS {
            self.quiet_frames = 0;
            return None;
        }

        self.quiet_frames += 1;
        if self.quiet_frames >= Self::HOLD_QUIET_FRAMES {
            self.speaking = false;
            self.quiet_frames = 0;
            return Some(false);
        }
        None
    }

    /// ミュート・退出・切断時に即座に消す。変わったときだけ新しい状態を返す。
    pub fn reset(&mut self) -> Option<bool> {
        self.quiet_frames = 0;
        if self.speaking {
            self.speaking = false;
            Some(false)
        } else {
            None
        }
    }
}

/// 実測値を見てプロファイルを上下させる適応コントローラ。
///
/// 判定は意図的に単純にしてある:
/// - 実測fpsが目標の7割を下回る、またはCPU使用率が85%超 → 1段階落とす
/// - 実測fpsが目標近く、CPUに余裕があり、それが3回続いたら → 1段階上げる
///   （上げ下げのバタつきを防ぐため、上げるのは遅く・下げるのは速く）
#[derive(Debug, Clone)]
pub struct AdaptiveController {
    profile: ScreenShareProfile,
    ceiling: ScreenShareProfile,
    /// 端末ティア本来の上限。ユーザーが30fps上限を解除したときの戻り先。
    tier_ceiling: ScreenShareProfile,
    good_streak: u32,
}

impl AdaptiveController {
    pub fn new(tier: DeviceTier) -> Self {
        let profile = tier.initial_profile();
        Self {
            profile,
            ceiling: profile,
            tier_ceiling: profile,
            good_streak: 0,
        }
    }

    pub fn profile(&self) -> ScreenShareProfile {
        self.profile
    }

    /// ユーザーが手動で上限fpsを選んだ場合（30 / 60 のみ受け付け、60で頭打ち）。
    /// 30→60 に戻したら上限もプロファイルも元へ戻す（戻らないと一度30にすると
    /// 再起動まで60fps共有できなくなってしまう）。
    pub fn set_user_fps_cap(&mut self, fps: u32) {
        let capped = fps.clamp(15, MAX_SCREEN_FPS);
        if capped <= 30 {
            if self.profile.max_fps > 30 {
                self.profile = ScreenShareProfile::HD_30;
            }
            if self.ceiling.max_fps > 30 {
                self.ceiling = ScreenShareProfile::HD_30;
            }
        } else {
            self.ceiling = self.tier_ceiling;
            // 30fps上限で落とされていた分だけ戻す。実測で苦しくて
            // LOW_15 まで落ちている場合は無理に上げない（observe が戻す）。
            if self.profile == ScreenShareProfile::HD_30 {
                self.profile = self.tier_ceiling;
            }
        }
    }

    /// 1秒ごとの実測値を入れて、次に使うプロファイルを受け取る。
    pub fn observe(&mut self, measured_fps: f32, cpu_load_percent: f32) -> ScreenShareProfile {
        let target = self.profile.max_fps as f32;
        let struggling = measured_fps < target * 0.7 || cpu_load_percent > 85.0;
        if struggling {
            self.profile = self.profile.downgrade();
            self.good_streak = 0;
            return self.profile;
        }
        let comfortable = measured_fps >= target * 0.95 && cpu_load_percent < 60.0;
        if comfortable && self.profile != self.ceiling {
            self.good_streak += 1;
            if self.good_streak >= 3 {
                self.profile = self.profile.upgrade();
                self.good_streak = 0;
            }
        } else {
            self.good_streak = 0;
        }
        self.profile
    }
}

pub mod media {
    //! メディア入出力の境界（trait）。
    //!
    //! メディア入出力の型定義。実際の転送は kotori-client が
    //! Opus / H.264 トラックへ流し込む形で実装済み。

    /// 20ms分のモノラルPCM（48kHzなら960サンプル）。
    pub struct AudioFrame {
        pub samples: Vec<i16>,
        pub sample_rate_hz: u32,
    }

    /// 画面1フレーム。ピクセル形式は BGRA を想定（Windows/Android共通で扱いやすい）。
    pub struct VideoFrame {
        pub width: u32,
        pub height: u32,
        pub bgra: Vec<u8>,
        /// キャプチャ時刻（単調増加ミリ秒）。
        pub timestamp_ms: u64,
    }

    pub trait AudioCapture: Send {
        fn start(&mut self) -> Result<(), String>;
        fn stop(&mut self);
        /// 次のフレームがあれば返す（ノンブロッキング）。
        fn next_frame(&mut self) -> Option<AudioFrame>;
    }

    pub trait AudioPlayback: Send {
        fn start(&mut self) -> Result<(), String>;
        fn stop(&mut self);
        fn play(&mut self, frame: AudioFrame);
    }

    pub trait ScreenCapture: Send {
        fn start(&mut self) -> Result<(), String>;
        fn stop(&mut self);
        fn next_frame(&mut self) -> Option<VideoFrame>;
    }

    /// 1ピアとの WebRTC 接続の境界（実装は kotori-client）。
    pub trait PeerSession: Send {
        fn set_muted(&mut self, muted: bool);
        fn set_sharing(&mut self, sharing: bool);
        fn close(&mut self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_never_exceed_60fps() {
        for p in [
            ScreenShareProfile::FULL_HD_60,
            ScreenShareProfile::HD_60,
            ScreenShareProfile::HD_30,
            ScreenShareProfile::LOW_15,
        ] {
            assert!(p.max_fps <= MAX_SCREEN_FPS);
        }
    }

    #[test]
    fn modest_device_starts_at_720p60() {
        // 60fpsしか出ないPC / MediaPad M5 想定
        assert_eq!(
            DeviceTier::Modest.initial_profile(),
            ScreenShareProfile::HD_60
        );
    }

    #[test]
    fn downgrades_quickly_when_struggling() {
        let mut c = AdaptiveController::new(DeviceTier::Modest);
        assert_eq!(c.observe(20.0, 50.0), ScreenShareProfile::HD_30);
        assert_eq!(c.observe(5.0, 95.0), ScreenShareProfile::LOW_15);
        // 最下段より下には行かない
        assert_eq!(c.observe(1.0, 99.0), ScreenShareProfile::LOW_15);
    }

    #[test]
    fn upgrades_slowly_and_not_above_ceiling() {
        let mut c = AdaptiveController::new(DeviceTier::Modest);
        c.observe(10.0, 90.0); // HD_30 へ
        assert_eq!(c.profile(), ScreenShareProfile::HD_30);
        // 良好が3回続いて初めて上がる
        assert_eq!(c.observe(30.0, 40.0), ScreenShareProfile::HD_30);
        assert_eq!(c.observe(30.0, 40.0), ScreenShareProfile::HD_30);
        assert_eq!(c.observe(30.0, 40.0), ScreenShareProfile::HD_60);
        // 天井（HD_60）より上には上がらない
        for _ in 0..5 {
            assert_eq!(c.observe(60.0, 10.0), ScreenShareProfile::HD_60);
        }
    }

    #[test]
    fn user_fps_cap_is_clamped_to_60() {
        let mut c = AdaptiveController::new(DeviceTier::Strong);
        c.set_user_fps_cap(144); // 60で頭打ち・現状維持
        assert_eq!(c.profile().max_fps, 60);
        c.set_user_fps_cap(30);
        assert_eq!(c.profile(), ScreenShareProfile::HD_30);
    }

    #[test]
    fn user_fps_cap_30_then_60_restores_profile() {
        // 一度30fps上限にしても、60に戻せば共有プロファイルも戻ること
        let mut c = AdaptiveController::new(DeviceTier::Modest);
        c.set_user_fps_cap(30);
        assert_eq!(c.profile(), ScreenShareProfile::HD_30);
        c.set_user_fps_cap(60);
        assert_eq!(c.profile(), ScreenShareProfile::HD_60);

        let mut strong = AdaptiveController::new(DeviceTier::Strong);
        strong.set_user_fps_cap(30);
        strong.set_user_fps_cap(60);
        assert_eq!(strong.profile(), ScreenShareProfile::FULL_HD_60);

        // 実測で LOW_15 まで落ちているときは上限解除でも無理に上げない
        let mut struggling = AdaptiveController::new(DeviceTier::Modest);
        struggling.observe(10.0, 90.0);
        struggling.observe(10.0, 90.0);
        assert_eq!(struggling.profile(), ScreenShareProfile::LOW_15);
        struggling.set_user_fps_cap(30);
        struggling.set_user_fps_cap(60);
        assert_eq!(struggling.profile(), ScreenShareProfile::LOW_15);
    }

    #[test]
    fn speaking_detector_ignores_quiet_noise_and_detects_voice() {
        let mut detector = SpeakingDetector::new();
        assert_eq!(detector.observe(&[120; 960]), None);
        assert!(!detector.is_speaking());
        assert_eq!(detector.observe(&[1_200; 960]), Some(true));
        assert!(detector.is_speaking());
        // すでに発話中なら、同じ状態を繰り返し通知しない。
        assert_eq!(detector.observe(&[1_200; 960]), None);
    }

    #[test]
    fn speaking_detector_holds_brief_pauses_then_turns_off() {
        let mut detector = SpeakingDetector::new();
        assert_eq!(detector.observe(&[1_200; 960]), Some(true));
        // 継続しきい値以上なら発話中を維持する。
        assert_eq!(detector.observe(&[400; 960]), None);
        for _ in 0..11 {
            assert_eq!(detector.observe(&[0; 960]), None);
            assert!(detector.is_speaking());
        }
        assert_eq!(detector.observe(&[0; 960]), Some(false));
        assert!(!detector.is_speaking());
    }

    #[test]
    fn speaking_detector_reset_turns_off_immediately() {
        let mut detector = SpeakingDetector::new();
        assert_eq!(detector.observe(&[1_200; 960]), Some(true));
        assert_eq!(detector.reset(), Some(false));
        assert_eq!(detector.reset(), None);
    }

    #[test]
    fn tailscale_range_is_100_64_to_100_127() {
        use std::net::Ipv4Addr;
        assert!(is_tailscale_ipv4(Ipv4Addr::new(100, 64, 0, 1)));
        assert!(is_tailscale_ipv4(Ipv4Addr::new(100, 100, 5, 9)));
        assert!(is_tailscale_ipv4(Ipv4Addr::new(100, 127, 255, 254)));
        assert!(!is_tailscale_ipv4(Ipv4Addr::new(100, 63, 0, 1)));
        assert!(!is_tailscale_ipv4(Ipv4Addr::new(100, 128, 0, 1)));
        assert!(!is_tailscale_ipv4(Ipv4Addr::new(192, 168, 1, 10)));
        assert!(!is_tailscale_ipv4(Ipv4Addr::new(10, 0, 0, 5)));
    }

    #[test]
    fn invite_ip_prefers_tailscale_over_lan() {
        use std::net::Ipv4Addr;
        let picked = pick_invite_ipv4([
            Ipv4Addr::new(192, 168, 1, 10),
            Ipv4Addr::new(100, 101, 2, 3),
        ]);
        assert_eq!(
            picked,
            Some((Ipv4Addr::new(100, 101, 2, 3), InviteKind::Tailscale))
        );
    }

    #[test]
    fn invite_ip_falls_back_to_lan_and_skips_loopback() {
        use std::net::Ipv4Addr;
        assert_eq!(
            pick_invite_ipv4([Ipv4Addr::LOCALHOST, Ipv4Addr::new(192, 168, 0, 20)]),
            Some((Ipv4Addr::new(192, 168, 0, 20), InviteKind::Lan))
        );
        assert_eq!(pick_invite_ipv4([Ipv4Addr::LOCALHOST]), None);
        assert_eq!(pick_invite_ipv4([]), None);
    }
}
