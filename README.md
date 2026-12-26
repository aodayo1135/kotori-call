# Kotori Call v1.0.0-beta.1

軽くて、静かな、みんなの巣。[Kotori本体](https://kotoriv2-d2prbtva.manus.space)の通話用アプリだよ。
友達と軽く話すための、小さくて軽い通話＋画面共有（Discord の通話・画面共有を再現する方向で開発中）。
見た目も本体に寄せて、生成りの背景・葉っぱの緑・小鳥と巣のアイコンでそろえています。

- **Windows 11** 対応（60fpsしか出ないPCでも無理をしない設計）
- **Android 9** 対応（HUAWEI MediaPad M5 SHT-W09 / Kirin 960 で動くことを想定）
- **iPad / iPhone** 対応（SwiftUI、未署名IPA。入れ方は `ios/README.md`）
- 中身は **Rust**。Windows は `.exe`、Android は `.apk` をビルドする
- 現在のバージョンは **v1.0.0-beta.1**。配布ファイル名にもバージョンが入る:
  `kotori-call-v1.0.0-beta.1-windows-x64.exe` /
  `kotori-call-v1.0.0-beta.1-android-arm64.apk` / `kotori-call-v1.0.0-beta.1-ios.ipa`
  （GitHub Actions の Artifact 名も同じ形）。アプリ画面にも v1.0.0-beta.1 と表示される

### バージョンの付け方（SemVer）

[Semantic Versioning](https://semver.org/lang/ja/) で決める。

- **メジャー**（`2.0.0`）: 旧版と通話できない破壊的変更
  （シグナリング形式の変更など）。全員そろえて更新が必要な時
- **マイナー**（`1.1.0`）: 互換を保ったままの機能追加（TURN対応、ブラウザ版など）
- **パッチ**（`1.0.1`）: バグ修正のみ
- **beta**（`1.0.0-beta.1`）: 正式版の前。実機で通話・画面共有の成功が
  確認できたら beta を外して `1.0.0` にする

バージョンの正は `Cargo.toml` の workspace version。Android の
versionName・iOS の MARKETING_VERSION・アプリ内表示・配布ファイル名は
これにそろえる（ズレは `version_consistency` テストで CI が落とす）。
なお iOS の MARKETING_VERSION は Apple の制約で数字とドットのみのため
`1.0.0` とし、beta 表記はアプリ内表示とファイル名で出す。
- サーバー代をかけない **P2P mesh WebRTC**（少人数の友達同士向け）

> **現在の状態**
> シグナリング接続・WebRTC P2P mesh の音声通話（Opus 48kHzモノラル/32kbps）・
> 画面共有（H.264、最大60fps）まで実装済みです。Windows はマイク/スピーカー/画面取得と
> 相手画面の表示、Android はマイク/スピーカー/MediaProjection 画面取得と相手画面表示まで
> 配線済みです。ただし **実機（Windows PC / MediaPad M5）での通話確認はまだ**です。
> 詳しくは下の「実装済み / 未実装」を参照。

## 使い方

### インターネット越しの友達と話す（ログイン不要モード・既定）

アカウント登録もメールアドレスもポート開放も要りません。

1. 部屋を作る人が表示名を入れて「🐦 部屋を作る」を押す
   （推測できない20文字の秘密コードが自動生成されます）
2. 「招待文をコピー」して友達に送る
3. 友達は招待文を貼り付けて「部屋に入る」だけ

接続情報（SDP / ICE）だけが公開 MQTT ブローカー
（EMQX `broker.emqx.io`、ログイン不要）を経由し、音声・画面は
WebRTC で直接届きます。注意:

- 公開ブローカーは学習・テスト用で**稼働保証がありません**。
  つながらない時は時間をおいて試すか、下の Tailscale / LAN 方式を使ってください
- 部屋コードが鍵です。**招待文は友達以外に渡さない**でください
  （トピック名を知る人は接続情報を見られます）
- 直接つながらない NAT 同士では、無料公開 TURN（Metered Open Relay、
  登録不要の静的認証方式）経由で中継します。声・画面は暗号化されたまま
  中継されますが、公開サーバーのため稼働保証はありません

### 予備方式: Tailscale / 同じWi-Fi（LAN）

全員が [Tailscale](https://tailscale.com/download) にログインして同じ tailnet に
入れる場合は、Windows の「予備の接続方法（通常は使わない）」→「🏠 LANで作る（同じWi-Fi内専用）」で内蔵サーバー方式も使えます
（ポート開放は不要）。同じ Wi-Fi 内なら LAN の接続先でも入れます。

### 部屋を作る（ホスト）

- **Windows / Android / iPad 共通**: 表示名を入れて「🐦 部屋を作る」を押すだけ。
  ログイン不要モードで秘密コードが自動生成され、招待文をコピーして友達に送れます
- **Windows の予備方式**: 画面下の「予備の接続方法（通常は使わない）」内の「🏠 LANで作る（同じWi-Fi内専用）」は内蔵シグナリングサーバー
  （ポート8080）で部屋を作ります。Tailscale IPが見つかれば招待文はそちらに
  なります（初回はWindowsファイアウォールの許可が必要）

### 部屋に入る（友達）

1. 招待文を丸ごと貼る（「招待文を貼り付け」でサーバーとコードが自動入力）か、サーバーURLと**ルームコード**、表示名を入れて「部屋に入る」（最大8人）
2. マイクで話す。画面を共有したい人は「画面を共有」を押す

マイクは起動時（Windows）／入室時（Android・iPad）に実際に開いて確認します。
使えない場合は理由と直し方（Windows: 設定 > プライバシーとセキュリティ >
マイク）が画面に出ます。画面共有も開始に失敗したら理由を表示し、
共有中は送信フレーム数で実際に送れているか確認できます。

アカウント登録は不要です。コードを知っている人だけが入れる形です。
別途サーバーを立てたい場合は下記「シグナリングサーバー」も使えます（全員が同じサーバーを指定）。

### ブラウザ版（iPad / 友達向け、インストール・署名不要）

`web/index.html` が単一ファイルのブラウザ版です。Windows / Android / iPad
アプリと同じ部屋（ログイン不要MQTT・20文字コード・招待文）に入れます。
表示名を入れて「🐦 部屋を作る」か、招待文を貼って「部屋に入る」だけです。
招待リンク（`?code=…`）でも開けます。

- 音声通話・ミュート・発話表示・マイクメーター・画面共有の**受信**・
  自動再接続に対応（最大8人、TURN中継もアプリ版と同じ）
- 画面共有の**送信**は `getDisplayMedia` 対応ブラウザ（PCのChrome/Edge等）
  のみ。iPad Safari では送信できないため、その旨を画面に表示します
  （受信と音声は使えます）
- 外部CDN依存なし（MQTT over WebSocketも自前実装）。HTTPSで配信すれば
  そのまま動きます（マイク権限のためHTTPS必須）

公開方法の例:

- **GitHub Pages**: リポジトリの Settings → Pages → Source を
  「Deploy from a branch」、Branch を `main` / `/ (root)` にすると
  `https://aodayo1135.github.io/kotori-call/web/` で開けます
  （この設定はリポジトリ所有者の手作業です）
- ローカル確認: `python3 -m http.server -d web 8000` で
  `http://localhost:8000/`（localhostはマイク権限OK）

## アーキテクチャ

```
┌─────────────┐   WebSocket (Join / SDP・ICE中継のみ)   ┌──────────────────┐
│ Windows app │ ─────────────────────────────────────▶ │ kotori-signaling │
│ (egui)      │ ◀───────────────────────────────────── │ (tokio + axum)   │
└──────┬──────┘                                        └────────┬─────────┘
       │  WebRTC P2P mesh（音声Opus / 画面映像を直接やり取り）   │
       │                                                        │
┌──────┴──────┐                                        ┌────────┴─────────┐
│ Android app │ ─────────────────────────────────────▶ │  同じサーバー     │
│ (Kotlin薄皮)│                                        └──────────────────┘
└─────────────┘
```

- **音声・映像はサーバーを通らない**（P2P）。サーバーは入室と接続情報の中継だけなので非常に軽く、小さなVPS 1台で十分です
- 人数が増えると各自の上り帯域が人数分必要になるため、**最大8人**（友達同士の想定）に制限しています
- 音声は **Opus 48kHz モノラル / 32kbps** で、会話には十分で軽い設定です
- 画面映像は **H.264（OpenH264、ScreenContentRealTime）**。VP8 より Windows/Android とも
  再生側ハードウェアデコード対応が広く、弱い端末でも受け側が軽いため選びました。
  送信はプロファイルのビットレート/解像度へ縮小してからエンコードします
- ICE は既定で公開 STUN + 無料公開 TURN（Metered Open Relay、UDP/TCP/TLS
  80/443）を使います。直接つながる相手とは P2P、つながらない場合だけ
  TURN 中継になります。ICE が失敗したら自動で張り直し（ICE restart）を試みます

### 画面共有と60fps上限

- 画面共有は**最大60fps**で頭打ちにします。60fpsしか出ないPCにそれ以上の負荷をかけません
- 端末の余裕に応じて自動で落とします（`crates/kotori-core` の `AdaptiveController`）:
  - 余裕のあるPC: 1920x1080 / 60fps
  - 60fpsしか出ないPC・MediaPad M5: **1280x720 / 60fps** から開始
  - 苦しくなったら: 720p/30fps → 540p/15fps へ段階的に低下、回復したらゆっくり戻す
- ユーザーが手動で 30fps / 60fps の上限を選ぶこともできます（60を超える指定は切り捨て）

### Android の構成について（なぜ Kotlin の薄皮があるのか）

Android では、マイク権限・画面共有の同意（MediaProjection）・前面サービスなどは
Android のAPIを Kotlin/Java から呼ぶ必要があります。そのため:

- `android/` … Kotlin の最小シェル（権限・同意画面・前面サービス・素のViewのUIのみ。Composeは使わず軽量に）
- `crates/kotori-android/` … Rust コア（`.so`）。通話ロジックはこちらに置き、JNIで橋渡しします

- **minSdk 28 = Android 9**、対象は **arm64-v8a のみ**（MediaPad M5 の Kirin 960 向け。APKを軽くするため）
- compileSdk / targetSdk は 34。Android 14+ の前面サービス種別権限も宣言済みです

## ディレクトリ構成

```
kotori-call/
├── crates/
│   ├── kotori-protocol/   # 共通プロトコル（ルームコード、Join/SDP/ICE、状態）+ テスト
│   ├── kotori-core/       # 適応プロファイル制御、セッション状態機械 + テスト
│   ├── kotori-client/     # シグナリング接続 + WebRTC mesh + Opus/H.264 コーデック
│   ├── kotori-signaling/  # WebSocketシグナリングサーバー（部屋管理 + 中継）
│   └── kotori-android/    # Android用Rustコア（cdylib / JNI）
├── apps/
│   └── kotori-windows/    # Windows 11クライアント（egui、cpal/scrapはfeature）
├── android/               # Androidアプリ（Kotlin最小シェル、Gradle）
├── web/                   # ブラウザ版（単一HTML、署名・インストール不要）
└── .github/workflows/     # Windows .exe / Android .apk のCIビルド
```

## ビルド方法

### 共通（チェックとテスト）

```sh
cargo test        # protocol / core / signaling のテスト
cargo clippy --all-targets
```

### シグナリングサーバー

```sh
cargo run --release -p kotori-signaling
# 環境変数 PORT でポート変更可（既定 8080）。GET /healthz, WS /ws
```

本番公開時は Caddy 等のリバースプロキシの後ろに置き、`wss://` で公開してください。

### Windows (.exe)

Windows 上、または GitHub Actions（`build-windows.yml`）で:

```sh
cargo build --release -p kotori-windows --features audio,screen
# 生成物: target/release/kotori-call.exe
# CIでは kotori-call-v1.0.0-beta.1-windows-x64.exe にリネームして配布する
```

- `audio` feature: マイク/スピーカー（cpal）
- `screen` feature: 画面キャプチャ（scrap）

### Android (.apk)

必要なもの: JDK 17、Android SDK（platform 34 / build-tools 34）、NDK r26、Rust、`cargo-ndk`

```sh
rustup target add aarch64-linux-android
cargo install cargo-ndk --locked

# NDK の場所を指す（例。自分の環境の NDK r26 のパスに合わせる）
export ANDROID_NDK_HOME="$HOME/Android/Sdk/ndk/26.1.10909125"

# 1) Rustコアを .so にして jniLibs へ配置
#    --platform 28 は Android 9 (API 28 = MediaPad M5) 向けに必須。
#    省略すると新しい API 向けにビルドされ、Android 9 で読み込めない。
cargo ndk -t arm64-v8a --platform 28 -o android/app/src/main/jniLibs \
  build --release -p kotori-android

# 2) libc++_shared.so を同梱する（必須）
#    Rustコアは C++ コード経由で libc++_shared.so に動的リンクされるが、
#    これは Android システムに無い。同梱しないと実機で
#    dlopen failed: library "libc++_shared.so" not found になる。
LIBCXX="$(find "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt" \
  -path '*sysroot/usr/lib/aarch64-linux-android/libc++_shared.so' | head -n 1)"
cp "$LIBCXX" android/app/src/main/jniLibs/arm64-v8a/libc++_shared.so

# 3) APKをビルド
gradle -p android assembleDebug
# 生成物: android/app/build/outputs/apk/debug/app-debug.apk
# CI（scripts/build-android.sh）では kotori-call-v1.0.0-beta.1-android-arm64.apk も作る
```

注意:

- Gradle Wrapper（`gradlew`）はまだ同梱していません。手元では Android Studio で `android/` を開くか、一度 `gradle wrapper` を実行して生成してください。CI（`build-android.yml`）では Gradle 8.7 を直接使ってビルドします
- デバッグAPKはそのまま MediaPad M5 にインストールして試せます。リリース配布時は署名鍵の用意が必要です

## 実装済み / 未実装

### 実装済み

- [x] 共通プロトコル（ルームコード検証・生成、Join/Leave、SDP/ICE中継、ミュート/共有状態）＋単体テスト
- [x] シグナリングサーバー（部屋管理、最大8人、同じ部屋内でのみ中継、状態通知）＋単体テスト
- [x] クライアント側シグナリング接続＋セッション状態機械（後から入った側が offer）
- [x] WebRTC P2P mesh（最大8人）。音声 Opus 48kHzモノラル/32kbps、画面 H.264 最大60fps
- [x] 適応型画面共有プロファイル（1080p60→720p60→720p30→540p15、60fps絶対上限）＋単体テスト
- [x] 「部屋を作る」: コード自動生成＋大きく表示＋招待文コピー（Windows/Android）。
      Windowsはシグナリングサーバー内蔵ホスト（8080）。Tailscale IPを自動検出して
      招待文をポート開放不要の接続先にする（無ければLAN内向け表示＋Tailscale案内）
- [x] 発話検出の表示: 自分と相手の音量から判定し、話している人を
      Windows/Android の参加者表示で 🟢🎙 表示（短い無音では消えない保持付き）
- [x] Windows: egui UI、cpal マイク/スピーカー、scrap 画面キャプチャ、相手画面表示、参加者一覧
- [x] Android: Kotlinシェル（権限、MediaProjection同意、前面サービス）、AudioRecord/AudioTrack、
      VirtualDisplay→ImageReader 画面取得、相手画面表示、JNI で Rust コアへ接続
- [x] 統合テスト: 実シグナリングサーバー経由で2クライアント入室・状態通知・
      音声/画面フレーム送受信（UDP が使える環境＝CI で実行）
- [x] GitHub Actions（Windows .exe / Android .apk / CIチェック）
- [x] 自動再接続: シグナリングが切れたら同じ部屋へ自動で再入室（1→2→4→8→15秒間隔、
      ミュート/共有状態も伝え直す）。Wi-Fiの瞬断やホスト再起動でも入り直し不要
- [x] 招待文まるごと貼り付け: 招待文を貼るだけでサーバーURLとルームコードを自動入力
      （Windows/Android/iPad）
- [x] マイク音量メーター: 自分の声の大きさをバー表示（ミュート中は0）。
      マイクが届いているか話す前に目で確認できる
- [x] Tailscaleインストールボタン（Windows: winget→公式DL、Android/iOS: ストア。
      接続済み検出時は「接続済み」表示に切替）
- [x] iPad/iPhone版（SwiftUI＋RustコアC ABI、部屋作成/入室・ミュート・発話表示・
      相手画面表示・音声配線。画面共有の送信はReplayKit拡張が別途必要で未配線）

### 未実装・未検証（正直なところ）

- [ ] **実機未検証**: Windows PC / MediaPad M5 / iPad 実機での通話・画面共有はまだ確認できていません
- [ ] iOS未署名IPAは通常のiPadにそのまま入らない（AltStore等での再署名か開発者署名が必要）
- [x] TURN サーバー対応（無料公開 TURN を既定に含む。稼働保証なし）
- [ ] エコーキャンセル、ノイズ抑制
- [ ] 適応プロファイルの実測フィードバック（現在は手動fps上限＋初期プロファイル中心。
      CPU/実測fpsを見て自動で上下させる配線は未了）
- [ ] Android のリリース署名、Windows 実行ファイルの署名

## 次のステップ

1. **実機確認**: 60fpsしか出ないWindows PCと MediaPad M5 実機で通話・画面共有を試し、
   発熱・バッテリー・フレーム落ちを見ながらプロファイルの閾値を調整する
2. **TURN サーバー**: 既定で無料公開 TURN（Metered Open Relay）を使います。稼働保証はないので、安定運用したい場合は coturn 等の自前 TURN や有料 TURN への差し替えを検討してください
3. **適応制御の配線**: 実測fps/CPUを見てプロファイルを自動で上下させる
4. **リリース署名と配布**: Android リリース署名、Windows 実行ファイルの署名（任意）

## ライセンス

MIT OR Apache-2.0
