//! マイク入力・スピーカー出力（cpal、feature `audio`）。
//!
//! 内部形式は 48kHz モノラル i16 に統一し、デバイス形式との変換はここで行う。
//!
//! デバイス切替への追従: 監視スレッドが既定デバイス（名前・形式）と
//! ストリームエラーを定期的に確認し、消失・既定変更・エラー時は
//! その方向だけ開き直す。ヘッドセットの抜き差しや Windows の既定
//! デバイス変更で、再起動なしに音声が復帰する。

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

/// 開いている（または開くべき）デバイスの素性。既定デバイスが
/// これと食い違ったら開き直す。cpal 0.15 はデバイスIDを公開しない
/// ため名前＋形式で識別する（同名デバイス同士の入れ替えは検知できない）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceIdentity {
    pub name: String,
    pub channels: u16,
    pub sample_rate: u32,
    pub sample_format: String,
}

/// 監視スレッドが次にすべきこと。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceAction {
    /// そのまま使う（未接続同士も含む。現れたら次の確認で開く）。
    Keep,
    /// 現在の既定デバイスで開き直す（初回・切替・エラー復帰）。
    Reopen,
    /// デバイスが消えたので閉じて、再出現を待つ。
    Close,
}

/// 開いているデバイス・現在の既定デバイス・エラー有無から行動を決める。
pub fn device_action(
    opened: Option<&DeviceIdentity>,
    current: Option<&DeviceIdentity>,
    stream_errored: bool,
) -> DeviceAction {
    match (opened, current) {
        (Some(_), None) => DeviceAction::Close,
        (None, Some(_)) => DeviceAction::Reopen,
        (None, None) => DeviceAction::Keep,
        (Some(opened), Some(current)) => {
            if stream_errored || opened != current {
                DeviceAction::Reopen
            } else {
                DeviceAction::Keep
            }
        }
    }
}

/// 音声入出力の現在状態（UI表示用。デバイス切替で随時更新される）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioStatus {
    /// マイク名（開けている場合）。
    pub input_name: Option<String>,
    /// マイクを開けていない理由（権限なし・デバイスなし等）。
    pub input_error: Option<String>,
    /// スピーカー名（開けている場合）。
    pub output_name: Option<String>,
    /// スピーカーを開けていない理由。
    pub output_error: Option<String>,
}

#[cfg(feature = "audio")]
mod device {
    use super::*;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    /// 既定デバイスの確認間隔。抜き差し・切替に1秒以内で追従する。
    const POLL_INTERVAL: Duration = Duration::from_millis(500);
    /// 開き直しに失敗した時の再試行間隔（同じデバイスに対して）。
    const RETRY_INTERVAL: Duration = Duration::from_secs(2);

    pub struct AudioIo {
        status: Arc<Mutex<AudioStatus>>,
        stop: Arc<AtomicBool>,
        supervisor: Option<std::thread::JoinHandle<()>>,
    }

    impl AudioIo {
        /// 現在の状態（デバイス切替・復帰が反映される）。
        pub fn status(&self) -> AudioStatus {
            self.status.lock().map(|s| s.clone()).unwrap_or_default()
        }
    }

    impl Drop for AudioIo {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.supervisor.take() {
                let _ = handle.join();
            }
        }
    }

    /// 片方向（入力または出力）の開いているストリームと素性。
    struct OpenStream {
        _stream: cpal::Stream,
        identity: DeviceIdentity,
        /// cpal のエラーコールバックが立てる（デバイス消失など）。
        errored: Arc<AtomicBool>,
    }

    /// マイク入力を開始し、48kHzモノラルPCMを上限付き `tx` へ流す。
    /// 各PCMには取得時点のセッション世代（`epoch`）を付ける。入室前に
    /// 録れた音声が入室後に遅れて相手へ届かないよう、受け側で世代が
    /// 合わない分を捨てるため。スピーカー出力は `playback` から再生する。
    ///
    /// 最初の試行は同期で行い、結果を `status()` で即確認できる。
    /// 失敗しても監視スレッドが再試行し続けるため、後からデバイスを
    /// つないだり権限を直したりすれば自動で復帰する。
    pub fn start(
        tx: SyncSender<(u64, Vec<i16>)>,
        epoch: Arc<AtomicU64>,
        playback: PlaybackBuffer,
    ) -> AudioIo {
        let status = Arc::new(Mutex::new(AudioStatus::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let supervisor = {
            let status = status.clone();
            let stop = stop.clone();
            std::thread::spawn(move || supervise(tx, epoch, playback, status, stop))
        };
        // 初回の開通結果を UI がすぐ表示できるよう、少しだけ待つ。
        // 監視スレッドの初回試行はポーリング待ちなしで即行われる。
        for _ in 0..100 {
            {
                let s = status.lock().unwrap();
                if s.input_name.is_some()
                    || s.input_error.is_some()
                    || s.output_name.is_some()
                    || s.output_error.is_some()
                {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        AudioIo {
            status,
            stop,
            supervisor: Some(supervisor),
        }
    }

    fn set_status(status: &Arc<Mutex<AudioStatus>>, update: impl FnOnce(&mut AudioStatus)) {
        if let Ok(mut s) = status.lock() {
            update(&mut s);
        }
    }

    /// 既定デバイスの素性を取る。デバイスなし・形式取得失敗なら
    /// (None, 理由) を返す。
    fn current_identity(
        host: &cpal::Host,
        input: bool,
    ) -> (Option<DeviceIdentity>, Option<String>) {
        let device = if input {
            host.default_input_device()
        } else {
            host.default_output_device()
        };
        let Some(device) = device else {
            return (
                None,
                Some(if input {
                    "マイクが見つかりません（接続とWindowsのサウンド設定を確認してね）".into()
                } else {
                    "スピーカーが見つかりません".into()
                }),
            );
        };
        let config = if input {
            device.default_input_config()
        } else {
            device.default_output_config()
        };
        match config {
            Ok(config) => (
                Some(DeviceIdentity {
                    name: device.name().unwrap_or_else(|_| {
                        if input {
                            "マイク"
                        } else {
                            "スピーカー"
                        }
                        .into()
                    }),
                    channels: config.channels(),
                    sample_rate: config.sample_rate().0,
                    sample_format: config.sample_format().to_string(),
                }),
                None,
            ),
            Err(e) => (None, Some(e.to_string())),
        }
    }

    /// 監視ループ。入力・出力を独立に開き直すので、片方の切替で
    /// もう片方が途切れることはない。
    fn supervise(
        tx: SyncSender<(u64, Vec<i16>)>,
        epoch: Arc<AtomicU64>,
        playback: PlaybackBuffer,
        status: Arc<Mutex<AudioStatus>>,
        stop: Arc<AtomicBool>,
    ) {
        let mut input: Option<OpenStream> = None;
        let mut output: Option<OpenStream> = None;
        // 同じデバイスへの再試行を間引くための記録。
        let mut input_retry: Option<(DeviceIdentity, Instant)> = None;
        let mut output_retry: Option<(DeviceIdentity, Instant)> = None;
        while !stop.load(Ordering::SeqCst) {
            let host = cpal::default_host();
            supervise_input(&host, &tx, &epoch, &status, &mut input, &mut input_retry);
            supervise_output(&host, &playback, &status, &mut output, &mut output_retry);
            // 停止要求に素早く応えるよう細かく寝る。
            for _ in 0..10 {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(POLL_INTERVAL / 10);
            }
        }
        // ストリームはここで閉じる（drop）。
    }

    fn retry_due(retry: &Option<(DeviceIdentity, Instant)>, current: &DeviceIdentity) -> bool {
        match retry {
            Some((identity, at)) if identity == current => at.elapsed() >= RETRY_INTERVAL,
            _ => true,
        }
    }

    fn supervise_input(
        host: &cpal::Host,
        tx: &SyncSender<(u64, Vec<i16>)>,
        epoch: &Arc<AtomicU64>,
        status: &Arc<Mutex<AudioStatus>>,
        opened: &mut Option<OpenStream>,
        retry: &mut Option<(DeviceIdentity, Instant)>,
    ) {
        let (current, current_error) = current_identity(host, true);
        let errored = opened
            .as_ref()
            .map(|s| s.errored.load(Ordering::SeqCst))
            .unwrap_or(false);
        match device_action(
            opened.as_ref().map(|s| &s.identity),
            current.as_ref(),
            errored,
        ) {
            DeviceAction::Keep => {
                if opened.is_none() {
                    set_status(status, |s| {
                        s.input_name = None;
                        s.input_error = current_error;
                    });
                }
            }
            DeviceAction::Close => {
                *opened = None;
                *retry = None;
                set_status(status, |s| {
                    s.input_name = None;
                    s.input_error = current_error;
                });
            }
            DeviceAction::Reopen => {
                let current = current.unwrap();
                if !retry_due(retry, &current) {
                    return;
                }
                // 先に古いストリームを閉じてから開く（同じデバイスの
                // 二重オープンで失敗しないため）。
                *opened = None;
                match start_input(host, tx.clone(), epoch.clone()) {
                    Ok(stream) => {
                        *retry = None;
                        set_status(status, |s| {
                            s.input_name = Some(stream.identity.name.clone());
                            s.input_error = None;
                        });
                        *opened = Some(stream);
                    }
                    Err(e) => {
                        *retry = Some((current, Instant::now()));
                        set_status(status, |s| {
                            s.input_name = None;
                            s.input_error = Some(e);
                        });
                    }
                }
            }
        }
    }

    fn supervise_output(
        host: &cpal::Host,
        playback: &PlaybackBuffer,
        status: &Arc<Mutex<AudioStatus>>,
        opened: &mut Option<OpenStream>,
        retry: &mut Option<(DeviceIdentity, Instant)>,
    ) {
        let (current, current_error) = current_identity(host, false);
        let errored = opened
            .as_ref()
            .map(|s| s.errored.load(Ordering::SeqCst))
            .unwrap_or(false);
        match device_action(
            opened.as_ref().map(|s| &s.identity),
            current.as_ref(),
            errored,
        ) {
            DeviceAction::Keep => {
                if opened.is_none() {
                    set_status(status, |s| {
                        s.output_name = None;
                        s.output_error = current_error;
                    });
                }
            }
            DeviceAction::Close => {
                *opened = None;
                *retry = None;
                set_status(status, |s| {
                    s.output_name = None;
                    s.output_error = current_error;
                });
            }
            DeviceAction::Reopen => {
                let current = current.unwrap();
                if !retry_due(retry, &current) {
                    return;
                }
                *opened = None;
                match start_output(host, playback.clone()) {
                    Ok(stream) => {
                        *retry = None;
                        set_status(status, |s| {
                            s.output_name = Some(stream.identity.name.clone());
                            s.output_error = None;
                        });
                        *opened = Some(stream);
                    }
                    Err(e) => {
                        *retry = Some((current, Instant::now()));
                        set_status(status, |s| {
                            s.output_name = None;
                            s.output_error = Some(e);
                        });
                    }
                }
            }
        }
    }

    fn identity_of(
        device: &cpal::Device,
        config: &cpal::SupportedStreamConfig,
        fallback_name: &str,
    ) -> DeviceIdentity {
        DeviceIdentity {
            name: device.name().unwrap_or_else(|_| fallback_name.into()),
            channels: config.channels(),
            sample_rate: config.sample_rate().0,
            sample_format: config.sample_format().to_string(),
        }
    }

    fn start_input(
        host: &cpal::Host,
        tx: SyncSender<(u64, Vec<i16>)>,
        epoch: Arc<AtomicU64>,
    ) -> Result<OpenStream, String> {
        let device = host
            .default_input_device()
            .ok_or("マイクが見つかりません（接続とWindowsのサウンド設定を確認してね）")?;
        let config = device.default_input_config().map_err(|e| e.to_string())?;
        let identity = identity_of(&device, &config, "マイク");
        let channels = config.channels() as usize;
        let rate = config.sample_rate().0;
        let stream_config: cpal::StreamConfig = config.clone().into();
        let errored = Arc::new(AtomicBool::new(false));
        // 形式ごとにコールバックの型が変わるのでマクロで展開する。
        // どの形式でも f32 へ変換してから共通処理へ渡す
        // （切替先デバイスの形式が違っても開けるように）。
        macro_rules! build {
            ($t:ty) => {{
                let tx = tx.clone();
                let epoch = epoch.clone();
                let errored_flag = errored.clone();
                device.build_input_stream(
                    &stream_config,
                    move |data: &[$t], _| {
                        // コールバックは絶対にブロックしない。キューが満杯なら捨てる。
                        let epoch = epoch.load(Ordering::SeqCst);
                        let f: Vec<f32> = data
                            .iter()
                            .map(|s| cpal::Sample::to_sample::<f32>(*s))
                            .collect();
                        try_send_drop(&tx, (epoch, to_mono_48k(&f, channels, rate)));
                    },
                    move |e| {
                        eprintln!("マイク入力エラー: {e}");
                        errored_flag.store(true, Ordering::SeqCst);
                    },
                    None,
                )
            }};
        }
        let stream = match config.sample_format() {
            cpal::SampleFormat::I8 => build!(i8),
            cpal::SampleFormat::I16 => build!(i16),
            cpal::SampleFormat::I32 => build!(i32),
            cpal::SampleFormat::I64 => build!(i64),
            cpal::SampleFormat::U8 => build!(u8),
            cpal::SampleFormat::U16 => build!(u16),
            cpal::SampleFormat::U32 => build!(u32),
            cpal::SampleFormat::U64 => build!(u64),
            cpal::SampleFormat::F32 => build!(f32),
            cpal::SampleFormat::F64 => build!(f64),
            _ => return Err("未対応のマイク形式です".into()),
        }
        .map_err(|e| e.to_string())?;
        stream
            .play()
            .map_err(|e| format!("マイクを開始できませんでした（権限が無い可能性）: {e}"))?;
        Ok(OpenStream {
            _stream: stream,
            identity,
            errored,
        })
    }

    fn start_output(host: &cpal::Host, playback: PlaybackBuffer) -> Result<OpenStream, String> {
        let device = host
            .default_output_device()
            .ok_or("スピーカーが見つかりません")?;
        let config = device.default_output_config().map_err(|e| e.to_string())?;
        let identity = identity_of(&device, &config, "スピーカー");
        let channels = config.channels() as usize;
        let rate = config.sample_rate().0;
        let stream_config: cpal::StreamConfig = config.clone().into();
        let errored = Arc::new(AtomicBool::new(false));
        macro_rules! build {
            ($t:ty) => {{
                let playback = playback.clone();
                let errored_flag = errored.clone();
                let mut pos = 0.0f64;
                let step = 48_000.0 / rate as f64;
                device.build_output_stream(
                    &stream_config,
                    move |data: &mut [$t], _| {
                        fill(data, channels, &playback, &mut pos, step, |s| {
                            <$t as cpal::Sample>::from_sample(s)
                        });
                    },
                    move |e| {
                        eprintln!("スピーカー出力エラー: {e}");
                        errored_flag.store(true, Ordering::SeqCst);
                    },
                    None,
                )
            }};
        }
        let stream = match config.sample_format() {
            cpal::SampleFormat::I8 => build!(i8),
            cpal::SampleFormat::I16 => build!(i16),
            cpal::SampleFormat::I32 => build!(i32),
            cpal::SampleFormat::I64 => build!(i64),
            cpal::SampleFormat::U8 => build!(u8),
            cpal::SampleFormat::U16 => build!(u16),
            cpal::SampleFormat::U32 => build!(u32),
            cpal::SampleFormat::U64 => build!(u64),
            cpal::SampleFormat::F32 => build!(f32),
            cpal::SampleFormat::F64 => build!(f64),
            _ => return Err("未対応のスピーカー形式です".into()),
        }
        .map_err(|e| e.to_string())?;
        stream.play().map_err(|e| e.to_string())?;
        Ok(OpenStream {
            _stream: stream,
            identity,
            errored,
        })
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

    fn identity(name: &str) -> DeviceIdentity {
        DeviceIdentity {
            name: name.into(),
            channels: 2,
            sample_rate: 48_000,
            sample_format: "f32".into(),
        }
    }

    #[test]
    fn device_action_covers_switch_disappear_and_error() {
        let a = identity("ヘッドセット");
        let b = identity("内蔵マイク");
        // 同じデバイス・エラーなし: そのまま
        assert_eq!(device_action(Some(&a), Some(&a), false), DeviceAction::Keep);
        // 既定デバイスが変わった: 開き直す
        assert_eq!(
            device_action(Some(&a), Some(&b), false),
            DeviceAction::Reopen
        );
        // 同じ名前でも形式が変わったら開き直す
        let mut a2 = a.clone();
        a2.sample_rate = 44_100;
        assert_eq!(
            device_action(Some(&a), Some(&a2), false),
            DeviceAction::Reopen
        );
        // ストリームエラー（消失等）: 開き直す
        assert_eq!(
            device_action(Some(&a), Some(&a), true),
            DeviceAction::Reopen
        );
        // デバイス消失: 閉じて再出現を待つ
        assert_eq!(device_action(Some(&a), None, true), DeviceAction::Close);
        // 再出現: 開く
        assert_eq!(device_action(None, Some(&a), false), DeviceAction::Reopen);
        // ずっと無い: 何もしない
        assert_eq!(device_action(None, None, false), DeviceAction::Keep);
    }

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
