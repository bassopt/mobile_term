# MobileTerm — Alpine Linux Shell for iOS, iPadOS & Android

Native local Linux shell for iOS/iPadOS (SwiftUI + UIKit) and Android/Foldables (Kotlin + Jetpack Compose), sharing a Rust core (`mterm-terminal`, `mterm-runtime`, `mterm-ffi`) modeled on [GuacaRust](https://github.com/bassopt/GuacaRust) and inspired by iSH and Termux.

## Features

- **Alpine Linux 3.25**: the apps ship with a ready-made image (`bash`, `zsh` with completion, suggestions and highlighting, `git`, `vim`, `nano`, `mc`, `htop`, `fastfetch`, `curl`, `wget`, `ssh`, GNU coreutils), unpacked on first launch with no download. Packages come from the real `apk`.
  - **Android (arm64)**: runs natively under `proot`.
  - **iOS / iPadOS**: runs in a pure-Rust RV64 Linux emulator (no JIT) that presents one CPU core. It is many times slower than native, which shows in compilers and other heavy work. `tmux` and `mc`'s subshell do not work (no pseudo-terminals in the emulator).
  - Without a bundled image (for example x86_64 Android, or a build that skipped `build-rootfs.sh`), a small built-in shell is used until Alpine is downloaded in Settings.
  - Updating the app keeps the installed system. A newer bundled image is only used on a fresh install or after "Reset rootfs". Installs of the earlier Debian version are replaced by Alpine once, keeping `/root` and `/home`.
- **Shared folder**: `/mnt/shared` (also `~/shared`) is visible in the iOS Files app under "On My iPad/iPhone → MobileTerm", and in the Android Files app under "MobileTerm". Copy files there to use them in Alpine.
- **GuacaRust Terminal Engine**: `vt100` + `fontdue` anti-aliased rendering with bundled `DejaVuSansMono` and `NotoColorEmoji`, OLED black (`#000000`) theme, WCAG 4.5 contrast auto-readability, DEC line drawing, OSC 52 clipboard, and Bracketed Paste Mode.
- **Toolbar & Copy/Paste**: Esc, Tab, Ctrl, Alt, Arrows, Fn popover (F1–F12, Home, End, PgUp, PgDn, Ins, Del), tmux shortcuts, long-press + drag Shift-selection (works inside `tmux`/`vim`), sensitive/local-only copy, and pinch-to-zoom text size (`10–32 pt`).
- **iPadOS & Foldable Support**: Collapsible split-view sidebar (`NavigationSplitView` on iPadOS, `BoxWithConstraints >= 700.dp` on Android foldables/tablets), hardware keyboard support with key repeat, and configuration-change survival across folding/rotation.
- **Battery Life Saving**: Screen wake-lock disabled by default and automatically paused in Low Power Mode / Android Battery Saver; rendering throttled from 30 FPS to 15 FPS in Low Power Mode and paused in background.
- **Dark App Icons**: Layered GuacaRust-style cards infused with iSH emerald green, tailored for iOS Dark/Tinted appearances and Samsung One UI 9 dark squircles (including monochrome adaptive layer).

## Building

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
