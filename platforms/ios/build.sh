#!/usr/bin/env bash
# Build iOS HengIME (HengCore.xcframework + HengIME.app + HengKeyboard.appex)
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
IOS_DIR="$ROOT_DIR/platforms/ios"
CONFIG="${1:-Release}"

echo "[ios] 1/4 building precompiled mobile assets..."
"$ROOT_DIR/tools/build-mobile-assets.sh"

echo "[ios] 2/4 cross-compiling libheng_core.a (iphoneos + iphonesimulator, pure Rust)..."
cargo build --release --no-default-features --target aarch64-apple-ios -p heng-core --manifest-path "$ROOT_DIR/Cargo.toml"
cargo build --release --no-default-features --target aarch64-apple-ios-sim -p heng-core --manifest-path "$ROOT_DIR/Cargo.toml"

echo "[ios] 3/4 creating HengCore.xcframework & staging assets..."
mkdir -p "$IOS_DIR/HengCore/include" "$IOS_DIR/Frameworks" "$IOS_DIR/Resources"
cp "$ROOT_DIR/core/include/heng.h" "$IOS_DIR/HengCore/include/heng.h"
rm -rf "$IOS_DIR/Frameworks/HengCore.xcframework" "$IOS_DIR/Resources/rime-shared"
cp -R "$ROOT_DIR/build/mobile-assets/rime-shared" "$IOS_DIR/Resources/rime-shared"

xcodebuild -create-xcframework \
  -library "$ROOT_DIR/target/aarch64-apple-ios/release/libheng_core.a" \
  -headers "$IOS_DIR/HengCore/include" \
  -library "$ROOT_DIR/target/aarch64-apple-ios-sim/release/libheng_core.a" \
  -headers "$IOS_DIR/HengCore/include" \
  -output "$IOS_DIR/Frameworks/HengCore.xcframework"

echo "[ios] 4/4 headless xcodebuild ($CONFIG, iphoneos + iphonesimulator)..."
xcodebuild -project "$IOS_DIR/HengIME.xcodeproj" -scheme HengIME \
  -sdk iphoneos -configuration "$CONFIG" \
  -derivedDataPath "$IOS_DIR/build/DerivedData" \
  CODE_SIGNING_ALLOWED=NO build

xcodebuild -project "$IOS_DIR/HengIME.xcodeproj" -scheme HengIME \
  -sdk iphonesimulator -configuration Debug \
  -derivedDataPath "$IOS_DIR/build/DerivedData" \
  CODE_SIGNING_ALLOWED=NO build

echo "[ios] done: $IOS_DIR/build/DerivedData/Build/Products/${CONFIG}-iphoneos/HengIME.app"
