//! Debian 13 (Trixie) local shell runtime for Android and iOS.
//!
//! - Android: spawns native PTY + `proot` into the extracted `debian:trixie` rootfs when
//!   available, falling back seamlessly to the in-process Debian shell before first-run download.
//! - iOS / iPadOS: runs the in-process Debian shell backed by the sandboxed `debian:trixie`
//!   rootfs with pure-Rust `apt`/`dpkg`, OpenSSH (`ssh`, `ssh-keygen`), `sudo`, `df`, coreutils,
//!   and `riscv64` ELF execution via the built-in RV64 usermode Linux emulator.

pub mod apt;
pub mod pty_backend;
pub mod rootfs;
pub mod rv64;
pub mod shell;
pub mod ssh;

pub use rootfs::{RootfsArch, RootfsManager, RootfsStatus};
pub use shell::{AsyncJob, BuiltinShell, ShellStep};
