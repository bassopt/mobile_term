# Building MobileTerm

```bash
# Run Rust unit tests
cargo test

# Android: build proot (run once, and after changing its pinned version)
scripts/build-proot.sh

# Build mobile Rust FFI libraries + Swift/Kotlin bindings
scripts/build-mobile-ffi.sh

# Build the Alpine images that ship inside the apps (not kept in git).
# "android" needs a connected arm64 device or emulator.
scripts/build-rootfs.sh ios android

# Regenerate dark icons
swift scripts/make-icons.swift

# iOS / iPadOS Release build
cd ios && xcodegen && xcodebuild -project MobileTerm.xcodeproj -scheme MobileTerm -configuration Release -sdk iphoneos build

# Android Release APK (uses ~/.android/mobileterm-release/signing.properties or ~/.android/guacrust-release/signing.properties)
cd android && ./gradlew assembleRelease
```

## Third-party software in the builds

- `proot` (GPL-2.0-or-later) with `talloc` (LGPL-3.0-or-later) is shipped in the Android app as a separate program. Its exact sources are pinned in `scripts/build-proot.sh`.
- The bundled images are Alpine packages under their own licenses; `apk info --license <package>` lists them.

Distributing a build means meeting those licenses, including offering the corresponding sources.
