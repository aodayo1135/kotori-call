import ReplayKit
import SwiftUI

/// 画面共有の導線（システムのブロードキャスト開始ボタン）。
///
/// 【未配線・正直メモ】
/// iOS で他アプリを含む画面全体を共有するには、ReplayKit の
/// Broadcast Upload Extension（別ターゲット）＋ App Group 経由で
/// フレームを本体へ渡す実装が別途必要で、このアプリにはまだ入っていない。
/// そのため preferredExtension は設定しておらず、このボタンを押しても
/// Kotori Call の画面共有は始まらない（他アプリのブロードキャストが
/// 一覧に出る場合があるが、それは Kotori へは送られない）。
/// 拡張を作ったら preferredExtension にその Bundle ID を入れ、
/// 拡張側から kotori_set_sharing / kotori_send_screen_bgra 相当へ
/// フレームを渡す配線をする（ios/README.md 参照）。
struct BroadcastPickerView: UIViewRepresentable {
    func makeUIView(context: Context) -> RPSystemBroadcastPickerView {
        let picker = RPSystemBroadcastPickerView(
            frame: CGRect(x: 0, y: 0, width: 52, height: 52))
        picker.showsMicrophoneButton = false
        // TODO: Broadcast Upload Extension を追加したら設定する。
        // picker.preferredExtension = "app.kotoricall.broadcast"
        return picker
    }

    func updateUIView(_ uiView: RPSystemBroadcastPickerView, context: Context) {}
}
