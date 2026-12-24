//! Builds the Alpine image that ships with the app; see `scripts/build-rootfs.sh`.
//!
//! `build_rootfs <work dir> <riscv64|arm64> <out.tar.xz|out.tar>`
//! riscv64 is provisioned here, in the emulator. arm64 is written out untouched,
//! to be provisioned natively on Android.

use anyhow::{bail, Context, Result};
use mterm_runtime::{linux, RootfsArch, RootfsManager};
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

fn pack(root: &Path, out: impl Write) -> Result<()> {
    let mut tar = tar::Builder::new(out);
    tar.follow_symlinks(false);
    tar.append_dir_all(".", root)?;
    tar.into_inner()?.flush()?;
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [work, arch, out] = args.as_slice() else { bail!("usage: build_rootfs <work dir> <arch> <out>") };
    let arch = match arch.as_str() {
        "riscv64" => RootfsArch::Riscv64,
        "arm64" => RootfsArch::Arm64,
        other => bail!("unsupported architecture {other}"),
    };
    let rootfs = RootfsManager::with_arch(work, arch);
    tokio::runtime::Runtime::new()?.block_on(rootfs.download_and_install(None, |_, _, _| {}))?;

    if arch == RootfsArch::Riscv64 {
        let config = linux::Config {
            rootfs: rootfs.root().to_path_buf(),
            cwd: "/root".into(),
            program: "/bin/sh".into(),
            argv: vec!["sh".into(), "-c".into(), include_str!("../assets/provision.sh").into()],
            env: ["HOME=/root", "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"]
                .map(String::from)
                .into(),
        };
        let (result, output) = linux::run_captured(config, Vec::new(), Duration::from_secs(3600))?;
        print!("{}", String::from_utf8_lossy(&output));
        if result.exit_code != 0 {
            bail!("provisioning failed with status {}", result.exit_code);
        }
    }

    let file = File::create(out).with_context(|| format!("cannot write {out}"))?;
    if out.ends_with(".xz") {
        pack(rootfs.root(), xz2::write::XzEncoder::new(file, 6))
    } else {
        pack(rootfs.root(), file)
    }
}
