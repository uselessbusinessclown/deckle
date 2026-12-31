#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
ANDROID_DIR="$ROOT_DIR/apps/android"
JNI_DIR="$ANDROID_DIR/app/src/main/jniLibs"
KOTLIN_OUT="$ANDROID_DIR/app/src/main/java"

mkdir -p "$JNI_DIR"

echo "==> Building libdeckle_ffi.so for arm64-v8a and armeabi-v7a via cargo-ndk..."
cargo ndk \
  -t arm64-v8a \
  -t armeabi-v7a \
  -o "$JNI_DIR" \
  build --manifest-path "$ROOT_DIR/Cargo.toml" -p deckle-ffi --release

echo "==> Generating UniFFI Kotlin bindings..."
cargo run --manifest-path "$ROOT_DIR/Cargo.toml" \
  -p deckle-ffi --features cli --bin uniffi-bindgen -- \
  generate \
  --library "$JNI_DIR/arm64-v8a/libdeckle_ffi.so" \
  --language kotlin \
  --out-dir "$KOTLIN_OUT"

echo "==> Done. Now build APK with: (cd apps/android && gradle assembleRelease)"
