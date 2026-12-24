//! 画面キャプチャ（scrap、feature `screen`）。
//! プロファイルの fps（最大60）で間引いて BGRA フレームを送る。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
#[cfg(feature = "screen")]
use std::time::{Duration, Instant};

pub struct ScreenCapture {
    stop: Arc<AtomicBool>,
    fps: Arc<AtomicU32>,
}

impl ScreenCapture {
    pub fn set_fps(&self, fps: u32) {
        self.fps.store(fps.clamp(1, 60), Ordering::Relaxed);
    }
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(feature = "screen")]
pub fn start(tx: Sender<(Vec<u8>, u32, u32)>, fps: u32) -> Result<ScreenCapture, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let fps = Arc::new(AtomicU32::new(fps.clamp(1, 60)));
    let stop_thread = stop.clone();
    let fps_thread = fps.clone();
    std::thread::spawn(move || {
        let Ok(display) = scrap::Display::primary() else {
            return;
        };
        let (width, height) = (display.width() as u32, display.height() as u32);
        let Ok(mut capturer) = scrap::Capturer::new(display) else {
            return;
        };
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
                    // scrap のフレームは行ストライド付きの場合があるので詰め直す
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
                    if tx.send((packed, width, height)).is_err() {
                        break;
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    Ok(ScreenCapture { stop, fps })
}

#[cfg(not(feature = "screen"))]
pub fn start(_tx: Sender<(Vec<u8>, u32, u32)>, _fps: u32) -> Result<ScreenCapture, String> {
    Err("画面キャプチャは screen feature 有効時のみ使えます".into())
}
