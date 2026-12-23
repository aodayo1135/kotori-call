//! マイク入力の境界（cpal）。feature `audio` 有効時のみコンパイルされる。
//!
//! TODO: 取得したPCMを Opus エンコードして WebRTC トラックへ流す。
//! ここでは入力デバイスの列挙とレベル計測までの土台を用意する。

use cpal::traits::{DeviceTrait, HostTrait};

pub fn default_input_device_name() -> Option<String> {
    cpal::default_host()
        .default_input_device()
        .and_then(|d| d.name().ok())
}

pub fn default_output_device_name() -> Option<String> {
    cpal::default_host()
        .default_output_device()
        .and_then(|d| d.name().ok())
}

/// PCMサンプル列のピークレベル（0.0〜1.0）。マイクテスト表示用。
pub fn peak_level(samples: &[i16]) -> f32 {
    samples
        .iter()
        .map(|s| (*s as f32 / i16::MAX as f32).abs())
        .fold(0.0f32, f32::max)
}
