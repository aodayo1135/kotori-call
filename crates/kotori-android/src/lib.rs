//! Kotori Call Android ネイティブコア。
//!
//! Kotlin シェル（android/）は権限・MediaProjection・前面サービスなど
//! Android 固有の最小限だけを担当し、通話ロジックはここ（Rust）に置く。
//!
//! TODO(未実装): シグナリング接続と WebRTC メディア転送。
//! 現在の JNI 関数は疎通確認用のスタブで、通話はまだできない。

use jni::objects::{JClass, JString};
use jni::sys::jboolean;
use jni::JNIEnv;
use kotori_core::{AdaptiveController, DeviceTier};

/// MediaPad M5 (Kirin 960) は Modest 扱い: 720p/60fps から開始し、苦しければ落とす。
pub fn default_controller() -> AdaptiveController {
    AdaptiveController::new(DeviceTier::Modest)
}

/// NativeBridge.version() に対応。JNI疎通確認用。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_version(
    env: JNIEnv,
    _class: JClass,
) -> jni::sys::jstring {
    let version = concat!("kotori-core ", env!("CARGO_PKG_VERSION"));
    match env.new_string(version) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// NativeBridge.joinRoom(roomCode, displayName) に対応。
/// TODO: WebSocket シグナリング接続を実装するまでは常に false を返す。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_joinRoom(
    mut env: JNIEnv,
    _class: JClass,
    room_code: JString,
    _display_name: JString,
) -> jboolean {
    let Ok(code) = env.get_string(&room_code) else {
        return 0;
    };
    let code: String = code.into();
    // ルームコードの検証だけは共通ロジックで行う。
    if kotori_protocol::RoomCode::parse(&code).is_err() {
        return 0;
    }
    0 // 未実装: 接続できていないことを正直に返す
}
