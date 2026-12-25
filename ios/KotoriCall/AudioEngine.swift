import AVFoundation
import Foundation

/// マイク取得と相手の声の再生（AVAudioEngine）。
///
/// Rust コアとは 48kHz モノラル PCM16 でやり取りする
/// （Android 版の AudioRecord / AudioTrack と同じ形式）。
/// - マイク: inputNode のタップ → 48kHz モノラルへ変換 → onMicrophonePCM
/// - 再生: 20ms ごとに NativeBridge.pollAudioPCM() を取り出して
///   AVAudioPlayerNode へ積む
///
/// 注意: エコーキャンセル/ノイズ抑制は未実装（他プラットフォームと同じ）。
/// .voiceChat モードで OS 側の通話向け処理には寄せている。
final class AudioEngine {
    /// マイクPCM（48kHz モノラル）が取れるたびに呼ばれる。
    /// オーディオスレッドから呼ばれるので、重い処理はしないこと。
    var onMicrophonePCM: (([Int16]) -> Void)?

    private let engine = AVAudioEngine()
    private let player = AVAudioPlayerNode()
    private var converter: AVAudioConverter?
    private var pollTimer: Timer?
    private(set) var isRunning = false

    private let microphoneFormat = AVAudioFormat(
        commonFormat: .pcmFormatInt16, sampleRate: 48_000, channels: 1, interleaved: true)!
    private let playbackFormat = AVAudioFormat(
        commonFormat: .pcmFormatFloat32, sampleRate: 48_000, channels: 1, interleaved: false)!

    static func requestMicrophonePermission(completion: @escaping (Bool) -> Void) {
        AVAudioSession.sharedInstance().requestRecordPermission { granted in
            DispatchQueue.main.async { completion(granted) }
        }
    }

    func start() throws {
        guard !isRunning else { return }
        let session = AVAudioSession.sharedInstance()
        try session.setCategory(
            .playAndRecord, mode: .voiceChat, options: [.defaultToSpeaker, .allowBluetooth])
        try session.setActive(true)

        if player.engine == nil {
            engine.attach(player)
            engine.connect(player, to: engine.mainMixerNode, format: playbackFormat)
        }

        let input = engine.inputNode
        let inputFormat = input.outputFormat(forBus: 0)
        guard inputFormat.sampleRate > 0 else {
            throw NSError(
                domain: "KotoriCall.AudioEngine", code: 1,
                userInfo: [NSLocalizedDescriptionKey: "マイク入力が使えません"])
        }
        converter = AVAudioConverter(from: inputFormat, to: microphoneFormat)
        input.installTap(onBus: 0, bufferSize: 1_024, format: inputFormat) {
            [weak self] buffer, _ in
            self?.convertAndSend(buffer, inputFormat: inputFormat)
        }

        engine.prepare()
        try engine.start()
        player.play()
        isRunning = true

        // 相手の声を取り出して再生へ積む（20ms 間隔）。
        pollTimer = Timer.scheduledTimer(withTimeInterval: 0.02, repeats: true) {
            [weak self] _ in
            self?.pollAndPlay()
        }
    }

    func stop() {
        guard isRunning else { return }
        pollTimer?.invalidate()
        pollTimer = nil
        engine.inputNode.removeTap(onBus: 0)
        player.stop()
        engine.stop()
        converter = nil
        isRunning = false
        try? AVAudioSession.sharedInstance().setActive(
            false, options: .notifyOthersOnDeactivation)
    }

    private func convertAndSend(_ buffer: AVAudioPCMBuffer, inputFormat: AVAudioFormat) {
        guard let converter else { return }
        let capacity = AVAudioFrameCount(
            Double(buffer.frameLength) * 48_000 / inputFormat.sampleRate) + 64
        guard let output = AVAudioPCMBuffer(pcmFormat: microphoneFormat, frameCapacity: capacity)
        else { return }
        var supplied = false
        var error: NSError?
        let status = converter.convert(to: output, error: &error) { _, outStatus in
            if supplied {
                outStatus.pointee = .noDataNow
                return nil
            }
            supplied = true
            outStatus.pointee = .haveData
            return buffer
        }
        guard status != .error, output.frameLength > 0,
            let channelData = output.int16ChannelData
        else { return }
        let samples = Array(
            UnsafeBufferPointer(start: channelData[0], count: Int(output.frameLength)))
        onMicrophonePCM?(samples)
    }

    private func pollAndPlay() {
        let pcm = NativeBridge.pollAudioPCM()
        guard !pcm.isEmpty,
            let buffer = AVAudioPCMBuffer(
                pcmFormat: playbackFormat, frameCapacity: AVAudioFrameCount(pcm.count)),
            let channelData = buffer.floatChannelData
        else { return }
        buffer.frameLength = AVAudioFrameCount(pcm.count)
        for (index, sample) in pcm.enumerated() {
            channelData[0][index] = Float(sample) / 32_768.0
        }
        player.scheduleBuffer(buffer)
    }
}
