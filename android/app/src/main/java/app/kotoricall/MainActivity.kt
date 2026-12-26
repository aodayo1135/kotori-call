package app.kotoricall

import android.Manifest
import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import android.content.pm.PackageManager
import android.content.res.ColorStateList
import android.graphics.Bitmap
import android.graphics.Color
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioRecord
import android.media.AudioTrack
import android.media.MediaRecorder
import android.media.projection.MediaProjectionManager
import android.net.Uri
import android.os.Bundle
import android.os.Handler
import android.os.Looper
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
    @Volatile private var muted = false
    @Volatile private var audioRunning = false
    private var micThread: Thread? = null
    private var playbackThread: Thread? = null
    private var remoteBitmap: Bitmap? = null

    private val uiHandler = Handler(Looper.getMainLooper())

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
            text = "🐦 Kotori Call"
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
        root.addView(shareButton)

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
        if (isFinishing) {
            stopAudioThreads()
            if (CallService.isSharing) {
                CallService.stopShare(this)
            }
            if (nativeOk && joined) {
                Thread { NativeBridge.leaveRoom() }.start()
            }
            joined = false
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
            if (CallService.isSharing) {
                CallService.stopShare(this)
            }
            roomCodeLabel.text = ""
            remoteView.setImageBitmap(null)
            remoteBitmap = null
            toast("切断されました")
        }
        // ルームコード入力で招待コピーの有効/無効が追従するよう毎回更新する
        updateButtons()
        status.text = NativeBridge.statusText()
        // 共有状態はサービス側が正（システムUIから止められた場合に追従する）
        shareButton.text = if (CallService.isSharing) "画面共有を止める" else "画面を共有"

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
        copyButton.isEnabled = roomInput.text.toString().trim().isNotEmpty()
        joinButton.isEnabled = nativeOk && !joined && !joining && !leaving
        leaveButton.isEnabled = nativeOk && joined && !leaving
        muteButton.isEnabled = nativeOk && joined && !leaving
        muteButton.text = if (muted) "ミュート解除" else "ミュート"
        shareButton.isEnabled = nativeOk && joined && !leaving
    }

    private fun toast(message: String) {
        Toast.makeText(this, message, Toast.LENGTH_SHORT).show()
    }

    // ---- 入室 / 退出 ----

    /** 部屋を作る: 秘密コードを生成し、ログイン不要モードでそのまま入室する。 */
    private fun onCreateClicked() {
        serverInput.setText(PUBLIC_SIGNALING_URL)
        if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            pendingCreate = true
            requestPermissions(arrayOf(Manifest.permission.RECORD_AUDIO), REQ_AUDIO)
            return
        }
        createRoom()
    }

    private fun createRoom() {
        val code = NativeBridge.generateRoomCode()
        roomInput.setText(code)
        roomCodeLabel.text = code
        copyInvite()
        toast("招待文をコピーしました。友達に送ってね（ログイン不要）")
        joinRoom()
    }

    private fun onCopyClicked() {
        copyInvite()
        toast("招待文をコピーしました")
    }

    /** クリップボードの招待文からサーバーURLとルームコードを読み取る。 */
    private fun onPasteInviteClicked() {
        val clipboard = getSystemService(CLIPBOARD_SERVICE) as ClipboardManager
        val text = clipboard.primaryClip?.getItemAt(0)?.coerceToText(this)?.toString() ?: ""
        val server = Regex("(?:wss?|mqtts?)://[^\\s、。]+").find(text)?.value
        val rest = if (server != null) text.replace(server, " ") else text
        val code = Regex("[A-Za-z0-9]{4,32}").findAll(rest)
            .map { it.value }
            .filter { w ->
                w.any { it.isDigit() } && w.any { it.isUpperCase() } &&
                    !w.equals("Kotori", ignoreCase = true)
            }
            .maxByOrNull { it.length }
        if (server != null && code != null) {
            serverInput.setText(server)
            roomInput.setText(code.uppercase())
            toast("招待を読み取りました。「部屋に入る」を押してね")
        } else {
            toast("招待文からサーバーとコードを読み取れませんでした")
        }
        updateButtons()
    }

    private fun copyInvite() {

        val code = roomInput.text.toString().trim()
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
        if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(arrayOf(Manifest.permission.RECORD_AUDIO), REQ_AUDIO)
            return
        }
        joinRoom()
    }

    private fun joinRoom() {
        if (!nativeOk || joined || joining || leaving) return
        val serverUrl = serverInput.text.toString().trim()
        val roomCode = roomInput.text.toString().trim()
        val displayName = nameInput.text.toString().trim().ifEmpty { "ゲスト" }
        joining = true
        updateButtons()
        // joinRoom は接続完了までブロックするので別スレッドで呼ぶ
        Thread {
            val ok = NativeBridge.joinRoom(serverUrl, roomCode, displayName)
            runOnUiThread {
                joining = false
                joined = ok
                if (ok) {
                    localMessage.text = ""
                    roomCodeLabel.text = roomCode
                    muted = false
                    NativeBridge.setMuted(false)
                    startAudioThreads()
                } else {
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
        if (CallService.isSharing) {
            CallService.stopShare(this)
        }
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
        if (CallService.isSharing) {
            CallService.stopShare(this)
            return
        }
        val manager = getSystemService(MediaProjectionManager::class.java)
        @Suppress("DEPRECATION")
        startActivityForResult(manager.createScreenCaptureIntent(), REQ_CAPTURE)
    }

    @Deprecated("最小シェルのため旧APIを使用")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != REQ_CAPTURE) return
        if (resultCode == RESULT_OK && data != null) {
            // 同意結果は前面サービスへ渡し、サービス側で VirtualDisplay を作る
            CallService.startShare(this, resultCode, data)
        } else {
            localMessage.text = "⚠ 画面共有が許可されませんでした。共有するには同意画面で「今すぐ開始」を選んでね"
            toast("画面共有が許可されませんでした")
        }
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == REQ_AUDIO) {
            if (grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED) {
                if (pendingCreate) {
                    pendingCreate = false
                    createRoom()
                } else {
                    joinRoom()
                }
            } else {
                pendingCreate = false
                localMessage.text =
                    "⚠ マイクの許可がないと声が届きません。設定 > アプリ > Kotori Call > 権限 > マイク を許可して、もう一度押してね"
                toast("マイク権限が必要です")
            }
        }
    }

    // ---- マイク / スピーカー ----

    private fun startAudioThreads() {
        stopAudioThreads()
        val audioManager = getSystemService(AudioManager::class.java)
        audioManager.mode = AudioManager.MODE_IN_COMMUNICATION
        audioRunning = true
        micThread = Thread({ micLoop() }, "kotori-mic").apply { start() }
        playbackThread = Thread({ playbackLoop() }, "kotori-playback").apply { start() }
    }

    private fun stopAudioThreads() {
        audioRunning = false
        micThread = null
        playbackThread = null
        val audioManager = getSystemService(AudioManager::class.java)
        if (audioManager.mode == AudioManager.MODE_IN_COMMUNICATION) {
            audioManager.mode = AudioManager.MODE_NORMAL
        }
    }

    /** マイク 48kHz モノラル PCM16 を 20ms 単位で Rust へ送る。 */
    private fun micLoop() {
        val minBuffer = AudioRecord.getMinBufferSize(
            SAMPLE_RATE,
            AudioFormat.CHANNEL_IN_MONO,
            AudioFormat.ENCODING_PCM_16BIT
        )
        if (minBuffer <= 0) {
            runOnUiThread { localMessage.text = "⚠ マイクを初期化できません。設定 > アプリ > Kotori Call > 権限 > マイク を確認してね"; toast("マイクを初期化できません") }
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
            runOnUiThread { localMessage.text = "⚠ マイクを初期化できません。設定 > アプリ > Kotori Call > 権限 > マイク を確認してね"; toast("マイクを初期化できません") }
            return
        }
        if (recorder.state != AudioRecord.STATE_INITIALIZED) {
            recorder.release()
            runOnUiThread { localMessage.text = "⚠ マイクを初期化できません（48kHz非対応の可能性）"; toast("マイクを初期化できません") }
            return
        }
        try {
            recorder.startRecording()
            val buffer = ShortArray(FRAME_SAMPLES)
            while (audioRunning) {
                val read = recorder.read(buffer, 0, buffer.size, AudioRecord.READ_BLOCKING)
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
    private fun playbackLoop() {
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
            while (audioRunning) {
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

        private const val REQ_AUDIO = 1
        private const val REQ_CAPTURE = 2
        private const val SAMPLE_RATE = 48_000
        private const val FRAME_SAMPLES = 960 // 20ms
        private const val UI_TICK_MS = 50L
    }
}
