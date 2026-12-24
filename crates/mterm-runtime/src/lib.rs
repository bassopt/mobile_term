//! Alpine Linux local shell runtime for Android and iOS.
//!
//! - Android: runs the rootfs natively, under `proot` in a PTY.
//! - iOS / iPadOS: runs the rootfs in the built-in RV64 Linux emulator ([`linux`]).
//! - Until a rootfs is installed, a small in-process shell stands in.

pub mod archive;
pub mod linux;
pub mod pty_backend;
pub mod rootfs;
pub mod shell;
pub mod ssh;
pub mod vfs;
mod words;

pub use rootfs::{RootfsArch, RootfsManager, RootfsStatus};
pub use shell::{AsyncJob, BuiltinShell, ShellStep};
