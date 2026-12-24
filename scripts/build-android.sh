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
export CMAKE_TOOLCHAIN_FILE="$ANDROID_NDK_HOME/build/cmake/android.toolchain.cmake"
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

run_logged cargo ndk -t arm64-v8a -o android/app/src/main/jniLibs build --release -p kotori-android

run_logged gradle -p android assembleDebug --stacktrace
ls -lh android/app/build/outputs/apk/debug/app-debug.apk
