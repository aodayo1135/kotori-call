import Foundation
import UIKit

/// 通話画面の状態。Rust コア（NativeBridge）との橋渡しをする。
@MainActor
final class CallViewModel: ObservableObject {
    @Published var displayName: String {
        didSet { UserDefaults.standard.set(displayName, forKey: "displayName") }
    }
    @Published var serverURL: String {
        didSet { UserDefaults.standard.set(serverURL, forKey: "serverURL") }
    }
    @Published var roomCode = ""
    @Published private(set) var statusText = "未接続"
    @Published private(set) var isInRoom = false
    @Published private(set) var isConnecting = false
    /// 退出処理中。完了前に再入室すると古い退出が新しい通話を
    /// 殺し得るので、終わるまで入室操作を受け付けない。
    @Published private(set) var isLeaving = false
    @Published private(set) var isMuted = false
    @Published private(set) var remoteImage: UIImage?
    @Published var message: String?

    let coreVersion = NativeBridge.version

    private let audio = AudioEngine()
    private var statusTimer: Timer?
    private var videoTimer: Timer?

    init() {
        displayName = UserDefaults.standard.string(forKey: "displayName") ?? ""
        // 既定はログイン不要モード（公開ブローカー）。保存済みが ws:// の
        // 旧設定でも、部屋を作る時は公開ブローカーへ切り替える。
        serverURL = UserDefaults.standard.string(forKey: "serverURL")
            ?? Self.publicSignalingURL
    }

    /// ログイン不要モードの公開ブローカー（kotori-protocol と同じ値）。
    static let publicSignalingURL = "mqtts://broker.emqx.io:8084/mqtt"

    /// 部屋を作る: 秘密コードを生成し、ログイン不要モードでそのまま入る。
    /// 友達は招待文を貼るだけ（アカウントもポート開放も不要）。
    func createRoom() {
        guard !isInRoom, !isConnecting, !isLeaving else { return }
        serverURL = Self.publicSignalingURL
        roomCode = NativeBridge.generateRoomCode()
        join()
    }

    func join() {
        // 接続中・退出中・入室中の二重入室を止める（join/leave 直列化）。
        guard !isInRoom, !isConnecting, !isLeaving else { return }
        let name = displayName.trimmingCharacters(in: .whitespacesAndNewlines)
        let server = serverURL.trimmingCharacters(in: .whitespacesAndNewlines)
        let code = roomCode.trimmingCharacters(in: .whitespacesAndNewlines).uppercased()
        guard !name.isEmpty else {
            message = "表示名を入れてね"
            return
        }
        guard server.hasPrefix("ws://") || server.hasPrefix("wss://")
            || server.hasPrefix("mqtt://") || server.hasPrefix("mqtts://")
        else {
            message = "サーバーURLは招待文にある接続先をそのまま入れてね"
            return
        }
        guard !code.isEmpty else {
            message = "ルームコードを入れるか、「部屋を作る」を押してね"
            return
        }
        roomCode = code
        message = nil
        isConnecting = true
        statusText = "接続中…"

        AudioEngine.requestMicrophonePermission { [weak self] granted in
            guard let self else { return }
            if !granted {
                self.message = "⚠ マイクの許可がないので声が届きません。設定 > プライバシーとセキュリティ > マイク でKotori Callを許可してね"
            }
            Task {
                // join は最大15秒ブロックするのでバックグラウンドで呼ぶ。
                let ok = await Task.detached(priority: .userInitiated) {
                    NativeBridge.joinRoom(serverURL: server, roomCode: code, displayName: name)
                }.value
                self.isConnecting = false
                if ok {
                    self.isInRoom = true
                    self.isMuted = false
                    self.statusText = NativeBridge.statusText
                    self.startAudioAndTimers()
                } else {
                    self.statusText = NativeBridge.statusText
                }
            }
        }
    }

    func leave() {
        guard isInRoom, !isLeaving else { return }
        stopAudioAndTimers()
        isInRoom = false
        isMuted = false
        remoteImage = nil
        // 退出完了までは「退出中…」を表示し、入室ボタンを止める。
        // 先に再入室できると、遅れて終わる退出処理（Rust 側の
        // teardown）が新しい通話を切ってしまうため。
        isLeaving = true
        statusText = "退出中…"
        Task {
            await Task.detached(priority: .userInitiated) {
                NativeBridge.leaveRoom()
            }.value
            isLeaving = false
            statusText = "退出しました"
        }
    }

    func toggleMute() {
        isMuted.toggle()
        NativeBridge.setMuted(isMuted)
        statusText = NativeBridge.statusText
    }

    /// クリップボードの招待文からサーバーURLとルームコードを読み取る。
    func pasteInvite() {
        let text = UIPasteboard.general.string ?? ""
        guard let serverRange = text.range(
            of: "(?:wss?|mqtts?)://[^\\s、。]+", options: .regularExpression)
        else {
            message = "招待文からサーバーとコードを読み取れませんでした"
            return
        }
        let server = String(text[serverRange])
        let rest = text.replacingOccurrences(of: server, with: " ")
        let words = rest.components(separatedBy: CharacterSet.alphanumerics.inverted)
        guard let code = words.filter({ word in
            (4...32).contains(word.count)
                && word.contains(where: { $0.isNumber })
                && word.contains(where: { $0.isUppercase })
        }).max(by: { $0.count < $1.count }) else {
            message = "招待文からサーバーとコードを読み取れませんでした"
            return
        }
        serverURL = server
        roomCode = code.uppercased()
        message = "招待を読み取りました。「部屋に入る」を押してね"
    }

    /// 招待文（サーバーURL＋コード）をコピーする。

    func copyInvite() {
        UIPasteboard.general.string = """
            Kotori Call 招待
            サーバー: \(serverURL)
            ルームコード: \(roomCode)
            """
        message = "招待をコピーしました。友達に送ってね"
    }

    // MARK: - 音声と定期更新

    private func startAudioAndTimers() {
        audio.onMicrophonePCM = { pcm in
            NativeBridge.sendAudioPCM(pcm)
        }
        do {
            try audio.start()
        } catch {
            message = "音声を開始できませんでした: \(error.localizedDescription)"
        }
        // 参加者・発話表示と切断検知（0.5秒間隔）。
        statusTimer = Timer.scheduledTimer(withTimeInterval: 0.5, repeats: true) {
            [weak self] _ in
            Task { @MainActor in self?.refreshStatus() }
        }
        // 相手の画面（共有されていれば）を取り出す（0.1秒間隔）。
        videoTimer = Timer.scheduledTimer(withTimeInterval: 0.1, repeats: true) {
            [weak self] _ in
            Task { @MainActor in self?.refreshVideo() }
        }
    }

    private func stopAudioAndTimers() {
        statusTimer?.invalidate()
        statusTimer = nil
        videoTimer?.invalidate()
        videoTimer = nil
        audio.stop()
    }

    private func refreshStatus() {
        statusText = NativeBridge.statusText
        // サーバー側で切断されていたら未接続表示へ戻す。
        if isInRoom && !NativeBridge.isJoined {
            stopAudioAndTimers()
            isInRoom = false
            isMuted = false
            remoteImage = nil
        }
    }

    private func refreshVideo() {
        guard let frame = NativeBridge.pollVideoFrame() else { return }
        let data = Data(frame.rgba)
        guard let provider = CGDataProvider(data: data as CFData),
            let image = CGImage(
                width: frame.width,
                height: frame.height,
                bitsPerComponent: 8,
                bitsPerPixel: 32,
                bytesPerRow: frame.width * 4,
                space: CGColorSpaceCreateDeviceRGB(),
                bitmapInfo: CGBitmapInfo(
                    rawValue: CGImageAlphaInfo.premultipliedLast.rawValue),
                provider: provider,
                decode: nil,
                shouldInterpolate: true,
                intent: .defaultIntent)
        else { return }
        remoteImage = UIImage(cgImage: image)
    }
}
