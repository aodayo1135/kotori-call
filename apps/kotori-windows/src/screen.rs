//! 画面キャプチャ（scrap、feature `screen`）。
//! プロファイルの fps（最大60）で間引いて BGRA フレームを送る。

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Mutex};

/// 画面フレーム1枚（取得時点の共有セッション世代, BGRA, 幅, 高さ）。
/// 世代が合わないフレームは受け側で捨てる（退出前の画面が再入室後に
/// 遅れて届かないため）。
pub type ScreenFrame = (u64, Vec<u8>, u32, u32);

/// フレームを上限付きキューへブロックせず渡した結果。
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "screen"), allow(dead_code))]
pub enum OfferResult {
    Queued,
    /// キュー満杯。BGRAは大きいので古いフレームを溜めず、この分を捨てる。
    DroppedFull,
    /// 受け側が閉じている（共有終了）。キャプチャを止める合図。
    Disconnected,
}

#[cfg_attr(not(feature = "screen"), allow(dead_code))]
pub fn offer_frame(tx: &SyncSender<ScreenFrame>, frame: ScreenFrame) -> OfferResult {
    match tx.try_send(frame) {
        Ok(()) => OfferResult::Queued,
        Err(TrySendError::Full(_)) => OfferResult::DroppedFull,
        Err(TrySendError::Disconnected(_)) => OfferResult::Disconnected,
    }
}
#[cfg(feature = "screen")]
use std::time::{Duration, Instant};

pub struct ScreenCapture {
    stop: Arc<AtomicBool>,
    fps: Arc<AtomicU32>,
    /// 実際に送れたフレーム数（共有が本当に動いているかUIで確認するため）。
    frames_sent: Arc<AtomicU64>,
    /// キャプチャ途中で止まった理由。
    error: Arc<Mutex<Option<String>>>,
}

impl ScreenCapture {
    pub fn set_fps(&self, fps: u32) {
        self.fps.store(fps.clamp(1, 60), Ordering::Relaxed);
    }
    pub fn frames_sent(&self) -> u64 {
        self.frames_sent.load(Ordering::Relaxed)
    }
    pub fn error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|e| e.clone())
    }
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(feature = "screen")]
pub fn start(
    tx: SyncSender<ScreenFrame>,
    fps: u32,
    epoch: Arc<AtomicU64>,
) -> Result<ScreenCapture, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let fps = Arc::new(AtomicU32::new(fps.clamp(1, 60)));
    let frames_sent = Arc::new(AtomicU64::new(0));
    let error = Arc::new(Mutex::new(None));
    let stop_thread = stop.clone();
    let fps_thread = fps.clone();
    let frames_thread = frames_sent.clone();
    let error_thread = error.clone();
    // キャプチャ開始の成否を同期で受け取る。スレッドの中で黙って終わると
    // 「共有中表示なのに何も送られない」になるため、失敗理由を必ず返す。
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    std::thread::spawn(move || {
        let display = match scrap::Display::primary() {
            Ok(d) => d,
            Err(e) => {
                let _ = ready_tx.send(Err(format!("画面を取得できませんでした: {e}")));
                return;
            }
        };
        let (width, height) = (display.width() as u32, display.height() as u32);
        let mut capturer = match scrap::Capturer::new(display) {
            Ok(c) => c,
            Err(e) => {
                let _ = ready_tx.send(Err(format!("画面キャプチャを開始できませんでした: {e}")));
                return;
            }
        };
        let _ = ready_tx.send(Ok(()));
        let mut last = Instant::now() - Duration::from_secs(1);
        while !stop_thread.load(Ordering::Relaxed) {
            let interval = Duration::from_secs_f64(
                1.0 / fps_thread.load(Ordering::Relaxed).clamp(1, 60) as f64,
            );
            if last.elapsed() < interval {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            match capturer.frame() {
                Ok(frame) => {
                    last = Instant::now();
                    let stride = if height > 0 {
                        frame.len() / height as usize
                    } else {
                        0
                    };
                    let row = width as usize * 4;
                    let packed: Vec<u8> = if stride == row {
                        frame.to_vec()
                    } else {
                        let mut out = Vec::with_capacity(row * height as usize);
                        for y in 0..height as usize {
                            let start = y * stride;
                            if start + row <= frame.len() {
                                out.extend_from_slice(&frame[start..start + row]);
                            }
                        }
                        out
                    };
                    // 上限付きキューへ try_send。満杯ならこのフレームを捨てて
                    // 次の新しいフレームを待つ（古いBGRAを溜め込まない）。
                    match offer_frame(&tx, (epoch.load(Ordering::SeqCst), packed, width, height)) {
                        OfferResult::Queued => {
                            frames_thread.fetch_add(1, Ordering::Relaxed);
                        }
                        OfferResult::DroppedFull => {}
                        OfferResult::Disconnected => break,
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(e) => {
                    if let Ok(mut slot) = error_thread.lock() {
                        *slot = Some(format!("画面キャプチャが止まりました: {e}"));
                    }
                    break;
                }
            }
        }
    });
    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => Ok(ScreenCapture {
            stop,
            fps,
            frames_sent,
            error,
        }),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("画面キャプチャの開始がタイムアウトしました".into()),
    }
}

#[cfg(not(feature = "screen"))]
pub fn start(
    _tx: SyncSender<ScreenFrame>,
    _fps: u32,
    _epoch: Arc<AtomicU64>,
) -> Result<ScreenCapture, String> {
    Err("画面キャプチャは screen feature 有効時のみ使えます".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offer_frame_drops_when_queue_full() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<ScreenFrame>(1);
        assert_eq!(offer_frame(&tx, (1, vec![0; 4], 1, 1)), OfferResult::Queued);
        // 満杯ではブロックせず捨てる
        assert_eq!(
            offer_frame(&tx, (1, vec![1; 4], 1, 1)),
            OfferResult::DroppedFull
        );
        assert_eq!(rx.recv().unwrap().1, vec![0; 4]);
        drop(rx);
        assert_eq!(
            offer_frame(&tx, (1, vec![2; 4], 1, 1)),
            OfferResult::Disconnected
        );
    }
}
