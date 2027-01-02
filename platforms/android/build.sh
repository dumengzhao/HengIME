#!/usr/bin/env bash
# Build Android HengIME APK (pure Rust heng-core + C JNI + Kotlin IME)
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
ANDROID_DIR="$ROOT_DIR/platforms/android"
NDK_DIR="${ANDROID_NDK_HOME:-/Volumes/ssd/DMZ/AndroidSDK/ndk/30.0.14904198}"
HOST="$(uname -s | tr '[:upper:]' '[:lower:]')-x86_64"
CLANG="$NDK_DIR/toolchains/llvm/prebuilt/$HOST/bin/aarch64-linux-android24-clang"
LLVM_AR="$NDK_DIR/toolchains/llvm/prebuilt/$HOST/bin/llvm-ar"
GRADLE_BIN="${GRADLE_BIN:-/Volumes/ssd/DMZ/.gradle/wrapper/dists/gradle-8.11.1-bin/bpt9gzteqjrbo1mjrsomdt32c/gradle-8.11.1/bin/gradle}"
GRADLE_HOME_DIR="${GRADLE_USER_HOME:-/Volumes/ssd/DMZ/.gradle}"

echo "[android] 1/4 building precompiled mobile assets..."
"$ROOT_DIR/tools/build-mobile-assets.sh"

echo "[android] 2/4 cross-compiling libheng_core.so (aarch64-linux-android, pure Rust)..."
CC_aarch64_linux_android="$CLANG" AR_aarch64_linux_android="$LLVM_AR" \
cargo build --locked --release --no-default-features --target aarch64-linux-android -p heng-core \
  --manifest-path "$ROOT_DIR/Cargo.toml" \
  --config "target.aarch64-linux-android.linker=\"$CLANG\"" \
  --config 'target.aarch64-linux-android.rustflags=["-C", "link-arg=-Wl,-soname,libheng_core.so"]'

echo "[android] 3/4 staging libheng_core.so and mobile assets..."
mkdir -p "$ANDROID_DIR/app/src/main/jniLibs/arm64-v8a" "$ANDROID_DIR/app/src/main/assets"
cp "$ROOT_DIR/target/aarch64-linux-android/release/libheng_core.so" \
   "$ANDROID_DIR/app/src/main/jniLibs/arm64-v8a/libheng_core.so"
rm -rf "$ANDROID_DIR/app/src/main/assets/rime-shared"
cp -R "$ROOT_DIR/build/mobile-assets/rime-shared" "$ANDROID_DIR/app/src/main/assets/rime-shared"

echo "[android] 4/4 assembling APK & running JVM unit tests..."
VARIANT="${HENG_VARIANT:-Debug}"
"$GRADLE_BIN" --gradle-user-home "$GRADLE_HOME_DIR" -p "$ANDROID_DIR" "assemble$VARIANT" "test${VARIANT}UnitTest" --no-daemon

echo "[android] APK ready: $ANDROID_DIR/app/build/outputs/apk/ ($VARIANT)"
