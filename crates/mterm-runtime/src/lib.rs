//! Debian 13 (Trixie) slim local shell runtime for Android and iOS.
//!
//! - Android: spawns native PTY + `proot` into the extracted `debian:trixie-slim` rootfs when
//!   available, falling back seamlessly to the in-process Debian shell before first-run download.
//! - iOS / iPadOS: runs the in-process Debian shell backed by the sandboxed `debian:trixie-slim`
//!   rootfs and executes `riscv64` ELF binaries through the pure-Rust RV64 usermode Linux emulator.

pub mod pty_backend;
pub mod rootfs;
pub mod rv64;
pub mod shell;

pub use rootfs::{RootfsArch, RootfsManager, RootfsStatus};
pub use shell::BuiltinShell;
