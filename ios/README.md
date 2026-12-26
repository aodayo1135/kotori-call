# Kotori Call iOS / iPadOS 版

iPad（と iPhone）向けの SwiftUI シェル。通話ロジックは共通の Rust クライアント
（`crates/kotori-client`）を `crates/kotori-ios` の C ABI 経由で使う。
配色・流れは Windows / Android 版と同じ（生成り `#FAF6EE`・墨・葉緑 `#5F7A5E`・巣茶）。

- 対応: iOS / iPadOS 16 以降（`TARGETED_DEVICE_FAMILY = 1,2`）
- できること: 部屋を作る（コード自動生成）／入る、表示名・サーバーURL入力、
  ミュート、参加者・発話表示、相手の画面表示、退出、
  Tailscale の App Store ページを開くボタン
- 既定はログイン不要モード（公開MQTTブローカー経由）。部屋を作ると
  20文字のコード入り招待文ができ、友達は貼り付けるだけで入れる
  （メールアドレスやTailscaleログインは不要）
- LAN / Tailscale 経由で使う場合は、ホストが起動した
  シグナリングサーバーの接続先（招待文の `ws://100.x.x.x:8080/ws` など）を入れる
- 招待文は部屋の鍵そのものなので、友達以外に共有しないこと
- 日本語表示は iOS 標準フォントを使うので、Windows 版で起きた
  日本語が □ になる問題（egui 既定フォントに日本語グリフがない）は
  iOS / Android 版では起きない

## ⚠️ 未署名IPAは通常のiPadに入りません

CI / `build-ipa.sh` が作る `kotori-call-v1.0.0-beta.1-ios.ipa` は**未署名**です。
Apple の仕組み上、未署名のアプリは通常の iPad / iPhone にはインストールできません
（ファイルを渡しても入らない）。実機で使うには次のどちらかが必要です。

1. **AltStore** で自分の Apple ID を使って再署名して入れる（無料・おすすめ）
   手順:
   1. PC（Windows/Mac）に [AltServer](https://altstore.io/) を入れる
      （Windowsは iTunes と iCloud も必要。AltStore公式の案内どおりに）
   2. iPadをUSBでPCにつなぎ、AltServerのメニューから
      「Install AltStore」→自分のiPadを選び、Apple IDでサインインする
      （Apple IDのパスワードはAltServerだけに入力する。誰にも送らない）
   3. iPad側で「設定 → 一般 → VPNとデバイス管理」から自分のApple IDを信頼する
   4. 未署名IPA（`kotori-call-v1.0.0-beta.1-ios.ipa`）をiPadへ渡し、
      AltStoreアプリの「My Apps → ＋」から選ぶと署名されて入る
   5. 無料Apple IDでは署名が**7日で切れる**。切れる前に、同じWi-Fiで
      AltServerが動いているPCとつないで AltStore から「Refresh All」する
      （AltServerが常駐していれば自動更新されることもある）
   6. 無料Apple IDで同時に入れられる自作アプリは3個まで
2. **Apple Developer Program**（有料）の開発者署名で署名して配布する
   （TestFlight / Ad Hoc など）

このリポジトリには署名証明書もプロビジョニングプロファイルも含まれていません。

## ビルド方法（macOS 必須）

```sh
# Rust（rustup）+ Xcode が入った Mac で
bash ios/build-ipa.sh
# → ios/build/kotori-call-v1.0.0-beta.1-ios.ipa
```

スクリプトの中身:

1. `cargo build --release -p kotori-ios --target aarch64-apple-ios`
   で `libkotori_ios.a` を作る
2. `xcodebuild archive`（`CODE_SIGNING_ALLOWED=NO`）で `KotoriCall.app` を作る
3. `Payload/KotoriCall.app` を zip して未署名IPAにする

GitHub Actions 用に `.github/workflows/build-ios.yml`（macos-latest ランナー）があり、
Artifact `kotori-call-v1.0.0-beta.1-ios` としてアップロードする。
macOS arm64 ランナーは混雑時に待ちが長く、まれに Runner を取得できず
失敗することがある。その場合はコードの問題ではないので、再実行する。

Xcode で直接開く場合は、先に手順1の Rust staticlib をビルドしておくこと
（`LIBRARY_SEARCH_PATHS` が `target/aarch64-apple-ios/release` を見る）。
シミュレータ用（`aarch64-apple-ios-sim`）も探索パスには入れてあるが、
そちらのビルドは未検証。

## 画面共有について（未配線の範囲）

- UI にはシステムのブロードキャスト開始ボタン
  （ReplayKit `RPSystemBroadcastPickerView`）を置いてある
- しかし iOS で画面全体を共有するには **Broadcast Upload Extension**
  （別ターゲット）＋ App Group 経由でフレームを本体へ渡す実装が別途必要で、
  **このアプリにはまだ入っていない**
- そのため今のボタンは `preferredExtension` 未設定で、押しても
  Kotori Call へ画面は送られない（他アプリのブロードキャストが一覧に
  出る場合があるが、それは Kotori とは無関係）
- Rust 側の受け口（`kotori_set_sharing` / `kotori_send_screen_bgra`）は
  用意済み。拡張を作ったら、拡張側で取った `CVPixelBuffer`（BGRA）を
  App Group 経由で本体へ渡してこの関数へ流す配線をする
- **相手の画面を見る方**（受信H.264のデコード表示）は配線済み

## 実機未検証

- この iOS 版はまだ実機（iPad / iPhone）で検証できていない
- 依存ブロッカーは解消済み: `webrtc` を 0.17 へ上げ（nix 0.29/0.31）、
  Linux 上の `cargo check --target aarch64-apple-ios` は C依存（opus/openh264）の
  `xcrun` 不在で止まるところまで進む（macOS CI での確認が本番）
- macOS 上での `xcodebuild` ビルド自体も、CI 実行までは未確認
  （C依存 opus / openh264 の iOS 向けビルド、リンクするシステム
  フレームワーク不足などで落ちる可能性がある）
- 音声は AVAudioEngine（マイク→48kHzモノラルPCM、受信PCM→再生）で
  配線済みだが、エコーキャンセル／ノイズ抑制は未実装（他版と同じ）
- 背景音声モード（`UIBackgroundModes: audio`）とマイク権限文言は
  Info.plist に設定済み
- シグナリングは `ws://` 平文接続を許可している
  （`NSAllowsArbitraryLoads`）。Tailscale / LAN 内のホスト向け。
  インターネット公開サーバーでは `wss://` を使うこと

## 構成

| パス | 内容 |
| --- | --- |
| `ios/KotoriCall/*.swift` | SwiftUI 画面・ViewModel・音声（AVAudioEngine）・共有ボタン |
| `ios/KotoriCall/kotori_ios.h` | Rust コアの C ABI ヘッダ |
| `ios/KotoriCall/Kotori-Bridging-Header.h` | Swift ブリッジ |
| `ios/KotoriCall.xcodeproj` | Xcode プロジェクト（手書き最小構成） |
| `ios/build-ipa.sh` | 未署名IPAビルドスクリプト（macOS） |
| `crates/kotori-ios/` | Rust staticlib（C ABI、Android の JNI 版と対） |
| `.github/workflows/build-ios.yml` | GitHub Actions（macos-latest、未署名IPA Artifact） |
