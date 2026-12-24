# MobileTerm — Debian 13 (Trixie) Slim Shell for iOS, iPadOS & Android

Native local Linux shell for iOS/iPadOS (SwiftUI + UIKit) and Android/Foldables (Kotlin + Jetpack Compose), sharing a Rust core (`mterm-terminal`, `mterm-runtime`, `mterm-ffi`) modeled on [GuacaRust](https://github.com/bassopt/GuacaRust) and inspired by iSH and Termux.

## Features

- **Debian 13 (Trixie) Slim**: First-launch rootfs downloader & extractor (`arm64` / `amd64` / `riscv64`) with instant offline skeleton and interactive shell.
  - **Android**: Native POSIX PTY + `proot` execution for unmodified Debian Trixie slim ELF binaries (`bash`, `apt`, `dpkg`), with built-in shell fallback.
  - **iOS / iPadOS**: Pure-Rust RV64 usermode Linux emulator + sandboxed Debian Trixie rootfs + built-in POSIX shell (zero C/GPL deps, no JIT required).
- **GuacaRust Terminal Engine**: `vt100` + `fontdue` anti-aliased rendering with bundled `DejaVuSansMono` and `NotoColorEmoji`, OLED black (`#000000`) theme, WCAG 4.5 contrast auto-readability, DEC line drawing, OSC 52 clipboard, and Bracketed Paste Mode.
- **Toolbar & Copy/Paste**: Esc, Tab, Ctrl, Alt, Arrows, Fn popover (F1–F12, Home, End, PgUp, PgDn, Ins, Del), tmux shortcuts, long-press + drag Shift-selection (works inside `tmux`/`vim`), sensitive/local-only copy, and pinch-to-zoom text size (`10–32 pt`).
- **iPadOS & Foldable Support**: Collapsible split-view sidebar (`NavigationSplitView` on iPadOS, `BoxWithConstraints >= 700.dp` on Android foldables/tablets), hardware keyboard support with key repeat, and configuration-change survival across folding/rotation.
- **Battery Life Saving**: Screen wake-lock disabled by default and automatically paused in Low Power Mode / Android Battery Saver; rendering throttled from 30 FPS to 15 FPS in Low Power Mode and paused in background.
- **Dark App Icons**: Layered GuacaRust-style cards infused with iSH emerald green, tailored for iOS Dark/Tinted appearances and Samsung One UI 9 dark squircles (including monochrome adaptive layer).

## Building

```bash
# Run Rust unit tests
cargo test

# Build mobile Rust FFI libraries + Swift/Kotlin bindings
scripts/build-mobile-ffi.sh

# Regenerate dark icons
swift scripts/make-icons.swift

# iOS / iPadOS Release build
cd ios && xcodegen && xcodebuild -project MobileTerm.xcodeproj -scheme MobileTerm -configuration Release -sdk iphoneos build

# Android Release APK (uses ~/.android/mobileterm-release/signing.properties or ~/.android/guacrust-release/signing.properties)
cd android && ./gradlew assembleRelease
```
