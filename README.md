# MobileTerm

A local Alpine Linux shell for iPhone, iPad and Android.

## Features

- **Alpine Linux 3.25**, ready on first launch: `bash`, `zsh` (completion, suggestions, highlighting), `git`, `vim`, `nano`, `mc`, `htop`, `fastfetch`, `curl`, `wget`, `ssh`, and `apk` for more.
- **Android** runs it natively; **iOS / iPadOS** runs it in a built-in emulator (slower, one CPU core, no `tmux`).
- **Shared folder** at `~/shared`, visible in the iOS and Android Files apps.
- **Terminal:** true colour, emoji, OLED black, pinch to zoom, long-press selection, copy and paste.
- **Keys:** Esc, Tab, Ctrl, Alt, arrows, function keys, tmux shortcuts and hardware keyboards.
- **Tablets and foldables:** multiple shells with a collapsible sidebar.
- **Battery friendly:** drawing pauses in the background and screen-awake is off by default.

Android APKs are on the releases page. To build it yourself, including iOS, see [BUILDING.md](BUILDING.md).

The Android app includes `proot` (GPL-2.0-or-later) and `talloc` (LGPL-3.0-or-later), built from the sources pinned in `scripts/build-proot.sh`. Alpine packages keep their own licenses.
