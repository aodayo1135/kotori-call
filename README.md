# Kotori Call

友達と軽く話すための、小さくて軽い通話＋画面共有アプリ（Discord の通話・画面共有を再現する方向で開発中）。

- **Windows 11** 対応（60fpsしか出ないPCでも無理をしない設計）
- **Android 9** 対応（HUAWEI MediaPad M5 SHT-W09 / Kirin 960 で動くことを想定）
- 中身は **Rust**。Windows は `.exe`、Android は `.apk` をビルドする
- サーバー代をかけない **P2P mesh WebRTC**（少人数の友達同士向け）

> ⚠️ **現在の状態（正直なところ）**
> これは初期スキャフォールド（土台）です。**音声・画面映像の転送はまだ動作しません。**
> 動くのは「シグナリングサーバー（部屋管理＋SDP/ICE中継）」「共通プロトコルとそのテスト」
> 「適応型の画面共有プロファイル制御」「Windows/Android のUIシェル」までです。
> WebRTC のメディア接続は次のステップで実装します。詳しくは下の「実装済み / 未実装」を参照。

## 使い方（完成形のイメージ）

1. 誰かがアプリで部屋を作り、表示された**ルームコード**（例: `KOTORI`）を友達に伝える
2. 友達は同じコードを入力して入室する（最大8人）
3. マイクで話す。画面を共有したい人は「画面を共有」を押す

アカウント登録は不要にする方針です。コードを知っている人だけが入れる形を想定しています。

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
- 音声は **Opus 48kHz モノラル / 32kbps** 想定で、会話には十分で軽い設定です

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
│   ├── kotori-core/       # 適応プロファイル制御、メディア境界trait + テスト
│   ├── kotori-signaling/  # WebSocketシグナリングサーバー（部屋管理 + 中継）
│   └── kotori-android/    # Android用Rustコア（cdylib / JNI）
├── apps/
│   └── kotori-windows/    # Windows 11クライアント（egui、cpal/scrapはfeature）
├── android/               # Androidアプリ（Kotlin最小シェル、Gradle）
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
```

- `audio` feature: マイク/スピーカー（cpal）
- `screen` feature: 画面キャプチャ（scrap）

### Android (.apk)

必要なもの: JDK 17、Android SDK（platform 34 / build-tools 34）、NDK r26、Rust、`cargo-ndk`

```sh
rustup target add aarch64-linux-android
cargo install cargo-ndk --locked

# 1) Rustコアを .so にして jniLibs へ配置
cargo ndk -t arm64-v8a -o android/app/src/main/jniLibs \
  build --release -p kotori-android

# 2) APKをビルド
gradle -p android assembleDebug
# 生成物: android/app/build/outputs/apk/debug/app-debug.apk
```

注意:

- Gradle Wrapper（`gradlew`）はまだ同梱していません。手元では Android Studio で `android/` を開くか、一度 `gradle wrapper` を実行して生成してください。CI（`build-android.yml`）では Gradle 8.7 を直接使ってビルドします
- デバッグAPKはそのまま MediaPad M5 にインストールして試せます。リリース配布時は署名鍵の用意が必要です

## 実装済み / 未実装

### 実装済み

- [x] 共通プロトコル（ルームコード検証・生成、Join/Leave、SDP/ICE中継、ミュート/共有状態）＋単体テスト
- [x] シグナリングサーバー（部屋管理、最大8人、同じ部屋内でのみ中継、状態通知）＋単体テスト
- [x] 適応型画面共有プロファイル（60fps上限、段階的な上下）＋単体テスト
- [x] Windows UIシェル（部屋コード入力、ミュート/共有トグル、fps上限選択）
- [x] マイク/画面キャプチャの境界コード（feature有効時。デバイス列挙・1フレーム取得まで）
- [x] Android Kotlinシェル（権限、MediaProjection同意、前面サービス、JNI疎通）
- [x] GitHub Actions（Windows .exe / Android .apk / CIチェック）

### 未実装（TODO）

- [ ] **WebRTC メディア転送そのもの**（音声・画面映像はまだ送れません）
- [ ] クライアント側のシグナリング接続（Windows/Android とも「入る」ボタンはUIのみ）
- [ ] Opus エンコード/デコード、映像エンコード（VP8/H.264）と解像度スケーリング
- [ ] Android の VirtualDisplay フレームを Rust へ渡す処理
- [ ] エコーキャンセル、ノイズ抑制、発話検出の表示

## 次のステップ

1. **WebRTC 実装**: `webrtc` クレート等でピア接続を作り、シグナリング経由で offer/answer/ICE を交換する。まず音声のみ → 次に画面共有トラック追加、の順が安全
2. **TURN サーバー**: 自宅回線同士では NAT の種類によって P2P が直接つながらない場合があります。その場合は coturn 等の TURN サーバーを1台用意し、ICE サーバー設定に追加する必要があります（STUN だけでは越えられない環境があります）
3. **実機確認**: 60fpsしか出ないWindows PCと MediaPad M5 実機で、発熱・バッテリー・フレーム落ちを見ながらプロファイルの閾値を調整する
4. **リリース署名と配布**: Android リリース署名、Windows 実行ファイルの署名（任意）

## ライセンス

MIT OR Apache-2.0
