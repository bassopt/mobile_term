//! Debian 13 (Trixie) slim rootfs provisioning, metadata initialization, and extraction.

use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use tar::Archive;
use xz2::read::XzDecoder;

/// Architecture of the Debian Trixie slim rootfs to download on first launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootfsArch {
    Arm64,
    Amd64,
    Riscv64,
}

impl RootfsArch {
    /// Best-fit Debian Trixie slim architecture for the current target platform.
    pub fn for_current_platform() -> Self {
        #[cfg(target_os = "ios")]
        {
            Self::Riscv64
        }
        #[cfg(all(not(target_os = "ios"), target_arch = "aarch64"))]
        {
            Self::Arm64
        }
        #[cfg(all(not(target_os = "ios"), target_arch = "x86_64"))]
        {
            Self::Amd64
        }
        #[cfg(all(not(target_os = "ios"), not(any(target_arch = "aarch64", target_arch = "x86_64"))))]
        {
            Self::Riscv64
        }
    }

    pub fn debian_name(self) -> &'static str {
        match self {
            Self::Arm64 => "arm64",
            Self::Amd64 => "amd64",
            Self::Riscv64 => "riscv64",
        }
    }

    /// Official / community-maintained Debian 13 Trixie slim rootfs tarball URLs.
    /// Users can also override the URL in Settings if they host a custom mirror.
    pub fn default_tarball_url(self) -> &'static str {
        match self {
            Self::Arm64 => "https://github.com/termux/proot-distro/releases/download/v4.29.0/debian-trixie-aarch64-pd-v4.29.0.tar.xz",
            Self::Amd64 => "https://github.com/termux/proot-distro/releases/download/v4.29.0/debian-trixie-x86_64-pd-v4.29.0.tar.xz",
            Self::Riscv64 => "https://github.com/termux/proot-distro/releases/download/v4.29.0/debian-trixie-riscv64-pd-v4.29.0.tar.xz",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RootfsStatus {
    pub installed: bool,
    pub has_native_binaries: bool,
    pub arch: String,
    pub path: PathBuf,
    pub os_release: String,
    pub disk_bytes: u64,
}

/// Manages `<data_dir>/rootfs/debian-trixie-slim`.
#[derive(Debug, Clone)]
pub struct RootfsManager {
    root: PathBuf,
    arch: RootfsArch,
}

impl RootfsManager {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        let root = data_dir.as_ref().join("rootfs").join("debian-trixie-slim");
        Self { root, arch: RootfsArch::for_current_platform() }
    }

    pub fn with_arch(data_dir: impl AsRef<Path>, arch: RootfsArch) -> Self {
        let root = data_dir.as_ref().join("rootfs").join("debian-trixie-slim");
        Self { root, arch }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn arch(&self) -> RootfsArch {
        self.arch
    }

    /// Ensure the baseline Debian Trixie slim directory layout and `/etc` files exist.
    /// This runs instantaneously offline so the shell is usable immediately.
    pub fn ensure_skeleton(&self) -> Result<()> {
        for rel in [
            "bin",
            "dev",
            "etc/apt/sources.list.d",
            "home",
            "proc",
            "root",
            "sys",
            "tmp",
            "usr/bin",
            "usr/local/bin",
            "var/cache/apt/archives",
            "var/lib/dpkg",
            "var/log",
            "var/tmp",
        ] {
            fs::create_dir_all(self.root.join(rel))?;
        }

        self.write_if_missing(
            "etc/os-release",
            "PRETTY_NAME=\"Debian GNU/Linux 13 (trixie)\"\n\
             NAME=\"Debian GNU/Linux\"\n\
             VERSION_ID=\"13\"\n\
             VERSION=\"13 (trixie)\"\n\
             VERSION_CODENAME=trixie\n\
             ID=debian\n\
             HOME_URL=\"https://www.debian.org/\"\n\
             SUPPORT_URL=\"https://www.debian.org/support\"\n\
             BUG_REPORT_URL=\"https://bugs.debian.org/\"\n",
        )?;
        self.write_if_missing("etc/debian_version", "13.0\n")?;
        self.write_if_missing("etc/hostname", "debian-trixie\n")?;
        self.write_if_missing("etc/resolv.conf", "nameserver 1.1.1.1\nnameserver 8.8.8.8\n")?;
        self.write_if_missing(
            "etc/apt/sources.list.d/debian.sources",
            "Types: deb\n\
             URIs: http://deb.debian.org/debian\n\
             Suites: trixie trixie-updates\n\
             Components: main\n\
             Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg\n\n\
             Types: deb\n\
             URIs: http://deb.debian.org/debian-security\n\
             Suites: trixie-security\n\
             Components: main\n\
             Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg\n",
        )?;
        self.write_if_missing(
            "root/.bashrc",
            "export TERM=xterm-256color\n\
             export COLORTERM=truecolor\n\
             export LANG=C.UTF-8\n\
             export CLICOLOR=1\n\
             export GCC_COLORS='error=01;31:warning=01;35:note=01;36:caret=01;32:locus=01:quote=01'\n\
             if command -v dircolors >/dev/null 2>&1; then\n\
                 eval \"$(dircolors -b)\"\n\
             fi\n\
             export PS1='\\[\\e[1;32m\\]\\u@\\h\\[\\e[0m\\]:\\[\\e[1;34m\\]\\w\\[\\e[0m\\]\\$ '\n\
             alias ls='ls --color=auto'\n\
             alias ll='ls -alF --color=auto'\n\
             alias la='ls -A --color=auto'\n\
             alias grep='grep --color=auto'\n\
             alias fgrep='fgrep --color=auto'\n\
             alias egrep='egrep --color=auto'\n\
             alias diff='diff --color=auto'\n\
             alias ip='ip -color=auto'\n",
        )?;
        self.write_if_missing(
            "root/.profile",
            "if [ -n \"$BASH_VERSION\" ] && [ -f \"$HOME/.bashrc\" ]; then\n\
                 . \"$HOME/.bashrc\"\n\
             fi\n",
        )?;
        self.write_if_missing(
            "root/.zshrc",
            "export TERM=xterm-256color\n\
             export COLORTERM=truecolor\n\
             export LANG=C.UTF-8\n\
             export CLICOLOR=1\n\
             autoload -Uz colors && colors\n\
             autoload -Uz compinit && compinit -u\n\
             if command -v dircolors >/dev/null 2>&1; then\n\
                 eval \"$(dircolors -b)\"\n\
                 zstyle ':completion:*' list-colors ${(s.:.)LS_COLORS}\n\
             fi\n\
             setopt PROMPT_SUBST\n\
             PROMPT='%B%F{green}%n@%m%f%b:%B%F{blue}%~%f%b%# '\n\
             RPROMPT='%F{242}%*%f'\n\
             alias ls='ls --color=auto'\n\
             alias ll='ls -alF --color=auto'\n\
             alias la='ls -A --color=auto'\n\
             alias grep='grep --color=auto'\n\
             alias diff='diff --color=auto'\n\
             alias ip='ip -color=auto'\n",
        )?;
        Ok(())
    }

    fn write_if_missing(&self, rel: &str, contents: &str) -> Result<()> {
        let p = self.root.join(rel);
        if !p.exists() {
            fs::write(p, contents)?;
        }
        Ok(())
    }

    pub fn has_native_binaries(&self) -> bool {
        self.root.join("bin/bash").exists()
            || self.root.join("usr/bin/bash").exists()
            || self.root.join("bin/sh").exists()
            || self.root.join("usr/bin/dash").exists()
    }

    pub fn status(&self) -> RootfsStatus {
        let os_release = fs::read_to_string(self.root.join("etc/os-release"))
            .unwrap_or_else(|_| "Debian GNU/Linux 13 (trixie) [not initialized]".into());
        let pretty = os_release
            .lines()
            .find_map(|l| l.strip_prefix("PRETTY_NAME="))
            .map(|v| v.trim_matches('"').to_string())
            .unwrap_or_else(|| "Debian GNU/Linux 13 (trixie)".into());
        RootfsStatus {
            installed: self.root.join("etc/os-release").exists(),
            has_native_binaries: self.has_native_binaries(),
            arch: self.arch.debian_name().to_string(),
            path: self.root.clone(),
            os_release: pretty,
            disk_bytes: dir_size(&self.root),
        }
    }

    /// Download and extract a Debian Trixie slim `.tar.xz` or `.tar.gz` rootfs tarball.
    pub async fn download_and_install<F>(
        &self,
        custom_url: Option<&str>,
        mut on_progress: F,
    ) -> Result<()>
    where
        F: FnMut(u64, u64, &str) + Send,
    {
        self.ensure_skeleton()?;
        let url = custom_url
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| self.arch.default_tarball_url());

        on_progress(0, 0, "Connecting to Debian Trixie mirror…");
        let client = reqwest::Client::builder()
            .user_agent("MobileTerm/0.1 (Debian Trixie slim)")
            .build()?;
        let mut response = client
            .get(url)
            .send()
            .await
            .with_context(|| format!("failed to fetch {url}"))?
            .error_for_status()
            .with_context(|| format!("HTTP error fetching {url}"))?;

        let total = response.content_length().unwrap_or(0);
        let archive_path = self.root.with_extension("tar.download");
        let mut file = fs::File::create(&archive_path)?;
        let mut downloaded = 0u64;
        while let Some(chunk) = response.chunk().await? {
            use std::io::Write;
            file.write_all(&chunk)?;
            downloaded += chunk.len() as u64;
            on_progress(downloaded, total, "Downloading Debian Trixie slim…");
        }
        drop(file);

        on_progress(downloaded, total, "Extracting Debian Trixie slim rootfs…");
        let is_xz = url.ends_with(".xz") || url.ends_with(".txz");
        let root = self.root.clone();
        let archive_clone = archive_path.clone();
        tokio::task::spawn_blocking(move || extract_tarball(&archive_clone, &root, is_xz))
            .await??;
        let _ = fs::remove_file(&archive_path);
        self.ensure_skeleton()?;
        on_progress(total.max(downloaded), total.max(downloaded), "Ready");
        Ok(())
    }

    /// Delete and recreate the rootfs skeleton.
    pub fn reset(&self) -> Result<()> {
        if self.root.exists() {
            fs::remove_dir_all(&self.root)?;
        }
        self.ensure_skeleton()
    }
}

fn extract_tarball(archive_path: &Path, dest: &Path, is_xz: bool) -> Result<()> {
    let file = fs::File::open(archive_path)?;
    let reader: Box<dyn Read> = if is_xz {
        Box::new(XzDecoder::new(file))
    } else {
        Box::new(GzDecoder::new(file))
    };
    let mut archive = Archive::new(reader);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let raw_path = entry.path()?.into_owned();
        // Strip leading single top-level directory if present (e.g. `debian-trixie-aarch64/`).
        let stripped = strip_top_dir(&raw_path);
        if stripped.as_os_str().is_empty() {
            continue;
        }
        // Reject path traversal outside rootfs.
        if stripped.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            bail!("archive entry escapes rootfs: {}", stripped.display());
        }
        let target = dest.join(&stripped);
        let entry_type = entry.header().entry_type();
        if entry_type.is_dir() {
            let _ = fs::create_dir_all(&target);
        } else if entry_type.is_file() {
            if let Some(parent) = target.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = entry.unpack(&target);
        } else if entry_type.is_symlink() {
            #[cfg(unix)]
            if let Ok(Some(link_target)) = entry.link_name() {
                if let Some(parent) = target.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::remove_file(&target);
                let _ = std::os::unix::fs::symlink(link_target, &target);
            }
        }
    }
    Ok(())
}

fn strip_top_dir(path: &Path) -> PathBuf {
    let mut comps = path.components();
    let Some(first) = comps.next() else {
        return PathBuf::new();
    };
    let name = first.as_os_str().to_string_lossy();
    if name.starts_with("debian") || name == "." {
        comps.as_path().to_path_buf()
    } else {
        path.to_path_buf()
    }
}

fn dir_size(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(meta) = fs::symlink_metadata(entry.path()) else { continue };
        if meta.is_file() {
            total = total.saturating_add(meta.len());
        } else if meta.is_dir() {
            total = total.saturating_add(dir_size(&entry.path()));
        }
    }
    total
}
