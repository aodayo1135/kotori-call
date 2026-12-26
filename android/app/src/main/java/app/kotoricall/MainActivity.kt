package app.kotoricall

import android.Manifest
import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.BroadcastReceiver
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.content.res.ColorStateList
import android.graphics.Bitmap
import android.graphics.Color
import android.media.AudioAttributes
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioRecord
import android.media.AudioTrack
import android.media.MediaRecorder
import android.media.projection.MediaProjectionManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.text.InputType
import android.util.TypedValue
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.EditText
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import java.net.Inet4Address
import java.net.NetworkInterface
import java.nio.ByteBuffer
import java.util.concurrent.atomic.AtomicInteger
import kotlin.math.max

/**
 * 最小限のKotlinシェル。Composeは使わず素のViewで軽く保つ。
 * 役割は「権限リクエスト」「マイク/スピーカー」「MediaProjection同意」と
 * 相手画面・ステータスの表示だけ。通話そのものは Rust コア (NativeBridge) が担当。
 *
 * Android 9 (API 28) で使えるAPIのみ使用（AudioRecord/AudioTrack の Builder は API 23+）。
 */
class MainActivity : Activity() {
    private lateinit var status: TextView
    private lateinit var serverInput: EditText
    private lateinit var roomInput: EditText
    private lateinit var nameInput: EditText
    private lateinit var createButton: Button
    private lateinit var roomCodeLabel: TextView
    private lateinit var copyButton: Button
    private lateinit var pasteInviteButton: Button
    private lateinit var joinButton: Button
    private lateinit var leaveButton: Button
    private lateinit var muteButton: Button
    private lateinit var speakerButton: Button
    private lateinit var shareButton: Button
    private lateinit var remoteView: ImageView
    private lateinit var tailscaleLabel: TextView
    private lateinit var tailscaleButton: Button
    /** 権限エラー等のローカル案内。statusは定期更新で上書きされるので分ける。 */
    private lateinit var localMessage: TextView

    private var nativeOk = false
    private var nativeError: String? = null
    @Volatile private var joined = false
    @Volatile private var joining = false
    /** 退出処理中。完了前に再入室すると古い退出が新しい通話を殺すため止める。 */
    @Volatile private var leaving = false
    /** マイク権限待ちの「部屋を作る」か（許可後に生成コードで入室する）。 */
    private var pendingCreate = false
    /** 通知権限は1回の起動で1度だけ聞く（拒否後に毎回聞き直さない）。 */
    private var notificationPermissionAsked = false
    @Volatile private var muted = false
    /**
     * 音声出力先。true=スピーカー、false=イヤホン系（Bluetooth/有線）。
     * 通話開始時はイヤホンが繋がっていればそちら、無ければスピーカー。
     * 通話中の接続/切断にも追従する（audioDeviceCallback）。
     */
    @Volatile private var speakerOn = true
    /** 音声スレッドが動いている間だけ経路切替を適用する。 */
    @Volatile private var audioActive = false
    /** Bluetooth許可待ちで保留中の経路切替（許可後に適用する）。 */
    private var pendingBluetoothRoute = false
    /** SCOが一度接続できたか（接続前のDISCONNECTED通知で誤って戻さない）。 */
    @Volatile private var scoWasConnected = false
    /** 表示用キャッシュ（定期UI更新でデバイス列挙を繰り返さない）。 */
    @Volatile private var cachedHasBluetooth = false
    @Volatile private var cachedHasWired = false
    /**
     * 音声スレッドの世代番号。開始のたびに新しい世代を発行し、停止で
     * 世代を進めて古いスレッドを無効化する。退出→すぐ再入室しても
     * 古いマイク/再生スレッドが新しい通話へ混ざらない（読み取りで
     * ブロック中の古いスレッドも、戻った時点で世代不一致で捨てる）。
     */
    private val audioGeneration = AtomicInteger(0)
    private var micThread: Thread? = null
    private var playbackThread: Thread? = null
    /** 画面共有の同意画面を表示中（連打で同意画面を重ねない）。 */
    private var shareConsentPending = false
    /** 共有停止を要求済みで、サービス側の停止完了を待っている。 */
    private var shareStopPending = false
    /** 共有開始の見張り期限（uptimeMillis）。過ぎても始まらなければ失敗扱い。 */
    private var shareStartDeadlineMs = 0L
    private var remoteBitmap: Bitmap? = null

    private val uiHandler = Handler(Looper.getMainLooper())

    /**
     * 通話中のイヤホン接続/切断に追従する。繋がったらイヤホンへ、
     * 外れたらスピーカーへ自動で切り替える（手動切替はボタンで上書き可）。
     * コールバックはメインスレッドで受ける。
     */
    private val audioDeviceCallback = object : AudioDeviceCallback() {
        override fun onAudioDevicesAdded(addedDevices: Array<out AudioDeviceInfo>) {
            if (!audioActive) return
            if (addedDevices.any { isHeadsetType(it.type) }) {
                speakerOn = false
                applyAudioRoute()
                toast("イヤホンに切り替えました")
                updateButtons()
            }
        }

        override fun onAudioDevicesRemoved(removedDevices: Array<out AudioDeviceInfo>) {
            if (!audioActive) return
            if (removedDevices.any { isHeadsetType(it.type) } && !hasHeadsetDevice()) {
                speakerOn = true
                applyAudioRoute()
                toast("スピーカーに切り替えました")
                updateButtons()
            }
        }
    }

    /**
     * Bluetooth SCO（通話用リンク）の状態変化を受ける。
     * 接続に失敗/切断したらスピーカーへ戻して無音のままにしない。
     */
    private val scoReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            if (!audioActive) return
            val state = intent?.getIntExtra(
                AudioManager.EXTRA_SCO_AUDIO_STATE,
                AudioManager.SCO_AUDIO_STATE_ERROR
            ) ?: return
            if (state == AudioManager.SCO_AUDIO_STATE_CONNECTED) {
                scoWasConnected = true
            }
            if ((state == AudioManager.SCO_AUDIO_STATE_ERROR ||
                    (state == AudioManager.SCO_AUDIO_STATE_DISCONNECTED &&
                        scoWasConnected)) &&
                !speakerOn && hasBluetoothScoDevice()
            ) {
                scoWasConnected = false
                // SCOが落ちたのにイヤホン表示のままだと聞こえない。
                // 一度スピーカーへ逃がし、ボタンで再試行できるようにする。
                speakerOn = true
                applyAudioRoute()
                localMessage.text =
                    "⚠ Bluetoothイヤホンに接続できませんでした。スピーカーで再生します"
                updateButtons()
            } else {
                updateButtons()
            }
        }
    }

    /** ステータスと相手画面を定期更新する（約20fps）。 */
    private val uiTick = object : Runnable {
        override fun run() {
            refreshUi()
            uiHandler.postDelayed(this, UI_TICK_MS)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        nativeOk = try {
            NativeBridge.version()
            true
        } catch (e: Throwable) {
            // .so 未同梱/読込失敗。原因が見えるようエラーも表示する
            nativeError = e.message ?: e.javaClass.simpleName
            false
        }

        // Kotori本体に寄せた配色: 生成りの背景、墨の文字、葉っぱの緑
        val ink = Color.rgb(46, 42, 38)
        val muted = Color.rgb(122, 114, 104)
        val leaf = Color.rgb(95, 122, 94)
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(48, 48, 48, 48)
            setBackgroundColor(Color.rgb(250, 246, 238))
        }
        root.addView(TextView(this).apply {
            text = "🐦 Kotori Call v1.0.0-beta.1"
            textSize = 26f
            setTextColor(leaf)
        })
        root.addView(TextView(this).apply {
            text = "軽くて、静かな、みんなの巣。Kotoriの通話用だよ"
            textSize = 14f
            setTextColor(muted)
        })
        root.addView(TextView(this).apply {
            text = "ここは、あなたの巣。友達と軽く話そう"
            textSize = 13f
            setTextColor(Color.rgb(166, 124, 82))
        })
        serverInput = EditText(this).apply {
            // 既定はログイン不要モード（公開ブローカー）。友達は招待文を貼るだけ。
            setText(PUBLIC_SIGNALING_URL)
            hint = "サーバーURL（既定はログイン不要モード）"
            inputType = InputType.TYPE_TEXT_VARIATION_URI
            setSingleLine(true)
        }
        roomInput = EditText(this).apply {
            hint = "ルームコード"
            setSingleLine(true)
        }
        nameInput = EditText(this).apply {
            hint = "表示名"
            setSingleLine(true)
        }
        pasteInviteButton = Button(this).apply {
            text = "招待文を貼り付け（サーバーとコードを自動入力）"
            setOnClickListener { onPasteInviteClicked() }
        }
        root.addView(pasteInviteButton)
        root.addView(serverInput)
        root.addView(roomInput)
        root.addView(nameInput)

        createButton = Button(this).apply {
            text = "🐦 部屋を作る"
            textSize = 18f
            backgroundTintList = ColorStateList.valueOf(leaf)
            setTextColor(Color.WHITE)
            setOnClickListener { onCreateClicked() }
        }
        roomCodeLabel = TextView(this).apply {
            text = ""
            textSize = 32f
            setTextColor(ink)
            // 20文字コードが幅から溢れないよう1行のまま自動縮小する
            // (API 26+、minSdk 28)。幅が確定していないと縮小が効かない
            // ので MATCH_PARENT にする。
            setSingleLine(true)
            ellipsize = null
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            )
            setAutoSizeTextTypeUniformWithConfiguration(
                12, 32, 1, TypedValue.COMPLEX_UNIT_SP
            )
        }
        copyButton = Button(this).apply {
            text = "招待文をコピー"
            setOnClickListener { onCopyClicked() }
        }
        joinButton = Button(this).apply {
            text = "部屋に入る"
            setOnClickListener { onJoinClicked() }
        }
        leaveButton = Button(this).apply {
            text = "退出"
            setOnClickListener { onLeaveClicked() }
        }
        muteButton = Button(this).apply {
            text = "ミュート"
            setOnClickListener { onMuteClicked() }
        }
        speakerButton = Button(this).apply {
            text = "🔊 出力: スピーカー"
            setOnClickListener { onSpeakerClicked() }
        }
        shareButton = Button(this).apply {
            text = "画面を共有"
            setOnClickListener { onShareClicked() }
        }
        root.addView(createButton)
        root.addView(roomCodeLabel)
        root.addView(copyButton)
        root.addView(joinButton)
        root.addView(leaveButton)
        root.addView(muteButton)
        root.addView(speakerButton)
        root.addView(shareButton)
        // 署名が変わった版は上書きできないことがある。その時の案内を
        // インストール画面で困らないよう先に小さく出しておく。
        root.addView(TextView(this).apply {
            text = "更新で「インストールできません」なら、旧版を一度アンインストールしてから入れてね"
            textSize = 12f
            setTextColor(muted)
        })

        status = TextView(this).apply {
            text = if (nativeOk) {
                "未接続（ログイン不要モードが既定だよ）"
            } else {
                "未接続（ネイティブライブラリ読込失敗: ${nativeError ?: "不明"}）"
            }
        }
        root.addView(status)
        localMessage = TextView(this).apply {
            textSize = 13f
            setTextColor(Color.rgb(166, 124, 82))
        }
        root.addView(localMessage)

        // 予備方式（Tailscale）は普段の導線から外し、折りたたんで小さく置く。
        // 既定はログイン不要モードで「部屋を作る」一択。
        tailscaleLabel = TextView(this).apply {
            textSize = 13f
            setTextColor(muted)
            visibility = View.GONE
        }
        tailscaleButton = Button(this).apply {
            text = "Tailscaleをインストール（任意）"
            visibility = View.GONE
            setOnClickListener { openTailscaleInstall() }
        }
        val fallbackToggle = Button(this).apply {
            text = "予備の接続方法（通常は使わない）"
            setOnClickListener {
                val show = tailscaleLabel.visibility != View.VISIBLE
                tailscaleLabel.visibility = if (show) View.VISIBLE else View.GONE
                tailscaleButton.visibility =
                    if (show && tailscaleIp() == null) View.VISIBLE else View.GONE
            }
        }
        root.addView(fallbackToggle)
        root.addView(tailscaleLabel)
        root.addView(tailscaleButton)
        refreshTailscaleUi()

        remoteView = ImageView(this).apply {
            scaleType = ImageView.ScaleType.FIT_CENTER
            adjustViewBounds = true
            contentDescription = "相手の画面"
            // ScrollView 内では weight が効かないので固定高さ（240dp）。
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                (240f * resources.displayMetrics.density).toInt()
            )
        }
        root.addView(remoteView)
        // 部品が増えて画面に収まらない端末でも下部まで見えるよう
        // 全体をスクロール可能にする。
        val scrollView = ScrollView(this).apply {
            isFillViewport = true
            setBackgroundColor(Color.rgb(250, 246, 238))
            addView(
                root,
                ViewGroup.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT
                )
            )
        }
        setContentView(scrollView)
        // 通話中のイヤホン接続/切断とBluetooth SCO状態に追従する。
        val audioManager = getSystemService(AudioManager::class.java)
        audioManager.registerAudioDeviceCallback(audioDeviceCallback, uiHandler)
        registerReceiver(
            scoReceiver,
            IntentFilter(AudioManager.ACTION_SCO_AUDIO_STATE_UPDATED)
        )
        updateButtons()
    }

    override fun onResume() {
        super.onResume()
        // Playストア／Tailscaleから戻ってきた時に接続状態へ追従する
        if (::tailscaleLabel.isInitialized && ::tailscaleButton.isInitialized) {
            refreshTailscaleUi()
        }
        uiHandler.removeCallbacks(uiTick)
        uiHandler.post(uiTick)
    }

    override fun onPause() {
        uiHandler.removeCallbacks(uiTick)
        super.onPause()
    }

    override fun onDestroy() {
        uiHandler.removeCallbacks(uiTick)
        try {
            getSystemService(AudioManager::class.java)
                .unregisterAudioDeviceCallback(audioDeviceCallback)
        } catch (e: Exception) {
            // 登録されていないだけ
        }
        try {
            unregisterReceiver(scoReceiver)
        } catch (e: Exception) {
            // 登録されていないだけ
        }
        if (isFinishing) {
            stopAudioThreads()
            // 音声のみでも前面サービスが動いているので必ず止める。
            CallService.stopCall(this)
            if (nativeOk && (joined || joining)) {
                Thread { NativeBridge.leaveRoom() }.start()
            }
            joined = false
            joining = false
        }
        super.onDestroy()
    }

    // ---- UI更新 ----

    private fun refreshUi() {
        if (!nativeOk) return
        // サーバー側で切断されたら、入室中表示・ボタン・マイクを未接続へ戻す。
        // 戻さないと「退出」を押すまで再入室できないまま固まる。
        if (joined && !joining && !leaving && !NativeBridge.isJoined()) {
            joined = false
            muted = false
            stopAudioThreads()
            CallService.stopCall(this)
            shareStopPending = false
            roomCodeLabel.text = ""
            remoteView.setImageBitmap(null)
            remoteBitmap = null
            toast("切断されました")
        }
        // 前面サービス／画面共有の開始失敗はサービス側からここで拾って表示する。
        CallService.consumeError()?.let { message ->
            localMessage.text = message
            toast("うまくいきませんでした")
        }
        // 共有停止が完了したら連打防止を解除する。
        if (shareStopPending && !CallService.isSharing && !CallService.isShareStarting) {
            shareStopPending = false
        }
        // 共有開始が長時間返らなければ失敗として表示し、ボタンを戻す。
        if (CallService.isShareStarting && !CallService.isSharing &&
            shareStartDeadlineMs > 0L &&
            SystemClock.uptimeMillis() > shareStartDeadlineMs
        ) {
            shareStartDeadlineMs = 0L
            CallService.resetShareStarting()
            localMessage.text = "⚠ 画面共有を開始できませんでした。もう一度「画面を共有」を押してね"
            toast("画面共有を開始できませんでした")
        }
        if (CallService.isSharing) {
            shareStartDeadlineMs = 0L
        }
        // ルームコード入力で招待コピーの有効/無効が追従するよう毎回更新する
        updateButtons()
        status.text = NativeBridge.statusText()

        val frame = NativeBridge.pollVideoFrame() ?: return
        val width = NativeBridge.videoWidth()
        val height = NativeBridge.videoHeight()
        if (width <= 0 || height <= 0 || frame.size < width * height * 4) return
        var bitmap = remoteBitmap
        if (bitmap == null || bitmap.width != width || bitmap.height != height) {
            bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
            remoteBitmap = bitmap
            remoteView.setImageBitmap(bitmap)
        }
        // ARGB_8888 のメモリ配置は R,G,B,A なので RGBA をそのまま流し込める
        bitmap.copyPixelsFromBuffer(ByteBuffer.wrap(frame))
        remoteView.invalidate()
    }

    private fun updateButtons() {
        createButton.isEnabled = nativeOk && !joined && !joining && !leaving
        // 招待コピーは入室中（部屋を作った直後）にも使うので無効化しない。
        copyButton.isEnabled = normalizeRoomCode(roomInput.text.toString()).length >= 4
        joinButton.isEnabled = nativeOk && !joined && !joining && !leaving
        leaveButton.isEnabled = nativeOk && joined && !leaving
        muteButton.isEnabled = nativeOk && joined && !leaving
        muteButton.text = if (muted) "ミュート解除" else "ミュート"
        speakerButton.isEnabled = nativeOk && joined && !leaving
        speakerButton.text = "🔊 出力: ${audioRouteLabel()}（タップで切替）"
        // 共有は同意画面表示中・開始中・停止中は連打できないようにする。
        // 共有状態はサービス側が正（システムUIから止められた場合に追従する）。
        shareButton.isEnabled = nativeOk && joined && !leaving &&
            !shareConsentPending && !CallService.isShareStarting && !shareStopPending
        shareButton.text = when {
            CallService.isShareStarting -> "共有を開始中…"
            shareStopPending -> "共有を止めています…"
            CallService.isSharing -> "画面共有を止める"
            else -> "画面を共有"
        }
        // 入室中（接続中含む）は接続先を変えられないよう入力欄と貼り付けを止める。
        val inputsEnabled = !joined && !joining && !leaving
        serverInput.isEnabled = inputsEnabled
        roomInput.isEnabled = inputsEnabled
        nameInput.isEnabled = inputsEnabled
        pasteInviteButton.isEnabled = inputsEnabled
    }

    private fun toast(message: String) {
        Toast.makeText(this, message, Toast.LENGTH_SHORT).show()
    }

    // ---- 入室 / 退出 ----

    /**
     * 通話に必要な実行時権限が揃っているか確認し、足りなければまとめて
     * リクエストする。マイクに加え、Android 13+ では通話中通知のための
     * POST_NOTIFICATIONS もここで聞く（通知が拒否されても通話自体は続ける）。
     * 揃っていれば true（そのまま進んでよい）、リクエストしたら false。
     */
    private fun ensureCallPermissions(): Boolean {
        val missing = mutableListOf<String>()
        if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            missing.add(Manifest.permission.RECORD_AUDIO)
        }
        // POST_NOTIFICATIONS は Android 13 (API 33) 以降の実行時権限。
        // 定数はコンパイル時に埋め込まれるので古い端末でも参照は安全で、
        // 実際にリクエストするのは API 33+ の分岐内だけ。
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            !notificationPermissionAsked &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            missing.add(Manifest.permission.POST_NOTIFICATIONS)
            notificationPermissionAsked = true
        }
        if (missing.isEmpty()) return true
        requestPermissions(missing.toTypedArray(), REQ_CALL_PERMISSIONS)
        return false
    }

    /** 部屋を作る: 秘密コードを生成し、ログイン不要モードでそのまま入室する。 */
    private fun onCreateClicked() {
        serverInput.setText(PUBLIC_SIGNALING_URL)
        if (!ensureCallPermissions()) {
            pendingCreate = true
            return
        }
        createRoom()
    }

    private fun createRoom() {
        if (!nativeOk || joined || joining || leaving) return
        val code = NativeBridge.generateRoomCode()
        roomInput.setText(code)
        roomCodeLabel.text = code
        // 招待文のコピーと「コピーしました」表示は入室成功後にする。
        // 先にコピー済みに見せると、入室失敗時に使えない招待を送ってしまう。
        joinRoom(createdRoom = true)
    }

    private fun onCopyClicked() {
        copyInvite()
        toast("招待文をコピーしました")
    }

    /** ルームコードの正規化: 小文字→大文字、ハイフンと空白を取り除く。 */
    private fun normalizeRoomCode(raw: String): String =
        raw.filter { !it.isWhitespace() && it != '-' }.uppercase()

    /**
     * 招待文からルームコードを取り出す。
     * 数字を1つも含まない20文字コードや、小文字・ハイフン区切りの
     * コードでも読めるようにする（生成側の文字集合では数字なしもありうる）。
     */
    private fun extractRoomCode(text: String): String? {
        val codePattern = Regex("[A-Za-z0-9]+(?:-[A-Za-z0-9]+)*")
        // 「ルームコード: XXXX」のラベル付きを最優先する。
        val labeled = Regex("ルームコード\\s*[:：]?\\s*([A-Za-z0-9]+(?:-[A-Za-z0-9]+)*)")
            .find(text)?.groupValues?.getOrNull(1)
        if (labeled != null) {
            val normalized = normalizeRoomCode(labeled)
            if (normalized.length in 4..32) return normalized
        }
        // ラベルが無ければ候補を採点する。20文字コードを最優先し、
        // 数字なしの短い英単語（Call 等）は誤検出を避けて拾わない。
        var best: String? = null
        var bestScore = -1
        for (match in codePattern.findAll(text)) {
            val raw = match.value
            val normalized = normalizeRoomCode(raw)
            if (normalized.length !in 4..32) continue
            if (normalized == "KOTORI" || normalized == "CALL") continue
            val hasDigit = normalized.any { it.isDigit() }
            val hasLetter = normalized.any { it.isLetter() }
            val hyphenated = raw.contains('-')
            if (!hasDigit && normalized.length < 12 && !hyphenated) continue
            var score = normalized.length
            if (normalized.length == 20) score += 1000
            if (hasDigit && hasLetter) score += 100
            if (hyphenated) score += 50
            if (score > bestScore) {
                bestScore = score
                best = normalized
            }
        }
        return best
    }

    /** クリップボードの招待文からサーバーURLとルームコードを読み取る。 */
    private fun onPasteInviteClicked() {
        if (joined || joining || leaving) return
        val clipboard = getSystemService(CLIPBOARD_SERVICE) as ClipboardManager
        val text = clipboard.primaryClip?.getItemAt(0)?.coerceToText(this)?.toString() ?: ""
        val server = Regex("(?:wss?|mqtts?)://[^\\s、。]+").find(text)?.value
            ?.trimEnd('。', '、', ',', '.', '）', ')', '】', '」', '"', '\'')
        val rest = if (server != null) text.replace(server, " ") else text
        val code = extractRoomCode(rest)
        if (code != null) {
            if (server != null) {
                serverInput.setText(server)
            }
            roomInput.setText(code)
            toast("招待を読み取りました。「部屋に入る」を押してね")
        } else {
            toast("招待文からコードを読み取れませんでした")
        }
        updateButtons()
    }

    private fun copyInvite() {
        val code = normalizeRoomCode(roomInput.text.toString())
        if (code.isEmpty()) return
        val serverUrl = serverInput.text.toString().trim()
        val invite = "Kotori Callで話そう🐦 サーバー: $serverUrl ルームコード: $code"
        val clipboard = getSystemService(ClipboardManager::class.java)
        clipboard.setPrimaryClip(ClipData.newPlainText("Kotori Call 招待", invite))
    }

    private fun onJoinClicked() {
        if (serverInput.text.toString().trim().isEmpty()) {
            toast("サーバーURLを入力してください")
            return
        }
        if (roomInput.text.toString().trim().isEmpty()) {
            toast("ルームコードを入力してください")
            return
        }
        if (!ensureCallPermissions()) {
            pendingCreate = false
            return
        }
        joinRoom()
    }

    private fun joinRoom(createdRoom: Boolean = false) {
        if (!nativeOk || joined || joining || leaving) return
        val serverUrl = serverInput.text.toString().trim()
        val roomCode = normalizeRoomCode(roomInput.text.toString())
        roomInput.setText(roomCode)
        val displayName = nameInput.text.toString().trim().ifEmpty { "ゲスト" }
        joining = true
        updateButtons()
        // 音声のみ通話でも前面サービス（microphone）を入室時から開始する。
        // 接続待ちの間に画面を閉じられてもプロセスとマイクを守るため、
        // 接続完了を待たず、まだ前面にいる今のうちに開始する。
        if (!CallService.startCall(this)) {
            localMessage.text = CallService.consumeError()
                ?: "⚠ 通話中の前面サービスを開始できませんでした。画面を閉じると音声が切れる場合があります"
        }
        // joinRoom は接続完了までブロックするので別スレッドで呼ぶ
        Thread {
            val ok = NativeBridge.joinRoom(serverUrl, roomCode, displayName)
            runOnUiThread {
                joining = false
                if (isFinishing || isDestroyed) {
                    // 接続中に画面が閉じられたら、通話も前面サービスも残さない。
                    joined = false
                    CallService.stopCall(this)
                    if (ok) {
                        Thread { NativeBridge.leaveRoom() }.start()
                    }
                    return@runOnUiThread
                }
                joined = ok
                if (ok) {
                    // 前面サービスの開始失敗警告は入室成功で消さない。
                    if (!localMessage.text.contains("前面サービス")) {
                        localMessage.text = ""
                    }
                    roomCodeLabel.text = roomCode
                    muted = false
                    NativeBridge.setMuted(false)
                    startAudioThreads()
                    if (createdRoom) {
                        // 入室できてから初めて招待文をコピー済みにする。
                        copyInvite()
                        toast("招待文をコピーしました。友達に送ってね（ログイン不要）")
                    }
                } else {
                    CallService.stopCall(this)
                    if (createdRoom) {
                        // 部屋を作れなかったのに「招待コピー済み」に見せない。
                        roomCodeLabel.text = ""
                        localMessage.text =
                            "⚠ 部屋を作れませんでした。招待文はコピーしていません。もう一度「部屋を作る」を押してね"
                    } else {
                        localMessage.text = "⚠ 接続できませんでした。招待文と回線を確認してもう一度試してね"
                    }
                    toast("接続できませんでした")
                }
                updateButtons()
            }
        }.start()
    }

    private fun onLeaveClicked() {
        if (!joined || leaving) return
        joined = false
        leaving = true
        muted = false
        stopAudioThreads()
        // 退出で前面サービスも止める（共有中でも一緒に止まる）。
        CallService.stopCall(this)
        shareStopPending = false
        shareStartDeadlineMs = 0L
        roomCodeLabel.text = ""
        remoteView.setImageBitmap(null)
        remoteBitmap = null
        updateButtons()
        // 退出完了まで再入室を止める（先に再入室すると、遅れて終わる
        // 退出処理が新しい通話を切ってしまう）
        Thread {
            NativeBridge.leaveRoom()
            runOnUiThread {
                leaving = false
                updateButtons()
            }
        }.start()
    }

    private fun onMuteClicked() {
        muted = !muted
        NativeBridge.setMuted(muted)
        updateButtons()
    }

    // ---- 画面共有 ----

    private fun onShareClicked() {
        // 同意画面表示中・開始中・停止中の連打は受け付けない。
        if (shareConsentPending || CallService.isShareStarting || shareStopPending) return
        if (CallService.isSharing) {
            shareStopPending = true
            updateButtons()
            if (!CallService.stopShare(this)) {
                shareStopPending = false
                localMessage.text = CallService.consumeError()
                    ?: "⚠ 画面共有を止められませんでした。もう一度押してね"
                updateButtons()
            }
            return
        }
        if (!joined || leaving) return
        shareConsentPending = true
        updateButtons()
        val manager = getSystemService(MediaProjectionManager::class.java)
        @Suppress("DEPRECATION")
        startActivityForResult(manager.createScreenCaptureIntent(), REQ_CAPTURE)
    }

    @Deprecated("最小シェルのため旧APIを使用")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != REQ_CAPTURE) return
        shareConsentPending = false
        if (resultCode == RESULT_OK && data != null && joined && !leaving) {
            // 同意結果は前面サービスへ渡し、サービス側で VirtualDisplay を作る。
            // 開始失敗はサービス側から consumeError 経由で UI に出る。
            shareStartDeadlineMs = SystemClock.uptimeMillis() + SHARE_START_TIMEOUT_MS
            if (!CallService.startShare(this, resultCode, data)) {
                shareStartDeadlineMs = 0L
                localMessage.text = CallService.consumeError()
                    ?: "⚠ 画面共有を開始できませんでした。もう一度「画面を共有」を押してね"
                toast("画面共有を開始できませんでした")
            }
        } else if (resultCode == RESULT_OK) {
            // 同意画面の間に退出していたら共有は始めない。
            localMessage.text = "⚠ 退出したため画面共有は開始しませんでした"
        } else {
            localMessage.text = "⚠ 画面共有が許可されませんでした。共有するには同意画面で「今すぐ開始」を選んでね"
            toast("画面共有が許可されませんでした")
        }
        updateButtons()
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == REQ_BLUETOOTH_PERMISSION) {
            val granted = Build.VERSION.SDK_INT < Build.VERSION_CODES.S ||
                checkSelfPermission(Manifest.permission.BLUETOOTH_CONNECT) ==
                PackageManager.PERMISSION_GRANTED
            if (granted && pendingBluetoothRoute && audioActive) {
                applyAudioRoute()
            } else if (!granted) {
                speakerOn = true
                if (audioActive) applyAudioRoute()
                localMessage.text =
                    "⚠ Bluetoothの許可がないためスピーカーで再生します。" +
                        "設定 > アプリ > Kotori Call > 権限 で許可するとイヤホンが使えます"
            }
            pendingBluetoothRoute = false
            updateButtons()
            return
        }
        if (requestCode == REQ_CALL_PERMISSIONS) {
            // grantResults の並びに依存せず、現在の許可状態で判定する。
            val micGranted = checkSelfPermission(Manifest.permission.RECORD_AUDIO) ==
                PackageManager.PERMISSION_GRANTED
            val create = pendingCreate
            pendingCreate = false
            if (micGranted) {
                // 通知だけ拒否されても通話は始める（通知が出ない旨だけ伝える）。
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
                    checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) !=
                    PackageManager.PERMISSION_GRANTED
                ) {
                    toast("通知が許可されていないため、通話中の通知は表示されません")
                }
                if (create) {
                    createRoom()
                } else {
                    joinRoom()
                }
            } else {
                localMessage.text =
                    "⚠ マイクの許可がないと声が届きません。設定 > アプリ > Kotori Call > 権限 > マイク を許可して、もう一度押してね"
                toast("マイク権限が必要です")
            }
        }
    }

    // ---- マイク / スピーカー ----

    private fun startAudioThreads() {
        // 新しい世代を発行する。古い世代のスレッドは次に目覚めた時点で
        // 世代不一致となり、何も送らずに終わる（二重送信・二重再生防止）。
        val generation = audioGeneration.incrementAndGet()
        audioActive = true
        scoWasConnected = false
        // イヤホンが繋がっていればそちら、無ければスピーカーから始める。
        // MODE_IN_COMMUNICATION の既定（受話口寄り）に任せると
        // タブレットでも小さく聞こえることがあるため明示する。
        speakerOn = !hasHeadsetDevice()
        applyAudioRoute()
        micThread = Thread({ micLoop(generation) }, "kotori-mic").apply { start() }
        playbackThread = Thread({ playbackLoop(generation) }, "kotori-playback").apply { start() }
        updateButtons()
    }

    private fun stopAudioThreads() {
        // 世代を進めて既存スレッドを無効化する（参照を切るだけでは
        // ブロック中の古いスレッドが生き残って二重化しうる）。
        audioGeneration.incrementAndGet()
        micThread = null
        playbackThread = null
        // 先に無効化してから経路を戻す（SCO切断通知で誤動作しないため）。
        audioActive = false
        pendingBluetoothRoute = false
        scoWasConnected = false
        val audioManager = getSystemService(AudioManager::class.java)
        try {
            @Suppress("DEPRECATION")
            audioManager.stopBluetoothSco()
            @Suppress("DEPRECATION")
            audioManager.isBluetoothScoOn = false
            @Suppress("DEPRECATION")
            audioManager.isSpeakerphoneOn = false
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                audioManager.clearCommunicationDevice()
            }
        } catch (e: Exception) {
            // 経路が既に戻っている場合など。モードだけは下で戻す。
        }
        if (audioManager.mode == AudioManager.MODE_IN_COMMUNICATION) {
            audioManager.mode = AudioManager.MODE_NORMAL
        }
    }

    // ---- 音声出力先（スピーカー / Bluetooth / 有線）----

    private fun onSpeakerClicked() {
        if (!joined || leaving) return
        speakerOn = !speakerOn
        applyAudioRoute()
        updateButtons()
    }

    /** 現在の出力先表示。実際のデバイス有無と合わせて出す。 */
    private fun audioRouteLabel(): String = when {
        speakerOn -> "スピーカー"
        cachedHasBluetooth -> "Bluetoothイヤホン"
        cachedHasWired -> "有線イヤホン"
        else -> "イヤホン（未接続）"
    }

    private fun isHeadsetType(type: Int): Boolean =
        type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO ||
            type == AudioDeviceInfo.TYPE_WIRED_HEADSET ||
            type == AudioDeviceInfo.TYPE_WIRED_HEADPHONES ||
            type == AudioDeviceInfo.TYPE_USB_HEADSET ||
            // TYPE_BLE_HEADSET は API 31+ の定数（値の比較だけなら旧端末でも安全）
            type == AudioDeviceInfo.TYPE_BLE_HEADSET

    private fun outputDevices(): Array<AudioDeviceInfo> = try {
        getSystemService(AudioManager::class.java)
            .getDevices(AudioManager.GET_DEVICES_OUTPUTS)
    } catch (e: Exception) {
        emptyArray()
    }

    private fun hasHeadsetDevice(): Boolean =
        outputDevices().any { isHeadsetType(it.type) }

    private fun hasBluetoothScoDevice(): Boolean = outputDevices().any {
        it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO ||
            it.type == AudioDeviceInfo.TYPE_BLE_HEADSET
    }

    private fun hasWiredHeadsetDevice(): Boolean = outputDevices().any {
        it.type == AudioDeviceInfo.TYPE_WIRED_HEADSET ||
            it.type == AudioDeviceInfo.TYPE_WIRED_HEADPHONES ||
            it.type == AudioDeviceInfo.TYPE_USB_HEADSET
    }

    /**
     * speakerOn に合わせて AudioManager の経路を切り替える。
     * Android 12+ は setCommunicationDevice、Android 9〜11 は
     * isSpeakerphoneOn + Bluetooth SCO の旧APIを使う。
     * Bluetooth利用に許可が要る端末では、ここで許可を求めて
     * 許可後に再適用する（それまではスピーカーのまま）。
     */
    private fun applyAudioRoute() {
        if (!audioActive) return
        val audioManager = getSystemService(AudioManager::class.java)
        audioManager.mode = AudioManager.MODE_IN_COMMUNICATION
        cachedHasBluetooth = hasBluetoothScoDevice()
        cachedHasWired = hasWiredHeadsetDevice()
        val wantBluetooth = !speakerOn && cachedHasBluetooth
        if (wantBluetooth &&
            Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
            checkSelfPermission(Manifest.permission.BLUETOOTH_CONNECT) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            pendingBluetoothRoute = true
            requestPermissions(
                arrayOf(Manifest.permission.BLUETOOTH_CONNECT),
                REQ_BLUETOOTH_PERMISSION
            )
            // 許可が下りるまでは聞こえる方（スピーカー）にしておく。
            @Suppress("DEPRECATION")
            audioManager.isSpeakerphoneOn = true
            return
        }
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                // API 31+: 通信デバイスを明示指定するのが正規の方法。
                val targetType = when {
                    speakerOn -> AudioDeviceInfo.TYPE_BUILTIN_SPEAKER
                    wantBluetooth -> null // Bluetooth系は実デバイスから選ぶ
                    hasWiredHeadsetDevice() -> null
                    else -> AudioDeviceInfo.TYPE_BUILTIN_SPEAKER
                }
                val device = audioManager.availableCommunicationDevices.firstOrNull {
                    if (targetType != null) {
                        it.type == targetType
                    } else if (wantBluetooth) {
                        it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO ||
                            it.type == AudioDeviceInfo.TYPE_BLE_HEADSET
                    } else {
                        it.type == AudioDeviceInfo.TYPE_WIRED_HEADSET ||
                            it.type == AudioDeviceInfo.TYPE_WIRED_HEADPHONES ||
                            it.type == AudioDeviceInfo.TYPE_USB_HEADSET
                    }
                }
                if (device != null) {
                    audioManager.setCommunicationDevice(device)
                } else {
                    audioManager.clearCommunicationDevice()
                }
                // 旧API側も合わせておく（機種差の吸収）。
                @Suppress("DEPRECATION")
                audioManager.isSpeakerphoneOn = speakerOn
                if (wantBluetooth) {
                    @Suppress("DEPRECATION")
                    audioManager.startBluetoothSco()
                    @Suppress("DEPRECATION")
                    audioManager.isBluetoothScoOn = true
                } else {
                    @Suppress("DEPRECATION")
                    audioManager.stopBluetoothSco()
                    @Suppress("DEPRECATION")
                    audioManager.isBluetoothScoOn = false
                }
            } else {
                // Android 9〜11: スピーカーフォンと SCO の組み合わせ。
                if (wantBluetooth) {
                    @Suppress("DEPRECATION")
                    audioManager.isSpeakerphoneOn = false
                    @Suppress("DEPRECATION")
                    audioManager.startBluetoothSco()
                    @Suppress("DEPRECATION")
                    audioManager.isBluetoothScoOn = true
                } else {
                    @Suppress("DEPRECATION")
                    audioManager.stopBluetoothSco()
                    @Suppress("DEPRECATION")
                    audioManager.isBluetoothScoOn = false
                    // 有線イヤホン選択時はスピーカーを切れば自動でそちらへ。
                    // イヤホンが無いのに speakerOn=false ならスピーカーへ逃がす。
                    @Suppress("DEPRECATION")
                    audioManager.isSpeakerphoneOn =
                        speakerOn || !hasWiredHeadsetDevice()
                }
            }
        } catch (e: Exception) {
            // 経路切替に失敗しても通話自体は続ける。聞こえる方へ戻す。
            try {
                @Suppress("DEPRECATION")
                audioManager.isSpeakerphoneOn = true
            } catch (e2: Exception) {
                // ここまで失敗したら表示だけ出す
            }
            speakerOn = true
            localMessage.text = "⚠ 音声の出力先を切り替えられませんでした。スピーカーで再生します"
        }
    }

    private fun isCurrentGeneration(generation: Int): Boolean =
        audioGeneration.get() == generation

    /** マイク 48kHz モノラル PCM16 を 20ms 単位で Rust へ送る。 */
    private fun micLoop(generation: Int) {
        val minBuffer = AudioRecord.getMinBufferSize(
            SAMPLE_RATE,
            AudioFormat.CHANNEL_IN_MONO,
            AudioFormat.ENCODING_PCM_16BIT
        )
        if (minBuffer <= 0) {
            if (isCurrentGeneration(generation)) {
                runOnUiThread { localMessage.text = "⚠ マイクを初期化できません。設定 > アプリ > Kotori Call > 権限 > マイク を確認してね"; toast("マイクを初期化できません") }
            }
            return
        }
        val recorder = try {
            AudioRecord.Builder()
                .setAudioSource(MediaRecorder.AudioSource.VOICE_COMMUNICATION)
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .setSampleRate(SAMPLE_RATE)
                        .setChannelMask(AudioFormat.CHANNEL_IN_MONO)
                        .build()
                )
                .setBufferSizeInBytes(max(minBuffer, FRAME_SAMPLES * 2 * 4))
                .build()
        } catch (e: Exception) {
            if (isCurrentGeneration(generation)) {
                runOnUiThread { localMessage.text = "⚠ マイクを初期化できません。設定 > アプリ > Kotori Call > 権限 > マイク を確認してね"; toast("マイクを初期化できません") }
            }
            return
        }
        if (recorder.state != AudioRecord.STATE_INITIALIZED) {
            recorder.release()
            if (isCurrentGeneration(generation)) {
                runOnUiThread { localMessage.text = "⚠ マイクを初期化できません（48kHz非対応の可能性）"; toast("マイクを初期化できません") }
            }
            return
        }
        try {
            recorder.startRecording()
            val buffer = ShortArray(FRAME_SAMPLES)
            while (isCurrentGeneration(generation)) {
                val read = recorder.read(buffer, 0, buffer.size, AudioRecord.READ_BLOCKING)
                // 読み取りで待っている間に退出・再入室していたら捨てる。
                if (!isCurrentGeneration(generation)) break
                if (read > 0 && !muted) {
                    NativeBridge.sendAudioPcm(
                        if (read == buffer.size) buffer else buffer.copyOf(read)
                    )
                } else if (read < 0) {
                    break
                }
            }
        } catch (e: Exception) {
            // 退出時の停止などで起きうる。ステータス表示側で状態は分かる
        } finally {
            try {
                recorder.stop()
            } catch (e: Exception) {
                // 既に止まっている場合
            }
            recorder.release()
        }
    }

    /** Rust から再生用PCMを取り出して 48kHz モノラルで鳴らす。 */
    private fun playbackLoop(generation: Int) {
        val minBuffer = AudioTrack.getMinBufferSize(
            SAMPLE_RATE,
            AudioFormat.CHANNEL_OUT_MONO,
            AudioFormat.ENCODING_PCM_16BIT
        )
        if (minBuffer <= 0) return
        val track = try {
            AudioTrack.Builder()
                .setAudioAttributes(
                    AudioAttributes.Builder()
                        .setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION)
                        .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
                        .build()
                )
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .setSampleRate(SAMPLE_RATE)
                        .setChannelMask(AudioFormat.CHANNEL_OUT_MONO)
                        .build()
                )
                .setBufferSizeInBytes(max(minBuffer, FRAME_SAMPLES * 2 * 4))
                .setTransferMode(AudioTrack.MODE_STREAM)
                .build()
        } catch (e: Exception) {
            return
        }
        if (track.state != AudioTrack.STATE_INITIALIZED) {
            track.release()
            return
        }
        try {
            track.play()
            while (isCurrentGeneration(generation)) {
                val pcm = NativeBridge.pollAudioPcm()
                if (pcm.isEmpty()) {
                    Thread.sleep(10)
                } else {
                    track.write(pcm, 0, pcm.size, AudioTrack.WRITE_BLOCKING)
                }
            }
        } catch (e: Exception) {
            // 退出時の停止などで起きうる
        } finally {
            try {
                track.stop()
            } catch (e: Exception) {
                // 既に止まっている場合
            }
            track.release()
        }
    }

    /** TailscaleのIP（100.64.0.0/10）が付いていれば返す。無ければnull。 */
    private fun tailscaleIp(): String? {
        return try {
            val interfaces = NetworkInterface.getNetworkInterfaces() ?: return null
            for (iface in interfaces) {
                if (!iface.isUp || iface.isLoopback) continue
                for (addr in iface.inetAddresses) {
                    if (addr is Inet4Address && isTailscaleIp(addr.address)) {
                        return addr.hostAddress
                    }
                }
            }
            null
        } catch (e: Exception) {
            null
        }
    }

    private fun refreshTailscaleUi() {
        val ip = tailscaleIp()
        if (ip != null) {
            tailscaleButton.visibility = View.GONE
        }
        tailscaleLabel.text = if (ip != null) {
            "✅ Tailscale接続済み: $ip（予備方式）"
        } else {
            "通常は上の「部屋を作る」だけでOK（ログイン・メール・ポート開放すべて不要）。" +
                "Tailscaleは全員がログインして同じtailnetに入る場合だけの予備方式だよ。" +
                "友達がログインできないなら使わないでね"
        }
    }

    /** Tailscale の Playストアページを開く。ストアアプリが無ければブラウザで開く。 */
    private fun openTailscaleInstall() {
        try {
            startActivity(
                Intent(Intent.ACTION_VIEW, Uri.parse("market://details?id=com.tailscale.ipn"))
            )
        } catch (e: ActivityNotFoundException) {
            try {
                startActivity(
                    Intent(
                        Intent.ACTION_VIEW,
                        Uri.parse(
                            "https://play.google.com/store/apps/details?id=com.tailscale.ipn"
                        )
                    )
                )
            } catch (e2: ActivityNotFoundException) {
                toast("Playストアを開けませんでした")
            }
        }
    }

    companion object {
        /** ログイン不要モードの公開ブローカー（kotori-protocol と同じ値）。 */
        const val PUBLIC_SIGNALING_URL = "mqtts://broker.emqx.io:8084/mqtt"

        /** 100.64.0.0/10（Tailscaleのアドレス範囲）かどうか。 */
        fun isTailscaleIp(bytes: ByteArray): Boolean {
            if (bytes.size != 4) return false
            val first = bytes[0].toInt() and 0xFF
            val second = bytes[1].toInt() and 0xFF
            return first == 100 && second in 64..127
        }

        private const val REQ_CALL_PERMISSIONS = 1
        private const val REQ_CAPTURE = 2
        private const val REQ_BLUETOOTH_PERMISSION = 3
        private const val SHARE_START_TIMEOUT_MS = 10_000L
        private const val SAMPLE_RATE = 48_000
        private const val FRAME_SAMPLES = 960 // 20ms
        private const val UI_TICK_MS = 50L
    }
}
