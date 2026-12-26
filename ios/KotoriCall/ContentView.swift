import SwiftUI
import UIKit

struct ContentView: View {
    @StateObject private var model = CallViewModel()
    @Environment(\.openURL) private var openURL
    @Environment(\.scenePhase) private var scenePhase

    var body: some View {
        ZStack {
            KotoriTheme.background.ignoresSafeArea()
            ScrollView {
                VStack(spacing: 16) {
                    header
                    // お知らせはスクロールしなくても見えるよう最上部に出す。
                    if model.message != nil || model.micPermissionDenied {
                        messageBanner
                    }
                    if model.isInRoom {
                        roomCard
                        participantsCard
                        if let image = model.remoteImage {
                            remoteScreenCard(image: image)
                        }
                        controlsCard
                        shareCard
                    } else {
                        joinCard
                    }
                    tailscaleCard
                    Text(model.coreVersion)
                        .font(.caption2)
                        .foregroundColor(KotoriTheme.muted)
                }
                .padding(20)
                .frame(maxWidth: 720)
                .frame(maxWidth: .infinity)
            }
        }
        .foregroundColor(KotoriTheme.ink)
        .onChange(of: scenePhase) { newPhase in
            // 設定アプリでマイクを許可して戻ったら案内を消す。
            if newPhase == .active {
                model.refreshMicPermission()
            }
        }
    }

    // MARK: - 部品

    private var header: some View {
        VStack(spacing: 4) {
            Text("🐦 Kotori Call v1.0.0-beta.1")
                .font(.largeTitle.bold())
            Text("友達と話すための、小さな通話アプリ")
                .font(.subheadline)
                .foregroundColor(KotoriTheme.muted)
        }
        .padding(.top, 12)
    }

    private var messageBanner: some View {
        card {
            VStack(spacing: 10) {
                if let message = model.message {
                    Text(message)
                        .font(.footnote.bold())
                        .foregroundColor(KotoriTheme.nest)
                        .multilineTextAlignment(.center)
                        .frame(maxWidth: .infinity)
                }
                if model.micPermissionDenied {
                    Button {
                        if let url = URL(string: UIApplication.openSettingsURLString) {
                            openURL(url)
                        }
                    } label: {
                        Text("設定アプリを開いてマイクを許可する")
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(KotoriButtonStyle(background: KotoriTheme.nest))
                }
            }
            .frame(maxWidth: .infinity)
        }
    }

    private var joinCard: some View {
        card {
            VStack(alignment: .leading, spacing: 12) {
                fieldLabel("表示名")
                TextField("名前（友達に見えるよ）", text: $model.displayName)
                    .textFieldStyle(KotoriFieldStyle())
                Button("招待文を貼り付け（サーバーとコードを自動入力）") {
                    model.pasteInvite()
                }
                fieldLabel("サーバーURL")
                TextField("mqtts://broker.emqx.io:8084/mqtt", text: $model.serverURL)
                    .textFieldStyle(KotoriFieldStyle())
                    .keyboardType(.URL)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                Text("既定はログイン不要モードだよ。友達は招待文を貼って入るだけ（アカウントもポート開放も不要）。")
                    .font(.footnote)
                    .foregroundColor(KotoriTheme.muted)
                fieldLabel("ルームコード")
                TextField("ABC123", text: $model.roomCode)
                    .textFieldStyle(KotoriFieldStyle())
                    .textInputAutocapitalization(.characters)
                    .autocorrectionDisabled()

                if model.isConnecting || model.isLeaving {
                    HStack(spacing: 8) {
                        ProgressView()
                        Text(model.statusText)
                    }
                    .frame(maxWidth: .infinity)
                } else {
                    Button {
                        model.createRoom()
                    } label: {
                        Text("🐦 部屋を作る（コード自動生成）")
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(KotoriButtonStyle(background: KotoriTheme.leaf))
                    Button {
                        model.join()
                    } label: {
                        Text("部屋に入る")
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(KotoriButtonStyle(background: KotoriTheme.nest))
                    if model.statusText != "未接続" {
                        Text(model.statusText)
                            .font(.footnote)
                            .foregroundColor(KotoriTheme.muted)
                    }
                }
            }
        }
    }

    private var roomCard: some View {
        card {
            VStack(spacing: 8) {
                Text("ルームコード")
                    .font(.footnote)
                    .foregroundColor(KotoriTheme.muted)
                Text(model.roomCode)
                    .font(.system(size: 40, weight: .bold, design: .monospaced))
                    // 20文字コードが画面幅（Split View 等）から溢れないよう
                    // 1行のまま縮小して収める。
                    .lineLimit(1)
                    .minimumScaleFactor(0.3)
                    .frame(maxWidth: .infinity)
                    .textSelection(.enabled)
                Button {
                    model.copyInvite()
                } label: {
                    Text("招待をコピー（サーバー＋コード）")
                }
                .buttonStyle(KotoriButtonStyle(background: KotoriTheme.leaf))
            }
            .frame(maxWidth: .infinity)
        }
    }

    private var participantsCard: some View {
        card {
            VStack(alignment: .leading, spacing: 6) {
                Text("参加者")
                    .font(.headline)
                // 参加者・発話中（🟢）・ミュート・接続状態は Rust 側の
                // statusText をそのまま表示する。
                ForEach(
                    Array(model.statusText.split(separator: "\n").enumerated()),
                    id: \.offset
                ) { _, line in
                    Text(String(line))
                        .font(.body)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private func remoteScreenCard(image: UIImage) -> some View {
        card {
            VStack(alignment: .leading, spacing: 8) {
                Text("相手の画面")
                    .font(.headline)
                Image(uiImage: image)
                    .resizable()
                    .scaledToFit()
                    .cornerRadius(8)
            }
        }
    }

    private var controlsCard: some View {
        card {
            HStack(spacing: 12) {
                Button {
                    model.toggleMute()
                } label: {
                    Text(model.isMuted ? "🔇 ミュート中（解除）" : "🎙 ミュートする")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(
                    KotoriButtonStyle(
                        background: model.isMuted ? KotoriTheme.nest : KotoriTheme.leaf))
                Button {
                    model.leave()
                } label: {
                    Text("退出する")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(KotoriButtonStyle(background: KotoriTheme.ink))
            }
        }
    }

    private var shareCard: some View {
        card {
            VStack(alignment: .leading, spacing: 8) {
                Text("画面共有")
                    .font(.headline)
                HStack(spacing: 12) {
                    BroadcastPickerView()
                        .frame(width: 52, height: 52)
                    Text("左のボタンがシステムの共有開始ボタンだよ。")
                        .font(.footnote)
                        .foregroundColor(KotoriTheme.muted)
                }
                // 正直メモ: 拡張が未同梱なので、まだ実際には送れない。
                Text("⚠️ いまのiPad版は画面共有の拡張（ReplayKit Broadcast Upload Extension）が未同梱で、このボタンを押してもKotori Callへ画面は送られません。相手の画面を見る方は使えます。詳しくは ios/README.md を見てね。")
                    .font(.footnote)
                    .foregroundColor(KotoriTheme.nest)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private var tailscaleCard: some View {
        // 予備方式は普段の導線から外して折りたたむ。既定はログイン不要モード。
        card {
            DisclosureGroup("予備の接続方法（通常は使わない）") {
                VStack(alignment: .leading, spacing: 8) {
                    Text("通常は「部屋を作る」だけでOK（ログイン・メール・ポート開放すべて不要）。Tailscaleは全員がログインして同じtailnetに入る場合だけの予備方式だよ。友達がログインできないなら使わないでね。")
                        .font(.footnote)
                        .foregroundColor(KotoriTheme.muted)
                    Button {
                        if let url = URL(
                            string: "https://apps.apple.com/app/tailscale/id1470499037")
                        {
                            openURL(url)
                        }
                    } label: {
                        Text("Tailscaleを入手（App Store・任意）")
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            .font(.footnote)
        }
    }

    private func fieldLabel(_ text: String) -> some View {
        Text(text)
            .font(.footnote.bold())
            .foregroundColor(KotoriTheme.muted)
    }

    private func card<Content: View>(@ViewBuilder content: () -> Content) -> some View {
        content()
            .padding(16)
            .background(KotoriTheme.card)
            .cornerRadius(16)
            .overlay(
                RoundedRectangle(cornerRadius: 16)
                    .stroke(KotoriTheme.nest.opacity(0.35), lineWidth: 1))
    }
}

private struct KotoriFieldStyle: TextFieldStyle {
    func _body(configuration: TextField<Self._Label>) -> some View {
        configuration
            .padding(.horizontal, 12)
            .padding(.vertical, 10)
            .background(KotoriTheme.background)
            .cornerRadius(10)
            .overlay(
                RoundedRectangle(cornerRadius: 10)
                    .stroke(KotoriTheme.nest.opacity(0.4), lineWidth: 1))
    }
}

private struct KotoriButtonStyle: ButtonStyle {
    let background: Color

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.body.bold())
            .foregroundColor(.white)
            .padding(.horizontal, 16)
            .padding(.vertical, 12)
            .background(background.opacity(configuration.isPressed ? 0.7 : 1))
            .cornerRadius(12)
    }
}
