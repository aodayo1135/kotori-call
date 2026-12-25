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

run_logged gradle -p android assembleDebug --stacktrace
APK="android/app/build/outputs/apk/debug/app-debug.apk"
ls -lh "$APK"
# apk の中に arm64 の .so が入っているか最終検証（実機バグの再発防止）
if ! unzip -l "$APK" | grep -q "lib/arm64-v8a/libkotori_android.so"; then
  echo "::error::apk 内に lib/arm64-v8a/libkotori_android.so がありません"
  unzip -l "$APK" | grep -i "lib/" || true
  exit 1
fi
echo "OK: apk contains lib/arm64-v8a/libkotori_android.so"
unzip -l "$APK" | grep "lib/arm64-v8a/"
