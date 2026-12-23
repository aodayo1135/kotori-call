//! 画面キャプチャの境界（scrap）。feature `screen` 有効時のみコンパイルされる。
//!
//! TODO: 取得フレームをプロファイル解像度へ縮小し、エンコードして送る。
//! 送信fpsは kotori-core の AdaptiveController が決める（最大60fps）。

use scrap::{Capturer, Display};

pub fn primary_display_size() -> Option<(usize, usize)> {
    let display = Display::primary().ok()?;
    Some((display.width(), display.height()))
}

/// 1フレーム取得を試みる。WouldBlock のときは None（次フレーム待ち）。
pub fn try_capture_once() -> Option<(usize, usize, Vec<u8>)> {
    let display = Display::primary().ok()?;
    let (w, h) = (display.width(), display.height());
    let mut capturer = Capturer::new(display).ok()?;
    match capturer.frame() {
        Ok(frame) => Some((w, h, frame.to_vec())),
        Err(_) => None,
    }
}
