package app.kotoricall

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.graphics.PixelFormat
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.ImageReader
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.os.SystemClock
import kotlin.math.max
import kotlin.math.min

/**
 * 画面共有中の前面サービス。MediaProjection の同意結果（resultCode/data）を
 * 受け取り、VirtualDisplay + ImageReader で画面フレームを取得して
 * Rust コアへ渡す。前面サービス種別は mediaProjection|microphone（既存維持）。
 *
 * Android 9 (API 28) で使えるAPIのみ使用。
 */
class CallService : Service() {
    private var projection: MediaProjection? = null
    private var virtualDisplay: VirtualDisplay? = null
    private var imageReader: ImageReader? = null
    private var captureThread: HandlerThread? = null
    private var captureHandler: Handler? = null

    // フレーム詰め直し用バッファ（キャプチャスレッドでのみ触る）
    private var frameBuffer: ByteArray? = null
    private var lastFrameAtMs = 0L

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP_SHARE) {
            stopSharing()
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf()
            return START_NOT_STICKY
        }

        // Android 14+ では getMediaProjection より前に前面サービス化が必要。
        startForegroundWithTypes()

        val resultCode = intent?.getIntExtra(EXTRA_RESULT_CODE, 0) ?: 0
        @Suppress("DEPRECATION")
        val data: Intent? = intent?.getParcelableExtra(EXTRA_DATA)
        if (resultCode == 0 || data == null) {
            // 同意結果なしでは共有できない（再起動時など）
            stopSelf()
            return START_NOT_STICKY
        }
        if (!startSharing(resultCode, data)) {
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf()
            return START_NOT_STICKY
        }
        return START_STICKY
    }

    override fun onDestroy() {
        stopSharing()
        super.onDestroy()
    }

    private fun startForegroundWithTypes() {
        val notification = buildNotification()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(
                NOTIFICATION_ID,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION or
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
            )
        } else {
            startForeground(NOTIFICATION_ID, notification)
        }
    }

    private fun startSharing(resultCode: Int, data: Intent): Boolean {
        stopSharing() // 前回の共有が残っていたら片付ける

        val manager = getSystemService(MediaProjectionManager::class.java)
        // 同意トークンの再利用などでは例外になる（Android 14+）ので握りつぶして失敗を返す
        val mediaProjection = try {
            manager.getMediaProjection(resultCode, data)
        } catch (e: Exception) {
            null
        } ?: return false
        projection = mediaProjection

        val thread = HandlerThread("kotori-screen-capture")
        thread.start()
        captureThread = thread
        val handler = Handler(thread.looper)
        captureHandler = handler

        // Android 14+ では createVirtualDisplay 前のコールバック登録が必須。
        mediaProjection.registerCallback(object : MediaProjection.Callback() {
            override fun onStop() {
                // ユーザーがシステムUIから共有を止めた場合など。
                // 自分で止めた古い projection の通知で新しい共有を殺さないよう同一性を見る。
                handler.post {
                    if (projection === mediaProjection) {
                        stopSharing()
                        stopForeground(STOP_FOREGROUND_REMOVE)
                        stopSelf()
                    }
                }
            }
        }, handler)

        // 長辺1280pxまで縮小して取得する（720pプロファイル相当・偶数寸法）。
        val metrics = resources.displayMetrics
        val scale = min(1f, MAX_CAPTURE_LONG_SIDE.toFloat() / max(metrics.widthPixels, metrics.heightPixels))
        val width = max(2, (metrics.widthPixels * scale).toInt() and 1.inv())
        val height = max(2, (metrics.heightPixels * scale).toInt() and 1.inv())

        val reader = ImageReader.newInstance(width, height, PixelFormat.RGBA_8888, 2)
        imageReader = reader
        reader.setOnImageAvailableListener({ onFrameAvailable(it, width, height) }, handler)

        virtualDisplay = try {
            mediaProjection.createVirtualDisplay(
                "kotori-call",
                width,
                height,
                metrics.densityDpi,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                reader.surface,
                null,
                handler
            )
        } catch (e: Exception) {
            null
        }
        if (virtualDisplay == null) {
            stopSharing()
            return false
        }
        frameBuffer = ByteArray(width * height * 4)
        lastFrameAtMs = 0L
        isSharing = true
        NativeBridge.setSharing(true)
        return true
    }

    /** ImageReader のコールバック（キャプチャスレッド）。最大60fpsに間引く。 */
    private fun onFrameAvailable(reader: ImageReader, width: Int, height: Int) {
        val image = try {
            reader.acquireLatestImage()
        } catch (e: IllegalStateException) {
            null
        } ?: return
        try {
            val now = SystemClock.uptimeMillis()
            if (now - lastFrameAtMs < MIN_FRAME_INTERVAL_MS) return
            lastFrameAtMs = now

            val plane = image.planes.firstOrNull() ?: return
            val buffer = plane.buffer
            val out = frameBuffer ?: return
            val rowBytes = width * 4
            if (plane.pixelStride == 4 && plane.rowStride == rowBytes) {
                buffer.rewind()
                buffer.get(out, 0, min(out.size, buffer.remaining()))
            } else if (plane.pixelStride == 4) {
                // 行ストライドに詰め物がある場合は行ごとに詰め直す
                for (row in 0 until height) {
                    buffer.position(row * plane.rowStride)
                    buffer.get(out, row * rowBytes, rowBytes)
                }
            } else {
                // pixelStride が4でない珍しいケースは1ピクセルずつ詰め直す
                var dst = 0
                for (row in 0 until height) {
                    var src = row * plane.rowStride
                    for (col in 0 until width) {
                        buffer.position(src)
                        buffer.get(out, dst, 4)
                        src += plane.pixelStride
                        dst += 4
                    }
                }
            }
            NativeBridge.sendScreenFrame(out, width, height)
        } finally {
            image.close()
        }
    }

    private fun stopSharing() {
        val wasSharing = isSharing
        isSharing = false
        virtualDisplay?.release()
        virtualDisplay = null
        imageReader?.close()
        imageReader = null
        val oldProjection = projection
        projection = null
        oldProjection?.stop()
        frameBuffer = null
        captureThread?.quitSafely()
        captureThread = null
        captureHandler = null
        if (wasSharing) {
            NativeBridge.setSharing(false)
        }
    }

    private fun buildNotification(): Notification {
        val manager = getSystemService(NotificationManager::class.java)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            manager.createNotificationChannel(
                NotificationChannel(CHANNEL_ID, "通話中", NotificationManager.IMPORTANCE_LOW)
            )
        }
        val builder = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            Notification.Builder(this, CHANNEL_ID)
        } else {
            @Suppress("DEPRECATION")
            Notification.Builder(this)
        }
        return builder
            .setContentTitle("Kotori Call")
            .setContentText("画面を共有中")
            .setSmallIcon(android.R.drawable.sym_call_outgoing)
            .build()
    }

    companion object {
        private const val CHANNEL_ID = "call"
        private const val NOTIFICATION_ID = 1
        private const val MAX_CAPTURE_LONG_SIDE = 1280
        private const val MIN_FRAME_INTERVAL_MS = 16L // 60fps上限

        const val ACTION_STOP_SHARE = "app.kotoricall.STOP_SHARE"
        const val EXTRA_RESULT_CODE = "resultCode"
        const val EXTRA_DATA = "data"

        /** MainActivity がボタン表示を同期するための共有状態。 */
        @Volatile
        var isSharing: Boolean = false
            private set

        fun startShare(context: Context, resultCode: Int, data: Intent) {
            val intent = Intent(context, CallService::class.java).apply {
                putExtra(EXTRA_RESULT_CODE, resultCode)
                putExtra(EXTRA_DATA, data)
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                context.startForegroundService(intent)
            } else {
                context.startService(intent)
            }
        }

        fun stopShare(context: Context) {
            val intent = Intent(context, CallService::class.java).apply {
                action = ACTION_STOP_SHARE
            }
            context.startService(intent)
        }
    }
}
