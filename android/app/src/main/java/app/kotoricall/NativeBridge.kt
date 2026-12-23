package app.kotoricall

/**
 * Rust コア (crates/kotori-android) への JNI ブリッジ。
 * 通話ロジックは Rust 側に置き、Kotlin は Android 固有処理だけを担当する。
 */
object NativeBridge {
    init {
        System.loadLibrary("kotori_android")
    }

    /** JNI疎通確認用。例: "kotori-core 0.1.0" */
    external fun version(): String

    /**
     * 部屋への参加を Rust 側に依頼する。
     * TODO: シグナリング接続が未実装のため、現状は常に false が返る。
     */
    external fun joinRoom(roomCode: String, displayName: String): Boolean
}
