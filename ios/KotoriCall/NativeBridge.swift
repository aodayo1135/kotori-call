import Foundation

/// Rust コア（crates/kotori-ios、libkotori_ios.a）への Swift ラッパー。
/// 通話ロジックは Rust 側（kotori-client）に置き、Swift は
/// 権限・マイク/スピーカー・画面表示など Apple 固有処理だけを担当する。
enum NativeBridge {
    /// 疎通確認用。例: "kotori-core 1.0.0-beta.1"
    static var version: String {
        takeString(kotori_version())
    }

    /// 「部屋を作る」用のランダムなルームコード（紛らわしい文字なし・6文字）。
    static func generateRoomCode() -> String {
        takeString(kotori_generate_room_code())
    }

    /// 部屋へ入る。接続完了までブロックする（最大15秒）ので、
    /// 必ずバックグラウンドキューから呼ぶこと。
    /// serverURL は "ws://host:8080/ws" 形式。
    static func joinRoom(serverURL: String, roomCode: String, displayName: String) -> Bool {
        serverURL.withCString { server in
            roomCode.withCString { room in
                displayName.withCString { name in
                    kotori_join_room(server, room, name)
                }
            }
        }
    }

    /// 部屋から出る。少しブロックするのでバックグラウンド推奨。
    static func leaveRoom() {
        kotori_leave_room()
    }

    static func setMuted(_ muted: Bool) {
        kotori_set_muted(muted)
    }

    /// 画面共有の開始/停止を Rust 側へ伝える（フレーム送信とは別）。
    /// 実際に画面を送るには ReplayKit Broadcast Upload Extension が
    /// 別途必要で、現状は未配線（ios/README.md 参照）。
    static func setSharing(_ sharing: Bool) {
        kotori_set_sharing(sharing)
    }

    /// マイクPCM（48kHz モノラル PCM16）を送る。
    static func sendAudioPCM(_ pcm: [Int16]) {
        pcm.withUnsafeBufferPointer { buffer in
            kotori_send_audio_pcm(buffer.baseAddress, buffer.count)
        }
    }

    /// 再生用PCM（48kHz モノラル）を取り出す。無ければ空配列。
    static func pollAudioPCM(maxSamples: Int = 4_800) -> [Int16] {
        var buffer = [Int16](repeating: 0, count: maxSamples)
        let count = buffer.withUnsafeMutableBufferPointer { pointer in
            kotori_poll_audio_pcm(pointer.baseAddress, pointer.count)
        }
        return Array(buffer.prefix(count))
    }

    /// 参加者・発話・接続状態の表示用文字列。
    static var statusText: String {
        takeString(kotori_status_text())
    }

    /// Rust側で入室中か。サーバー切断時にUIを未接続へ戻す同期用。
    static var isJoined: Bool {
        kotori_is_joined()
    }

    /// 最新の相手画面RGBA。新しいフレームが無ければ nil。
    static func pollVideoFrame() -> (width: Int, height: Int, rgba: [UInt8])? {
        var width: UInt32 = 0
        var height: UInt32 = 0
        var length = 0
        guard let pointer = kotori_poll_video_frame(&width, &height, &length), length > 0 else {
            return nil
        }
        defer { kotori_free_buffer(pointer, length) }
        let rgba = Array(UnsafeBufferPointer(start: pointer, count: length))
        return (Int(width), Int(height), rgba)
    }

    /// Rust が返した C 文字列を Swift String へ移して解放する。
    private static func takeString(_ pointer: UnsafeMutablePointer<CChar>?) -> String {
        guard let pointer else { return "" }
        defer { kotori_free_string(pointer) }
        return String(cString: pointer)
    }
}
