#!/usr/bin/env bash
# Kotori Call Android (.apk) build for GitHub Actions ubuntu-latest.
# Uses the runner's preinstalled Android SDK (no setup-android action).
set -euo pipefail

NDK_VERSION="${NDK_VERSION:-26.1.10909125}"
export ANDROID_SDK_ROOT="${ANDROID_SDK_ROOT:-${ANDROID_HOME:-/usr/local/lib/android/sdk}}"
export ANDROID_HOME="$ANDROID_SDK_ROOT"
SDKMANAGER="$ANDROID_SDK_ROOT/cmdline-tools/latest/bin/sdkmanager"
if [ ! -x "$SDKMANAGER" ]; then
  SDKMANAGER="$(command -v sdkmanager)"
fi
echo "ANDROID_SDK_ROOT=$ANDROID_SDK_ROOT"
echo "sdkmanager=$SDKMANAGER"

yes | "$SDKMANAGER" --licenses >/dev/null || true
"$SDKMANAGER" "platforms;android-34" "build-tools;34.0.0" "ndk;${NDK_VERSION}"
export ANDROID_NDK_HOME="$ANDROID_SDK_ROOT/ndk/${NDK_VERSION}"
export NDK_HOME="$ANDROID_NDK_HOME"

cargo install cargo-ndk --locked

# opus (audiopus_sys) は CMake でビルドされるため、Android ツールチェーンを明示する
# （指定しないとホスト向けにビルドされて arm64 リンクで失敗する）。
# NDK toolchain は環境変数ではなく CMake 変数 ANDROID_ABI を見る。
# 既定だと armv7 になり aarch64 と衝突するので、ラッパーで固定する。
cat > /tmp/kotori-android-toolchain.cmake <<EOF
set(ANDROID_ABI arm64-v8a)
set(ANDROID_PLATFORM android-28)
include("$ANDROID_NDK_HOME/build/cmake/android.toolchain.cmake")
EOF
export CMAKE_TOOLCHAIN_FILE=/tmp/kotori-android-toolchain.cmake
export ANDROID_ABI="arm64-v8a"
export ANDROID_PLATFORM="android-28"
export CMAKE_POLICY_VERSION_MINIMUM="3.5"

# 失敗時に原因が Actions の注釈で見えるよう、末尾を ::error:: で出す
run_logged() {
  local log
  log="$(mktemp)"
  if ! "$@" >"$log" 2>&1; then
    tail -n 60 "$log"
    while IFS= read -r line; do
      echo "::error::$line"
    done < <(grep -iE 'error|failed|undefined|not found|no such' "$log" | tail -n 30)
    return 1
  fi
  tail -n 20 "$log"
}

# rust-cache に残った古い CMake キャッシュ（armv7 既定）が ABI を固定するため消す
rm -rf target/aarch64-linux-android/release/build/audiopus_sys*
run_logged cargo ndk -t arm64-v8a --platform 28 -o android/app/src/main/jniLibs build --release -p kotori-android

# .so が本当に置かれたか確認（無いまま apk を作ると実機で「未同梱」になる）
SO_PATH="android/app/src/main/jniLibs/arm64-v8a/libkotori_android.so"
if [ ! -s "$SO_PATH" ]; then
  echo "::error::$SO_PATH がありません。cargo-ndk の出力先を確認してください"
  find android/app/src/main/jniLibs -type f || true
  exit 1
fi
ls -lh "$SO_PATH"

# WebRTC/OpenH264 等の C++ コードが libc++_shared.so に動的リンクされる。
# これは Android システムに無いので apk へ同梱しないと実機で
# dlopen failed: library "libc++_shared.so" not found になる（実機バグ）。
# 静的リンク化は依存クレート側のビルド設定に踏み込むため、同梱で確実に直す。
JNILIBS_DIR="android/app/src/main/jniLibs/arm64-v8a"
LIBCXX_SRC="$(find "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt" -path '*sysroot/usr/lib/aarch64-linux-android/libc++_shared.so' | head -n 1)"
if [ -z "$LIBCXX_SRC" ] || [ ! -s "$LIBCXX_SRC" ]; then
  echo "::error::NDK 内に aarch64 用 libc++_shared.so が見つかりません"
  find "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt" -name 'libc++_shared.so' || true
  exit 1
fi
cp "$LIBCXX_SRC" "$JNILIBS_DIR/libc++_shared.so"
ls -lh "$JNILIBS_DIR/"

# 同梱 .so の NEEDED 依存を全部洗い出し、apk 同梱でも Android システム
# ライブラリでもないものがあれば CI を落とす（依存漏れの再発防止）。
READELF="$(find "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt" -name 'llvm-readelf' -type f | head -n 1)"
if [ -z "$READELF" ]; then
  READELF="$(command -v readelf || true)"
fi
if [ -z "$READELF" ]; then
  echo "::error::readelf が見つからず NEEDED 依存を検証できません"
  exit 1
fi
# Android 9 (API 28) のシステム側で解決できる公開ライブラリ
SYSTEM_LIBS=" libc.so libm.so libdl.so liblog.so libandroid.so libz.so \
libEGL.so libGLESv1_CM.so libGLESv2.so libGLESv3.so libOpenSLES.so \
libmediandk.so libaaudio.so libvulkan.so libjnigraphics.so libstdc++.so \
libcamera2ndk.so libneuralnetworks.so ld-android.so "
MISSING=0
for so in "$JNILIBS_DIR"/*.so; do
  echo "== $so NEEDED:"
  for need in $("$READELF" -d "$so" | sed -n 's/.*(NEEDED).*\[\(.*\)\].*/\1/p'); do
    if [ -f "$JNILIBS_DIR/$need" ]; then
      echo "  $need (同梱)"
    elif [[ "$SYSTEM_LIBS" == *" $need "* ]]; then
      echo "  $need (Androidシステム)"
    else
      echo "::error::$so が必要とする $need が同梱されておらず、Androidシステムにもありません"
      MISSING=1
    fi
  done
done
if [ "$MISSING" -ne 0 ]; then
  exit 1
fi
echo "OK: all NEEDED libraries are bundled or system libraries"

# ---- 署名鍵（上書きインストール対策）----
# 公開リポジトリに秘密鍵は置かない。GitHub Actions Secrets に登録した
# base64 の keystore をここで復元して Gradle へ渡す（詳細 android/README.md）。
# ワークフロー側で次の env を渡すこと:
#   KOTORI_KEYSTORE_BASE64 / KOTORI_KEYSTORE_PASSWORD /
#   KOTORI_KEY_ALIAS / KOTORI_KEY_PASSWORD
# Secrets 未登録の間は従来どおり自動生成デバッグ鍵になり、ビルドごとに
# 署名が変わる＝更新時に旧版のアンインストールが必要になる。
if [ -n "${KOTORI_KEYSTORE_BASE64:-}" ]; then
  KEYSTORE_TMP="$(mktemp "${RUNNER_TEMP:-/tmp}/kotori-signing.XXXXXX.keystore")"
  chmod 600 "$KEYSTORE_TMP"
  # 改行入り base64 でも読めるよう空白を除いて復元する
  printf '%s' "$KOTORI_KEYSTORE_BASE64" | tr -d '[:space:]' | base64 -d >"$KEYSTORE_TMP"
  if [ ! -s "$KEYSTORE_TMP" ]; then
    echo "::error::KOTORI_KEYSTORE_BASE64 を復元できませんでした。Secrets の登録内容を確認してください"
    exit 1
  fi
  export KOTORI_KEYSTORE_PATH="$KEYSTORE_TMP"
  trap 'rm -f "$KEYSTORE_TMP"' EXIT
  echo "OK: 固定署名鍵で署名します（上書きインストール可能）"
else
  echo "::warning::署名鍵 Secrets（KOTORI_KEYSTORE_BASE64）が未登録です。ビルドごとに署名が変わり、更新時は旧版のアンインストールが必要になります。android/README.md を参照してください"
fi
# versionCode はバージョン由来の土台（v1.0.0-beta.1 → 10000）に CI 実行番号を
# 足して単調に上げる（古い apk の誤インストール防止・上書き可能）。
# バージョンを上げたら土台も上げること（build.gradle.kts の既定値と一致）。
if [ -n "${GITHUB_RUN_NUMBER:-}" ]; then
  export KOTORI_VERSION_CODE="$((10000 + GITHUB_RUN_NUMBER))"
fi

run_logged gradle -p android assembleDebug --stacktrace
APK="android/app/build/outputs/apk/debug/app-debug.apk"
ls -lh "$APK"
# 署名証明書の指紋をログに出す。毎回同じ値なら署名が固定できている証拠で、
# 変わっていたら上書きできないので配る前に気付ける。
APKSIGNER="$(find "$ANDROID_SDK_ROOT/build-tools" -name apksigner -type f 2>/dev/null | sort | tail -n 1)"
if [ -n "$APKSIGNER" ]; then
  echo "== APK signing certificate:"
  "$APKSIGNER" verify --print-certs "$APK" | grep -iE 'SHA-256 digest|Signer #1 certificate DN' || true
else
  echo "::warning::apksigner が見つからず署名指紋を確認できませんでした"
fi
# apk の中に arm64 の .so が入っているか最終検証（実機バグの再発防止）
if ! unzip -l "$APK" | grep -q "lib/arm64-v8a/libkotori_android.so"; then
  echo "::error::apk 内に lib/arm64-v8a/libkotori_android.so がありません"
  unzip -l "$APK" | grep -i "lib/" || true
  exit 1
fi
echo "OK: apk contains lib/arm64-v8a/libkotori_android.so"
# libc++_shared.so も apk 内にあるか最終検証（実機 dlopen バグの再発防止）
if ! unzip -l "$APK" | grep -q "lib/arm64-v8a/libc++_shared.so"; then
  echo "::error::apk 内に lib/arm64-v8a/libc++_shared.so がありません"
  unzip -l "$APK" | grep -i "lib/" || true
  exit 1
fi
echo "OK: apk contains lib/arm64-v8a/libc++_shared.so"
unzip -l "$APK" | grep "lib/arm64-v8a/"
# 配布ファイル名にバージョンを入れる（例: kotori-call-v1.0.0-beta.1-android-arm64.apk）。
# バージョンは Cargo.toml の workspace version が正。旧ワークフローが
# app-debug.apk を拾う間はそちらも残す（中身は同一）。
KOTORI_VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n 1)"
if [ -z "$KOTORI_VERSION" ]; then
  echo "::error::Cargo.toml からバージョンを読めませんでした"
  exit 1
fi
VERSIONED_APK="android/app/build/outputs/apk/debug/kotori-call-v${KOTORI_VERSION}-android-arm64.apk"
cp "$APK" "$VERSIONED_APK"
ls -lh "$VERSIONED_APK"
echo "OK: versioned apk: $VERSIONED_APK"
