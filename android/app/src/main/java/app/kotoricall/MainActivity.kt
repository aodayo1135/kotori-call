package app.kotoricall

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast

/**
 * 最小限のKotlinシェル。Composeは使わず素のViewで軽く保つ。
 * 役割は「権限リクエスト」「MediaProjection同意」「前面サービス開始」だけ。
 * 通話そのものは Rust コア (NativeBridge) が担当する予定（現状は未実装）。
 */
class MainActivity : Activity() {
    private lateinit var status: TextView
    private lateinit var roomInput: EditText
    private lateinit var nameInput: EditText
    private var muted = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(48, 48, 48, 48)
        }
        root.addView(TextView(this).apply {
            text = "Kotori Call"
            textSize = 24f
        })
        roomInput = EditText(this).apply { hint = "ルームコード" }
        nameInput = EditText(this).apply { hint = "表示名" }
        root.addView(roomInput)
        root.addView(nameInput)

        root.addView(Button(this).apply {
            text = "部屋に入る"
            setOnClickListener { onJoinClicked() }
        })
        root.addView(Button(this).apply {
            text = "ミュート切替"
            setOnClickListener {
                muted = !muted
                status.text = if (muted) "ミュート中" else "ミュート解除"
                // TODO: Rustコアへミュート状態を伝える
            }
        })
        root.addView(Button(this).apply {
            text = "画面を共有"
            setOnClickListener { requestScreenCapture() }
        })

        status = TextView(this).apply {
            text = try {
                "未接続 (${NativeBridge.version()})"
            } catch (e: UnsatisfiedLinkError) {
                "未接続 (ネイティブライブラリ未同梱)"
            }
        }
        root.addView(status)
        setContentView(root)
    }

    private fun onJoinClicked() {
        if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(arrayOf(Manifest.permission.RECORD_AUDIO), REQ_AUDIO)
            return
        }
        joinRoom()
    }

    private fun joinRoom() {
        val ok = try {
            NativeBridge.joinRoom(
                roomInput.text.toString(),
                nameInput.text.toString()
            )
        } catch (e: UnsatisfiedLinkError) {
            false
        }
        status.text = if (ok) {
            "入室しました"
        } else {
            // 正直に伝える: シグナリング接続はまだ未実装
            "まだ接続できません（通話機能は実装中です）"
        }
    }

    private fun requestScreenCapture() {
        val manager = getSystemService(MediaProjectionManager::class.java)
        @Suppress("DEPRECATION")
        startActivityForResult(manager.createScreenCaptureIntent(), REQ_CAPTURE)
    }

    @Deprecated("最小シェルのため旧APIを使用")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode == REQ_CAPTURE && resultCode == RESULT_OK && data != null) {
            // 同意が取れたら前面サービスを開始する。
            // TODO: resultCode/data を CallService 経由で Rust コアへ渡し、
            //       VirtualDisplay のフレーム取得を開始する。
            val intent = Intent(this, CallService::class.java)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                startForegroundService(intent)
            } else {
                startService(intent)
            }
            Toast.makeText(this, "画面共有の準備ができました（転送は実装中）", Toast.LENGTH_SHORT)
                .show()
        }
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == REQ_AUDIO &&
            grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED
        ) {
            joinRoom()
        }
    }

    companion object {
        private const val REQ_AUDIO = 1
        private const val REQ_CAPTURE = 2
    }
}
