#!/usr/bin/env bash
# Builds crates/mterm-ffi and generates Kotlin and Swift UniFFI bindings for mobile production builds.
# Usage: scripts/build-mobile-ffi.sh [android] [ios]
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="/opt/homebrew/opt/rustup/bin:$HOME/.cargo/bin:$PATH"
if [[ -z "${ANDROID_HOME:-}" && -d /opt/homebrew/share/android-commandlinetools ]]; then
  export ANDROID_HOME=/opt/homebrew/share/android-commandlinetools
fi
if [[ -z "${ANDROID_NDK_HOME:-}" && -d "${ANDROID_HOME:-}/ndk" ]]; then
  export ANDROID_NDK_HOME="$(ls -1d "$ANDROID_HOME"/ndk/* 2>/dev/null | sort -V | tail -n 1)"
fi

targets=("$@")
if [[ ${#targets[@]} -eq 0 ]]; then
  if command -v cargo-ndk >/dev/null; then targets+=(android); fi
  if [[ "$(uname)" == Darwin ]]; then targets+=(ios); fi
fi
if [[ ${#targets[@]} -eq 0 ]]; then
  echo "Android needs cargo-ndk and the Android NDK, iOS needs a Mac with Xcode." >&2
  exit 1
fi

generate() {
  cargo run -p mterm-ffi --bin uniffi-bindgen -- generate --library "$1" --language "$2" --no-format --out-dir "$3"
}

for target in "${targets[@]}"; do
  case "$target" in
    android)
      rustup target add aarch64-linux-android x86_64-linux-android
      cargo ndk -t arm64-v8a -t x86_64 --platform 35 -o android/app/src/main/jniLibs \
        build --release -p mterm-ffi --lib
      generate target/aarch64-linux-android/release/libmterm_ffi.so kotlin android/app/src/main/java
      ;;
    ios)
      rustup target add aarch64-apple-ios aarch64-apple-ios-sim
      headers=target/ios-headers
      mkdir -p "$headers" ios/MobileTerm/Generated
      for triple in aarch64-apple-ios aarch64-apple-ios-sim; do
        IPHONEOS_DEPLOYMENT_TARGET=26.0 cargo build --release -p mterm-ffi --lib --target "$triple"
      done
      generate target/aarch64-apple-ios/release/libmterm_ffi.a swift "$headers"
      mv "$headers/mterm_ffi.swift" ios/MobileTerm/Generated/
      mv "$headers/mterm_ffiFFI.modulemap" "$headers/module.modulemap"
      rm -rf ios/MobileTermFFI.xcframework
      xcodebuild -create-xcframework \
        -library target/aarch64-apple-ios/release/libmterm_ffi.a -headers "$headers" \
        -library target/aarch64-apple-ios-sim/release/libmterm_ffi.a -headers "$headers" \
        -output ios/MobileTermFFI.xcframework
      ;;
    *)
      echo "unknown target: $target" >&2
      exit 1
      ;;
  esac
done
