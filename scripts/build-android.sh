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
cargo ndk -t arm64-v8a -o android/app/src/main/jniLibs build --release -p kotori-android

gradle -p android assembleDebug --stacktrace
ls -lh android/app/build/outputs/apk/debug/app-debug.apk
