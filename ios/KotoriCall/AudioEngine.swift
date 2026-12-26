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
/// 割り込み（電話など）・経路変更（イヤホン抜き差し等）・
/// エンジン構成変更を監視し、通話中なら自動で再開する。
/// エコーキャンセル/ノイズ抑制は inputNode の音声処理
/// （setVoiceProcessingEnabled）を有効化して OS に任せる。
/// 有効化に失敗しても通話自体は継続する。
final class AudioEngine {
    /// マイクPCM（48kHz モノラル）が取れるたびに呼ばれる。
    /// オーディオスレッドから呼ばれるので、重い処理はしないこと。
    var onMicrophonePCM: (([Int16]) -> Void)?

    /// 割り込み・経路変更からの自動復帰に失敗し続けたときに呼ばれる
    /// （メインキュー）。UI へ知らせるための口。
    var onRecoveryFailed: ((Error) -> Void)?

    private let engine = AVAudioEngine()
    private let player = AVAudioPlayerNode()
    private var converter: AVAudioConverter?
    private var pollTimer: Timer?
    private(set) var isRunning = false

    /// ユーザーが通話中（start 済みで stop されていない）かどうか。
    /// 割り込みでエンジンが止まってもこちらは true のままにし、
    /// 終了通知で復帰させる。
    private var wantsRunning = false
    private var isInterrupted = false
    /// startEngine 実行中。自分で起こした構成変更通知で
    /// 再起動を予約しないためのガード。
    private var isStarting = false
    private var observers: [NSObjectProtocol] = []
    private var restartWorkItem: DispatchWorkItem?

    /// 再生待ちフレーム数（メインキューでのみ触る）。
    /// 上限を超えたら古い分を捨てて遅延の蓄積を防ぐ。
    private var pendingPlaybackFrames = 0
    /// player.stop() で捨てた分の完了ハンドラを無効化する世代番号。
    private var playbackGeneration = 0
    /// 再生待ちの上限（48kHz で 0.5 秒分）。
    private static let maxPendingPlaybackFrames = 24_000
    /// 自動復帰のリトライ上限。
    private static let maxRestartAttempts = 3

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
        wantsRunning = true
        isInterrupted = false
        addObservers()
        // 前回の部分失敗でタップ等が残っていても再試行で落ちないよう、
        // 始める前に必ず掃除する（タップ二重設置はクラッシュする）。
        teardownEngine()
        do {
            try startEngine()
        } catch {
            // 部分失敗の後始末。タップ・再生・タイマーを残すと
            // 次の start がクラッシュ/二重再生になる。
            teardownEngine()
            removeObservers()
            wantsRunning = false
            try? AVAudioSession.sharedInstance().setActive(
                false, options: .notifyOthersOnDeactivation)
            throw error
        }
    }

    func stop() {
        guard wantsRunning || isRunning else { return }
        wantsRunning = false
        isInterrupted = false
        restartWorkItem?.cancel()
        restartWorkItem = nil
        removeObservers()
        teardownEngine()
        try? AVAudioSession.sharedInstance().setActive(
            false, options: .notifyOthersOnDeactivation)
    }

    // MARK: - エンジン起動/停止

    /// セッション設定〜タップ設置〜再生開始まで。
    /// 失敗したら呼び出し側が teardownEngine() で掃除すること。
    /// メインキューから呼ぶこと（タイマーと通知をメインに寄せるため）。
    private func startEngine() throws {
        isStarting = true
        defer { isStarting = false }

        let session = AVAudioSession.sharedInstance()
        if session.category != .playAndRecord || session.mode != .voiceChat {
            try session.setCategory(
                .playAndRecord, mode: .voiceChat,
                options: [.defaultToSpeaker, .allowBluetooth])
        }
        try session.setActive(true)

        if player.engine == nil {
            engine.attach(player)
        }
        // 構成変更で接続が外れている場合があるので毎回つなぎ直す。
        engine.disconnectNodeOutput(player)
        engine.connect(player, to: engine.mainMixerNode, format: playbackFormat)

        let input = engine.inputNode
        // エコーキャンセル/ノイズ抑制（OS の音声処理）。
        // 再生グラフを接続した後・エンジン停止中に有効化する
        // （入力フォーマットが変わるので、読むのはこの後）。
        // 失敗しても通話は続ける。既に有効なら触らない
        // （再設定で構成変更通知が再発するのを避ける）。
        if !input.isVoiceProcessingEnabled {
            try? input.setVoiceProcessingEnabled(true)
        }

        let inputFormat = input.outputFormat(forBus: 0)
        guard inputFormat.sampleRate > 0 else {
            throw NSError(
                domain: "KotoriCall.AudioEngine", code: 1,
                userInfo: [NSLocalizedDescriptionKey: "マイク入力が使えません"])
        }
        guard let newConverter = AVAudioConverter(from: inputFormat, to: microphoneFormat)
        else {
            throw NSError(
                domain: "KotoriCall.AudioEngine", code: 2,
                userInfo: [NSLocalizedDescriptionKey: "マイク音声を変換できません"])
        }
        converter = newConverter
        // 念のため既存タップを外してから設置（二重設置クラッシュ防止）。
        input.removeTap(onBus: 0)
        input.installTap(onBus: 0, bufferSize: 1_024, format: inputFormat) {
            [weak self] buffer, _ in
            self?.convertAndSend(buffer, inputFormat: inputFormat)
        }

        engine.prepare()
        try engine.start()
        player.play()
        isRunning = true

        // 相手の声を取り出して再生へ積む（20ms 間隔）。
        if pollTimer == nil {
            pollTimer = Timer.scheduledTimer(withTimeInterval: 0.02, repeats: true) {
                [weak self] _ in
                self?.pollAndPlay()
            }
        }
    }

    /// タップ・再生・エンジン・タイマーを止める。
    /// セッションの無効化はしない（割り込み復帰でも使うため）。
    private func teardownEngine() {
        pollTimer?.invalidate()
        pollTimer = nil
        engine.inputNode.removeTap(onBus: 0)
        player.stop()
        engine.stop()
        converter = nil
        isRunning = false
        pendingPlaybackFrames = 0
        playbackGeneration += 1
    }

    // MARK: - 割り込み・経路変更・構成変更からの復帰

    private func addObservers() {
        guard observers.isEmpty else { return }
        let center = NotificationCenter.default
        observers.append(
            center.addObserver(
                forName: AVAudioSession.interruptionNotification, object: nil, queue: .main
            ) { [weak self] notification in
                self?.handleInterruption(notification)
            })
        observers.append(
            center.addObserver(
                forName: AVAudioSession.routeChangeNotification, object: nil, queue: .main
            ) { [weak self] notification in
                self?.handleRouteChange(notification)
            })
        observers.append(
            center.addObserver(
                forName: .AVAudioEngineConfigurationChange, object: engine, queue: .main
            ) { [weak self] _ in
                // 構成変更ではエンジンが止まり接続も外れるので作り直す。
                self?.scheduleRestart(delay: 0.3)
            })
    }

    private func removeObservers() {
        for observer in observers {
            NotificationCenter.default.removeObserver(observer)
        }
        observers = []
    }

    private func handleInterruption(_ notification: Notification) {
        guard wantsRunning,
            let rawType = notification.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt,
            let type = AVAudioSession.InterruptionType(rawValue: rawType)
        else { return }
        switch type {
        case .began:
            // 電話などが来た。システムがセッションを止めるので、
            // こちらはエンジン側だけ畳んで終了通知を待つ。
            isInterrupted = true
            restartWorkItem?.cancel()
            restartWorkItem = nil
            teardownEngine()
        case .ended:
            isInterrupted = false
            // shouldResume が無くても通話中なので復帰を試みる
            // （失敗したらリトライして、駄目なら UI へ知らせる）。
            scheduleRestart(delay: 0.1)
        @unknown default:
            break
        }
    }

    private func handleRouteChange(_ notification: Notification) {
        guard wantsRunning, !isInterrupted,
            let rawReason = notification.userInfo?[AVAudioSessionRouteChangeReasonKey] as? UInt,
            let reason = AVAudioSession.RouteChangeReason(rawValue: rawReason)
        else { return }
        switch reason {
        case .newDeviceAvailable, .oldDeviceUnavailable, .routeConfigurationChange, .unknown:
            // 入力フォーマットが変わり得るので作り直す。
            scheduleRestart(delay: 0.3)
        case .categoryChange, .override, .wakeFromSleep, .noSuitableRouteForCategory:
            // 自分の setCategory 等で起きるもの・経路が無い間は触らない
            // （経路が戻れば newDeviceAvailable が来る）。
            break
        @unknown default:
            break
        }
    }

    /// 少し待ってから再起動する（通知の連発を1回にまとめる）。
    private func scheduleRestart(delay: TimeInterval, attempt: Int = 0) {
        guard wantsRunning, !isInterrupted, !isStarting else { return }
        restartWorkItem?.cancel()
        let workItem = DispatchWorkItem { [weak self] in
            self?.performRestart(attempt: attempt)
        }
        restartWorkItem = workItem
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: workItem)
    }

    private func performRestart(attempt: Int) {
        guard wantsRunning, !isInterrupted else { return }
        teardownEngine()
        do {
            try startEngine()
        } catch {
            if attempt < Self.maxRestartAttempts {
                scheduleRestart(delay: 1.0, attempt: attempt + 1)
            } else {
                onRecoveryFailed?(error)
            }
        }
    }

    // MARK: - PCM 変換と再生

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
        guard isRunning else { return }
        // 構成変更等でシステムがエンジンを止めた直後は、通知処理前でも
        // ここに来ることがある。停止中の player.play() は例外になるので
        // 触らず、再起動に任せる。
        guard engine.isRunning else {
            scheduleRestart(delay: 0.3)
            return
        }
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
        // 再生が追いつかず溜まったら、古い分を捨てて今の声から再開する
        // （遅延が際限なく伸びるのを防ぐ）。
        if pendingPlaybackFrames + pcm.count > Self.maxPendingPlaybackFrames {
            player.stop()
            pendingPlaybackFrames = 0
            playbackGeneration += 1
        }
        if !player.isPlaying {
            player.play()
        }
        let frames = pcm.count
        let generation = playbackGeneration
        pendingPlaybackFrames += frames
        player.scheduleBuffer(buffer, completionCallbackType: .dataPlayedBack) {
            [weak self] _ in
            DispatchQueue.main.async {
                guard let self, self.playbackGeneration == generation else { return }
                self.pendingPlaybackFrames = max(0, self.pendingPlaybackFrames - frames)
            }
        }
    }
}
