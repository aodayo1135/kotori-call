#!/usr/bin/env bash
# Kotori Call iOS/iPadOS 未署名IPAビルド（macOS 専用）。
#
#   1. Rust コア（crates/kotori-ios）を aarch64-apple-ios 向け staticlib 化
#   2. xcodebuild archive（署名なし）
#   3. Payload/KotoriCall.app を zip して .ipa 化
#
# ⚠️ 未署名IPAは通常のiPad/iPhoneにはそのまま入りません。
#    AltStore / SideStore での再署名か、Apple Developer の開発者署名が
#    別途必要です（ios/README.md 参照）。
set -euo pipefail

if [ "$(uname -s)" != "Darwin" ]; then
  echo "error: このスクリプトは macOS（Xcode 必須）で実行してください" >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

TARGET="aarch64-apple-ios"
BUILD_DIR="$SCRIPT_DIR/build"
ARCHIVE_PATH="$BUILD_DIR/KotoriCall.xcarchive"
IPA_PATH="$BUILD_DIR/KotoriCall-unsigned.ipa"

# 1. Rust staticlib（libkotori_ios.a）
if command -v rustup >/dev/null 2>&1; then
  rustup target add "$TARGET"
fi
# C依存（opus / openh264）の cc ビルドに最低OSを伝える。
export IPHONEOS_DEPLOYMENT_TARGET="16.0"
CARGO_TARGET_DIR="$REPO_ROOT/target" cargo build --release --manifest-path crates/kotori-ios/Cargo.toml --target "$TARGET"
test -f "target/$TARGET/release/libkotori_ios.a"

# アイコンPNGはリポジトリに置かないのでビルド時に生成
ICON="$SCRIPT_DIR/KotoriCall/Assets.xcassets/AppIcon.appiconset/AppIcon-1024.png"
if [ ! -f "$ICON" ]; then swift "$SCRIPT_DIR/make-icon.swift" "$ICON"; fi

# 2. Xcode archive（署名なし）
rm -rf "$ARCHIVE_PATH"
xcodebuild archive \
  -project "$SCRIPT_DIR/KotoriCall.xcodeproj" \
  -scheme KotoriCall \
  -configuration Release \
  -destination "generic/platform=iOS" \
  -archivePath "$ARCHIVE_PATH" \
  CODE_SIGNING_ALLOWED=NO \
  CODE_SIGNING_REQUIRED=NO \
  CODE_SIGN_IDENTITY=""

APP_PATH="$ARCHIVE_PATH/Products/Applications/KotoriCall.app"
test -d "$APP_PATH"

# 3. 未署名IPA化（Payload/ に .app を入れて zip）
rm -rf "$BUILD_DIR/Payload" "$IPA_PATH"
mkdir -p "$BUILD_DIR/Payload"
cp -R "$APP_PATH" "$BUILD_DIR/Payload/"
ditto -c -k --sequesterRsrc --keepParent "$BUILD_DIR/Payload" "$IPA_PATH"
rm -rf "$BUILD_DIR/Payload"

echo "built: $IPA_PATH"
echo "⚠️ 未署名IPAです。通常のiPadにはそのまま入りません（AltStore等での再署名が必要）。"
