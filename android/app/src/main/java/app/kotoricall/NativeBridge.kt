package app.kotoricall

/**
 * Rust コア (crates/kotori-android) への JNI ブリッジ。
 * 通話ロジックは Rust 側（kotori-client）に置き、
 * Kotlin は Android 固有処理（権限・マイク・スピーカー・画面取得）だけを担当する。
 */
object NativeBridge {
    init {
        // kotori_android は libc++_shared.so に依存する（apk 同梱）。
        // 先に読み込んでおくと古い Android のリンカでも確実に解決できる。
        System.loadLibrary("c++_shared")
        System.loadLibrary("kotori_android")
    }

    /** JNI疎通確認用。例: "kotori-core 1.0.0-beta.1" */
    external fun version(): String

    /** 「部屋を作る」用のランダムなルームコード（紛らわしい文字なし・6文字）。 */
    external fun generateRoomCode(): String

    /**
     * 部屋へ入る。接続完了までブロックする（最大15秒）ので、
     * 必ずバックグラウンドスレッドから呼ぶこと。
     * serverUrl は "ws://host:8080/ws" 形式。
     */
    external fun joinRoom(serverUrl: String, roomCode: String, displayName: String): Boolean

    /** 部屋から出る。少しブロックするのでバックグラウンドスレッド推奨。 */
    external fun leaveRoom()

    external fun setMuted(muted: Boolean)

    /** 画面共有の開始/停止を Rust 側へ伝える（フレーム送信とは別）。 */
    external fun setSharing(sharing: Boolean)

    /** マイクPCM（48kHz モノラル PCM16）を送る。 */
    external fun sendAudioPcm(pcm: ShortArray)

    /** 画面フレーム（RGBA、width*height*4バイト）を送る。60fps上限で間引かれる。 */
    external fun sendScreenFrame(rgba: ByteArray, width: Int, height: Int)

    /** 再生用PCM（48kHz モノラル）を取り出す。無ければ空配列。 */
    external fun pollAudioPcm(): ShortArray

    /** 参加者・接続状態の表示用文字列。 */
    external fun statusText(): String

    /** Rust側で入室中か。サーバー切断時にUIを未接続へ戻す同期用。 */
    external fun isJoined(): Boolean

    /** 最新の相手画面RGBA。新しいフレームが無ければ null。寸法は videoWidth/Height。 */
    external fun pollVideoFrame(): ByteArray?

    external fun videoWidth(): Int

    external fun videoHeight(): Int
}
