//! メディアのコーデック層。
//!
//! - 音声: Opus 48kHz モノラル / 32kbps（20msフレーム）。会話には十分で軽い。
//! - 画面: H.264 (OpenH264, ScreenContentRealTime)。VP8 より再生側の
//!   ハードウェアデコード対応が Windows/Android とも広く、弱い端末でも
//!   受け側の負荷が低いため選んだ。送信は最大60fpsで絶対に頭打ちにする。

use kotori_core::{ScreenShareProfile, MAX_SCREEN_FPS, OPUS_BITRATE_BPS, OPUS_SAMPLE_RATE_HZ};
use std::time::{Duration, Instant};

/// Opus 1フレーム分のサンプル数（48kHz × 20ms = 960）。
pub const OPUS_FRAME_SAMPLES: usize = (OPUS_SAMPLE_RATE_HZ as usize) * 20 / 1000;

pub struct OpusEncoder {
    inner: opus::Encoder,
}

impl OpusEncoder {
    pub fn new() -> Result<Self, String> {
        let mut inner = opus::Encoder::new(
            OPUS_SAMPLE_RATE_HZ,
            opus::Channels::Mono,
            opus::Application::Voip,
        )
        .map_err(|e| e.to_string())?;
        inner
            .set_bitrate(opus::Bitrate::Bits(OPUS_BITRATE_BPS as i32))
            .map_err(|e| e.to_string())?;
        Ok(Self { inner })
    }

    /// 960サンプル（20ms）をエンコードする。
    pub fn encode(&mut self, pcm: &[i16]) -> Result<Vec<u8>, String> {
        let mut out = vec![0u8; 4000];
        let n = self
            .inner
            .encode(pcm, &mut out)
            .map_err(|e| e.to_string())?;
        out.truncate(n);
        Ok(out)
    }
}

pub struct OpusDecoder {
    inner: opus::Decoder,
}

impl OpusDecoder {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            inner: opus::Decoder::new(OPUS_SAMPLE_RATE_HZ, opus::Channels::Mono)
                .map_err(|e| e.to_string())?,
        })
    }

    /// Opusパケットを 48kHz モノラル PCM に戻す。
    pub fn decode(&mut self, packet: &[u8]) -> Result<Vec<i16>, String> {
        let mut out = vec![0i16; OPUS_FRAME_SAMPLES * 6];
        let n = self
            .inner
            .decode(packet, &mut out, false)
            .map_err(|e| e.to_string())?;
        out.truncate(n);
        Ok(out)
    }
}

/// 画面フレームの送信ペーシング。プロファイルのfps（最大60）を超えて送らない。
#[derive(Debug)]
pub struct FramePacer {
    profile: ScreenShareProfile,
    last_sent: Option<Instant>,
    pub sent: u64,
    pub dropped: u64,
}

impl FramePacer {
    pub fn new(profile: ScreenShareProfile) -> Self {
        Self {
            profile: clamp_profile(profile),
            last_sent: None,
            sent: 0,
            dropped: 0,
        }
    }

    pub fn set_profile(&mut self, profile: ScreenShareProfile) {
        self.profile = clamp_profile(profile);
    }

    pub fn profile(&self) -> ScreenShareProfile {
        self.profile
    }

    /// 今送ってよいか。送る場合は送信時刻を記録する。
    pub fn should_send(&mut self, now: Instant) -> bool {
        // 締切を interval ずつ進める方式にして、丸めで fps が痩せないようにする。
        // ただし遅れが溜まったら now にリセットし、バースト送信はしない。
        let interval = Duration::from_secs_f64(1.0 / self.profile.max_fps as f64);
        match self.last_sent {
            Some(deadline) if now < deadline => {
                self.dropped += 1;
                false
            }
            Some(deadline) => {
                let next = deadline + interval;
                self.last_sent = Some(if next <= now { now + interval } else { next });
                self.sent += 1;
                true
            }
            None => {
                self.last_sent = Some(now + interval);
                self.sent += 1;
                true
            }
        }
    }
}

/// どんな入力でも 60fps を超えるプロファイルにはしない。
pub fn clamp_profile(mut profile: ScreenShareProfile) -> ScreenShareProfile {
    profile.max_fps = profile.max_fps.clamp(1, MAX_SCREEN_FPS);
    profile
}

/// プロファイルの上限に収まる偶数寸法へ（縦横比維持で）縮小先を決める。
pub fn scaled_dimensions(src_w: u32, src_h: u32, profile: ScreenShareProfile) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (0, 0);
    }
    let scale = (profile.max_width as f64 / src_w as f64)
        .min(profile.max_height as f64 / src_h as f64)
        .min(1.0);
    let even = |v: f64| ((v as u32) / 2 * 2).max(2);
    (even(src_w as f64 * scale), even(src_h as f64 * scale))
}

/// BGRA フレームを最近傍で縮小する（軽さ優先。画面共有では十分）。
pub fn scale_bgra(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    if src_w == dst_w && src_h == dst_h {
        return src.to_vec();
    }
    let mut dst = vec![0u8; (dst_w * dst_h * 4) as usize];
    for y in 0..dst_h {
        let sy = (y as u64 * src_h as u64 / dst_h.max(1) as u64) as u32;
        for x in 0..dst_w {
            let sx = (x as u64 * src_w as u64 / dst_w.max(1) as u64) as u32;
            let si = ((sy * src_w + sx) * 4) as usize;
            let di = ((y * dst_w + x) * 4) as usize;
            if si + 4 <= src.len() {
                dst[di..di + 4].copy_from_slice(&src[si..si + 4]);
            }
        }
    }
    dst
}

/// H.264 エンコーダ（OpenH264）。プロファイルのビットレート/最大fpsで初期化する。
pub struct H264Encoder {
    inner: openh264::encoder::Encoder,
    profile: ScreenShareProfile,
    frames_since_keyframe: u32,
}

impl H264Encoder {
    pub fn new(profile: ScreenShareProfile) -> Result<Self, String> {
        let profile = clamp_profile(profile);
        let config = openh264::encoder::EncoderConfig::new()
            .set_bitrate_bps(profile.max_bitrate_bps)
            .max_frame_rate(profile.max_fps as f32)
            .usage_type(openh264::encoder::UsageType::ScreenContentRealTime)
            .enable_skip_frame(true);
        let inner = openh264::encoder::Encoder::with_api_config(
            openh264::OpenH264API::from_source(),
            config,
        )
        .map_err(|e| e.to_string())?;
        Ok(Self {
            inner,
            profile,
            frames_since_keyframe: 0,
        })
    }

    pub fn profile(&self) -> ScreenShareProfile {
        self.profile
    }

    /// BGRA フレームをプロファイル寸法へ縮小して Annex B の H.264 にする。
    /// スキップされたフレームは空Vecを返す。
    pub fn encode_bgra(&mut self, bgra: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
        let (dw, dh) = scaled_dimensions(width, height, self.profile);
        if dw == 0 || dh == 0 || bgra.len() < (width * height * 4) as usize {
            return Err("フレームサイズが不正です".into());
        }
        let scaled = scale_bgra(bgra, width, height, dw, dh);
        let source = openh264::formats::BgraSliceU8::new(&scaled, (dw as usize, dh as usize));
        let yuv = openh264::formats::YUVBuffer::from_rgb_source(source);
        // 接続直後やパケットロス後でも復帰できるよう、約2秒ごとに
        // キーフレーム（SPS/PPS+IDR）を出す。
        self.frames_since_keyframe += 1;
        if self.frames_since_keyframe >= self.profile.max_fps.max(1) * 2 {
            self.inner.force_intra_frame();
            self.frames_since_keyframe = 0;
        }
        let bitstream = self.inner.encode(&yuv).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        bitstream.write_vec(&mut out);
        Ok(out)
    }
}

/// H.264 デコーダ。Annex B を入れて RGBA フレームを取り出す（表示用）。
pub struct H264Decoder {
    inner: openh264::decoder::Decoder,
}

impl H264Decoder {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            inner: openh264::decoder::Decoder::new().map_err(|e| e.to_string())?,
        })
    }

    /// デコードできたら (幅, 高さ, RGBA) を返す。
    pub fn decode_rgba(&mut self, annexb: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
        use openh264::formats::YUVSource;
        let decoded = self.inner.decode(annexb).ok()??;
        let (w, h) = decoded.dimensions();
        if w == 0 || h == 0 {
            return None;
        }
        let mut rgba = vec![0u8; w * h * 4];
        decoded.write_rgba8(&mut rgba);
        Some((w as u32, h as u32, rgba))
    }
}

/// RTP の H.264 ペイロード（単一NAL / STAP-A / FU-A）を Annex B へ組み直す。
#[derive(Default)]
pub struct H264Depacketizer {
    current_timestamp: Option<u32>,
    access_unit: Vec<u8>,
    fu_buffer: Vec<u8>,
}

impl H264Depacketizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// marker ビットの立った最後のパケットで、1フレーム分の Annex B を返す。
    pub fn push(&mut self, payload: &[u8], timestamp: u32, marker: bool) -> Option<Vec<u8>> {
        if payload.is_empty() {
            return None;
        }
        // 壊れた／悪意あるストリームで組み立てバッファが無制限に
        // 膨らまないよう上限を設ける（1フレーム 2MiB は画面共有で十分）。
        const MAX_ACCESS_UNIT: usize = 2 * 1024 * 1024;
        if self.access_unit.len() > MAX_ACCESS_UNIT || self.fu_buffer.len() > MAX_ACCESS_UNIT {
            self.access_unit.clear();
            self.fu_buffer.clear();
            self.current_timestamp = None;
            return None;
        }
        if self.current_timestamp != Some(timestamp) {
            self.current_timestamp = Some(timestamp);
            self.access_unit.clear();
            self.fu_buffer.clear();
        }
        match payload[0] & 0x1f {
            24 => {
                // STAP-A: [hdr][size:2][NAL]...
                let mut i = 1;
                while i + 2 <= payload.len() {
                    let size = u16::from_be_bytes([payload[i], payload[i + 1]]) as usize;
                    i += 2;
                    if i + size > payload.len() {
                        break;
                    }
                    self.access_unit.extend_from_slice(&[0, 0, 0, 1]);
                    self.access_unit.extend_from_slice(&payload[i..i + size]);
                    i += size;
                }
            }
            28 => {
                // FU-A: 分割されたNALを組み直す
                if payload.len() < 2 {
                    return None;
                }
                let fu_header = payload[1];
                let start = fu_header & 0x80 != 0;
                let end = fu_header & 0x40 != 0;
                if start {
                    self.fu_buffer.clear();
                    self.fu_buffer
                        .push((payload[0] & 0xe0) | (fu_header & 0x1f));
                }
                self.fu_buffer.extend_from_slice(&payload[2..]);
                if end && !self.fu_buffer.is_empty() {
                    self.access_unit.extend_from_slice(&[0, 0, 0, 1]);
                    self.access_unit.extend_from_slice(&self.fu_buffer);
                    self.fu_buffer.clear();
                }
            }
            1..=23 => {
                self.access_unit.extend_from_slice(&[0, 0, 0, 1]);
                self.access_unit.extend_from_slice(payload);
            }
            _ => {}
        }
        if marker && !self.access_unit.is_empty() {
            self.current_timestamp = None;
            Some(std::mem::take(&mut self.access_unit))
        } else {
            None
        }
    }
}

/// SDP に音声32kbps・映像ビットレート上限を書き込む。
/// Opus の fmtp に maxaveragebitrate、映像 m= セクションに b=AS を足す。
pub fn munge_sdp(sdp: &str, profile: ScreenShareProfile) -> String {
    let mut out = String::with_capacity(sdp.len() + 64);
    let mut in_video = false;
    for line in sdp.lines() {
        if line.starts_with("m=video") {
            in_video = true;
            out.push_str(line);
            out.push_str("\r\n");
            out.push_str(&format!("b=AS:{}\r\n", profile.max_bitrate_bps / 1000));
            continue;
        }
        if line.starts_with("m=") {
            in_video = false;
        }
        if line.starts_with("a=fmtp:") && line.to_lowercase().contains("opus") {
            // fmtp 行そのものにはコーデック名が無いので、後段の判定に任せる
            out.push_str(line);
            out.push_str("\r\n");
            continue;
        }
        let _ = in_video;
        out.push_str(line);
        out.push_str("\r\n");
    }
    // Opus の payload type を rtpmap から探して fmtp に上限を足す
    let opus_pt = sdp.lines().find_map(|line| {
        let rest = line.strip_prefix("a=rtpmap:")?;
        let (pt, codec) = rest.split_once(' ')?;
        codec
            .to_lowercase()
            .starts_with("opus")
            .then(|| pt.to_string())
    });
    if let Some(pt) = opus_pt {
        let fmtp_prefix = format!("a=fmtp:{pt} ");
        if out.contains(&fmtp_prefix) {
            out = out.replacen(
                &fmtp_prefix,
                &format!("{fmtp_prefix}maxaveragebitrate={OPUS_BITRATE_BPS};stereo=0;"),
                1,
            );
        } else {
            out.push_str(&format!(
                "a=fmtp:{pt} maxaveragebitrate={OPUS_BITRATE_BPS};stereo=0\r\n"
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_roundtrip_32kbps() {
        let mut enc = OpusEncoder::new().unwrap();
        let mut dec = OpusDecoder::new().unwrap();
        // 440Hz のサイン波 20ms
        let pcm: Vec<i16> = (0..OPUS_FRAME_SAMPLES)
            .map(|i| {
                ((i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 12_000.0) as i16
            })
            .collect();
        let packet = enc.encode(&pcm).unwrap();
        assert!(!packet.is_empty());
        // 32kbps なら 20ms で約80バイト前後（大きく超えないこと）
        assert!(packet.len() < 200, "packet too big: {}", packet.len());
        let decoded = dec.decode(&packet).unwrap();
        assert_eq!(decoded.len(), OPUS_FRAME_SAMPLES);
        assert!(decoded.iter().any(|s| s.abs() > 1000));
    }

    #[test]
    fn pacer_never_exceeds_60fps() {
        let mut pacer = FramePacer::new(ScreenShareProfile {
            max_fps: 240,
            ..ScreenShareProfile::FULL_HD_60
        });
        assert_eq!(pacer.profile().max_fps, 60);
        let start = Instant::now();
        let mut sent = 0;
        // 1秒間に 240fps で来ても送れるのは約60枚まで
        for i in 0..240 {
            if pacer.should_send(start + Duration::from_secs_f64(i as f64 / 240.0)) {
                sent += 1;
            }
        }
        assert!((59..=61).contains(&sent), "sent={sent}");
    }

    #[test]
    fn scaling_fits_profile_and_even() {
        assert_eq!(
            scaled_dimensions(1920, 1080, ScreenShareProfile::HD_60),
            (1280, 720)
        );
        assert_eq!(
            scaled_dimensions(800, 600, ScreenShareProfile::HD_60),
            (800, 600)
        );
        assert_eq!(
            scaled_dimensions(1080, 1920, ScreenShareProfile::HD_30),
            (404, 720)
        );
    }

    #[test]
    fn h264_encode_decode_roundtrip() {
        let mut enc = H264Encoder::new(ScreenShareProfile::HD_60).unwrap();
        let mut dec = H264Decoder::new().unwrap();
        let (w, h) = (320u32, 240u32);
        let mut frame = vec![0u8; (w * h * 4) as usize];
        for px in frame.chunks_exact_mut(4) {
            px.copy_from_slice(&[30, 120, 200, 255]); // BGRA
        }
        let mut decoded = None;
        for _ in 0..5 {
            let annexb = enc.encode_bgra(&frame, w, h).unwrap();
            if !annexb.is_empty() {
                decoded = dec.decode_rgba(&annexb).or(decoded);
            }
        }
        let (dw, dh, rgba) = decoded.expect("decoded frame");
        assert_eq!((dw, dh), (320, 240));
        assert_eq!(rgba.len(), (320 * 240 * 4) as usize);
    }

    #[test]
    fn depacketizer_reassembles_fu_a() {
        let mut dep = H264Depacketizer::new();
        // NAL type 5 (IDR) を2分割した FU-A
        let first = [0x7c, 0x85, 1, 2, 3]; // start
        let second = [0x7c, 0x45, 4, 5]; // end
        assert!(dep.push(&first, 100, false).is_none());
        let au = dep.push(&second, 100, true).unwrap();
        assert_eq!(au, vec![0, 0, 0, 1, 0x65, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn sdp_munge_sets_opus_and_video_bitrate() {
        let sdp = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=rtpmap:111 opus/48000/2\r\na=fmtp:111 minptime=10;useinbandfec=1\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=rtpmap:102 H264/90000\r\n";
        let munged = munge_sdp(sdp, ScreenShareProfile::HD_60);
        assert!(munged.contains("maxaveragebitrate=32000"), "{munged}");
        assert!(munged.contains("b=AS:2500"), "{munged}");
    }
}
