//! マイク入力・スピーカー出力（cpal、feature `audio`）。
//!
//! 内部形式は 48kHz モノラル i16 に統一し、デバイス形式との変換はここで行う。

use std::collections::VecDeque;
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};

/// 上限付きキューへブロックせず送る。満杯なら古い音声を溜め込まず、
/// 新しい分を捨てる（cpal コールバックを止めないため）。
/// 送れたら true、満杯・切断で捨てたら false。
pub fn try_send_drop<T>(tx: &SyncSender<T>, value: T) -> bool {
    tx.try_send(value).is_ok()
}

/// インターリーブされた多チャンネル PCM を 48kHz モノラルへ変換する。
pub fn to_mono_48k(samples: &[f32], channels: usize, sample_rate: u32) -> Vec<i16> {
    if channels == 0 || sample_rate == 0 || samples.is_empty() {
        return Vec::new();
    }
    let frames = samples.len() / channels;
    let mono: Vec<f32> = (0..frames)
        .map(|f| {
            samples[f * channels..(f + 1) * channels]
                .iter()
                .sum::<f32>()
                / channels as f32
        })
        .collect();
    resample(&mono, sample_rate, 48_000)
        .into_iter()
        .map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
        .collect()
}

/// 線形補間リサンプル（軽さ優先。会話音声には十分）。
pub fn resample(samples: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if samples.is_empty() || from_rate == 0 || to_rate == 0 {
        return Vec::new();
    }
    if from_rate == to_rate {
        return samples.to_vec();
    }
    let out_len = samples.len() * to_rate as usize / from_rate as usize;
    (0..out_len)
        .map(|i| {
            let pos = i as f64 * from_rate as f64 / to_rate as f64;
            let idx = pos.floor() as usize;
            let frac = (pos - idx as f64) as f32;
            let a = samples[idx.min(samples.len() - 1)];
            let b = samples[(idx + 1).min(samples.len() - 1)];
            a + (b - a) * frac
        })
        .collect()
}

/// 受信音声の再生バッファ（48kHz モノラル）。複数ピア分は加算ミックスする。
pub type PlaybackBuffer = Arc<Mutex<VecDeque<i16>>>;

pub fn new_playback_buffer() -> PlaybackBuffer {
    Arc::new(Mutex::new(VecDeque::new()))
}

pub fn push_playback(buffer: &PlaybackBuffer, pcm: &[i16]) {
    if let Ok(mut buf) = buffer.lock() {
        // 溜まりすぎたら古い分を捨てて遅延を抑える（最大約0.5秒）
        if buf.len() > 24_000 {
            let excess = buf.len() - 24_000;
            buf.drain(..excess);
        }
        for (i, sample) in pcm.iter().enumerate() {
            if i < buf.len() {
                buf[i] = buf[i].saturating_add(*sample);
            } else {
                buf.push_back(*sample);
            }
        }
    }
}

#[cfg(feature = "audio")]
mod device {
    use super::*;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use std::sync::atomic::{AtomicU64, Ordering};

    pub struct AudioIo {
        _input: Option<cpal::Stream>,
        _output: Option<cpal::Stream>,
        /// マイク名（開けた場合）。UIの権限・デバイス確認表示用。
        pub input_name: Option<String>,
        /// マイクを開けなかった理由（権限なし・デバイスなし等）。黙って無視しない。
        pub input_error: Option<String>,
        /// スピーカーを開けなかった理由。
        pub output_error: Option<String>,
    }

    /// マイク入力を開始し、48kHzモノラルPCMを上限付き `tx` へ流す。
    /// 各PCMには取得時点のセッション世代（`epoch`）を付ける。入室前に
    /// 録れた音声が入室後に遅れて相手へ届かないよう、受け側で世代が
    /// 合わない分を捨てるため。スピーカー出力は `playback` から再生する。
    pub fn start(
        tx: SyncSender<(u64, Vec<i16>)>,
        epoch: Arc<AtomicU64>,
        playback: PlaybackBuffer,
    ) -> Result<AudioIo, String> {
        let host = cpal::default_host();
        // マイク/スピーカーの失敗は握りつぶさず、理由をUIへ返す
        // （権限が無いのに「入室できたが声が届かない」状態にしない）。
        let (input, input_name, input_error) = match start_input(&host, tx, epoch) {
            Ok((stream, name)) => (Some(stream), Some(name), None),
            Err(e) => (None, None, Some(e)),
        };
        let (output, output_error) = match start_output(&host, playback) {
            Ok(stream) => (Some(stream), None),
            Err(e) => (None, Some(e)),
        };
        if input.is_none() && output.is_none() {
            return Err(format!(
                "マイク: {} / スピーカー: {}",
                input_error.as_deref().unwrap_or("不明"),
                output_error.as_deref().unwrap_or("不明")
            ));
        }
        Ok(AudioIo {
            _input: input,
            _output: output,
            input_name,
            input_error,
            output_error,
        })
    }

    fn start_input(
        host: &cpal::Host,
        tx: SyncSender<(u64, Vec<i16>)>,
        epoch: Arc<AtomicU64>,
    ) -> Result<(cpal::Stream, String), String> {
        let device = host
            .default_input_device()
            .ok_or("マイクが見つかりません（接続とWindowsのサウンド設定を確認してね）")?;
        let name = device.name().unwrap_or_else(|_| "マイク".into());
        let config = device.default_input_config().map_err(|e| e.to_string())?;
        let channels = config.channels() as usize;
        let rate = config.sample_rate().0;
        let stream_config: cpal::StreamConfig = config.clone().into();
        let err_fn = |e| eprintln!("マイク入力エラー: {e}");
        let stream = match config.sample_format() {
            cpal::SampleFormat::F32 => device.build_input_stream(
                &stream_config,
                move |data: &[f32], _| {
                    // コールバックは絶対にブロックしない。キューが満杯なら捨てる。
                    let epoch = epoch.load(Ordering::SeqCst);
                    try_send_drop(&tx, (epoch, to_mono_48k(data, channels, rate)));
                },
                err_fn,
                None,
            ),
            cpal::SampleFormat::I16 => device.build_input_stream(
                &stream_config,
                move |data: &[i16], _| {
                    let epoch = epoch.load(Ordering::SeqCst);
                    let f: Vec<f32> = data.iter().map(|s| *s as f32 / i16::MAX as f32).collect();
                    try_send_drop(&tx, (epoch, to_mono_48k(&f, channels, rate)));
                },
                err_fn,
                None,
            ),
            _ => return Err("未対応のマイク形式です".into()),
        }
        .map_err(|e| e.to_string())?;
        stream
            .play()
            .map_err(|e| format!("マイクを開始できませんでした（権限が無い可能性）: {e}"))?;
        Ok((stream, name))
    }

    fn start_output(host: &cpal::Host, playback: PlaybackBuffer) -> Result<cpal::Stream, String> {
        let device = host
            .default_output_device()
            .ok_or("スピーカーが見つかりません")?;
        let config = device.default_output_config().map_err(|e| e.to_string())?;
        let channels = config.channels() as usize;
        let rate = config.sample_rate().0;
        let stream_config: cpal::StreamConfig = config.clone().into();
        let err_fn = |e| eprintln!("スピーカー出力エラー: {e}");
        let mut pos = 0.0f64;
        let step = 48_000.0 / rate as f64;
        let stream = match config.sample_format() {
            cpal::SampleFormat::F32 => device.build_output_stream(
                &stream_config,
                move |data: &mut [f32], _| {
                    fill(data, channels, &playback, &mut pos, step, |s| {
                        s as f32 / i16::MAX as f32
                    });
                },
                err_fn,
                None,
            ),
            cpal::SampleFormat::I16 => device.build_output_stream(
                &stream_config,
                move |data: &mut [i16], _| {
                    fill(data, channels, &playback, &mut pos, step, |s| s);
                },
                err_fn,
                None,
            ),
            _ => return Err("未対応のスピーカー形式です".into()),
        }
        .map_err(|e| e.to_string())?;
        stream.play().map_err(|e| e.to_string())?;
        Ok(stream)
    }

    fn fill<T: Copy>(
        data: &mut [T],
        channels: usize,
        playback: &PlaybackBuffer,
        pos: &mut f64,
        step: f64,
        convert: impl Fn(i16) -> T,
    ) {
        let Ok(mut buf) = playback.lock() else { return };
        for frame in data.chunks_mut(channels.max(1)) {
            let idx = *pos as usize;
            let sample = if idx < buf.len() { buf[idx] } else { 0 };
            for out in frame.iter_mut() {
                *out = convert(sample);
            }
            *pos += step;
        }
        let consumed = (*pos as usize).min(buf.len());
        buf.drain(..consumed);
        *pos -= consumed as f64;
        if buf.is_empty() {
            *pos = 0.0;
        }
    }
}

#[cfg(feature = "audio")]
pub use device::{start, AudioIo};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_44k_to_mono_48k() {
        let stereo: Vec<f32> = (0..4410).flat_map(|_| [0.5, 0.5]).collect();
        let mono = to_mono_48k(&stereo, 2, 44_100);
        assert_eq!(mono.len(), 4800);
        assert!(mono.iter().all(|s| (*s as i32 - 16_383).abs() < 10));
    }

    #[test]
    fn try_send_drop_discards_when_queue_full() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<i16>>(2);
        assert!(try_send_drop(&tx, vec![1]));
        assert!(try_send_drop(&tx, vec![2]));
        // 満杯ではブロックせず捨てる（古い音声を無制限に溜めない）
        assert!(!try_send_drop(&tx, vec![3]));
        assert_eq!(rx.recv().unwrap(), vec![1]);
        assert!(try_send_drop(&tx, vec![4]));
        drop(rx);
        assert!(!try_send_drop(&tx, vec![5]));
    }

    #[test]
    fn playback_mixes_and_caps() {
        let buf = new_playback_buffer();
        push_playback(&buf, &[1000, 2000]);
        push_playback(&buf, &[500]);
        let locked = buf.lock().unwrap();
        assert_eq!(locked[0], 1500);
        assert_eq!(locked[1], 2000);
    }
}
