//! Debian 13 (Trixie) slim rootfs provisioning, metadata initialization, and extraction.

use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use tar::Archive;
use xz2::read::XzDecoder;

const TERMINFO_XTERM_256COLOR: &[u8] = include_bytes!("../assets/terminfo/xterm-256color");
const TERMINFO_XTERM: &[u8] = include_bytes!("../assets/terminfo/xterm");
const TERMINFO_SCREEN_256COLOR: &[u8] = include_bytes!("../assets/terminfo/screen-256color");
const TERMINFO_DUMB: &[u8] = include_bytes!("../assets/terminfo/dumb");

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

    /// Ensure the baseline Debian Trixie directory layout and `/etc` files exist.
    /// This runs instantaneously offline so the shell is usable immediately.
    pub fn ensure_skeleton(&self) -> Result<()> {
        for rel in [
            "bin",
            "boot",
            "dev",
            "etc/apt/sources.list.d",
            "etc/apt/apt.conf.d",
            "etc/default",
            "etc/profile.d",
            "etc/ssh",
            "etc/sudoers.d",
            "home",
            "lib/terminfo/d",
            "lib/terminfo/s",
            "lib/terminfo/x",
            "media",
            "mnt",
            "opt",
            "proc",
            "root/.ssh",
            "run",
            "sbin",
            "srv",
            "sys",
            "tmp",
            "usr/bin",
            "usr/include",
            "usr/lib",
            "usr/local/bin",
            "usr/local/lib",
            "usr/local/sbin",
            "usr/local/share",
            "usr/sbin",
            "usr/share/doc",
            "usr/share/man",
            "usr/share/terminfo/d",
            "usr/share/terminfo/s",
            "usr/share/terminfo/x",
            "var/cache/apt/archives",
            "var/lib/apt/lists",
            "var/lib/dpkg/info",
            "var/lib/dpkg/updates",
            "var/local",
            "var/lock",
            "var/log/apt",
            "var/mail",
            "var/opt",
            "var/run",
            "var/spool",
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
        self.write_if_missing(
            "etc/hosts",
            "127.0.0.1\tlocalhost debian-trixie\n::1\t\tlocalhost ip6-localhost ip6-loopback\n",
        )?;
        self.write_if_missing(
            "etc/passwd",
            "root:x:0:0:root:/root:/bin/bash\n\
             daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin\n\
             nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin\n",
        )?;
        self.write_if_missing("etc/group", "root:x:0:\nsudo:x:27:root\nnogroup:x:65534:\n")?;
        self.write_if_missing(
            "etc/sudoers",
            "Defaults\tenv_reset\n\
             Defaults\tsecure_path=\"/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\"\n\
             root\tALL=(ALL:ALL) ALL\n\
             %sudo\tALL=(ALL:ALL) NOPASSWD: ALL\n",
        )?;
        self.write_if_missing(
            "etc/ssh/ssh_config",
            "Host *\n\
             \tSendEnv LANG LC_*\n\
             \tServerAliveInterval 30\n\
             \tStrictHostKeyChecking accept-new\n",
        )?;
        self.write_if_missing("etc/resolv.conf", "nameserver 1.1.1.1\nnameserver 8.8.8.8\n")?;
        self.write_if_missing(
            "etc/shells",
            "/bin/sh\n/usr/bin/sh\n/bin/dash\n/usr/bin/dash\n/bin/bash\n/usr/bin/bash\n/bin/zsh\n/usr/bin/zsh\n",
        )?;
        self.write_if_missing(
            "etc/nsswitch.conf",
            "passwd:         files\ngroup:          files\nshadow:         files\nhosts:          files dns\nnetworks:       files\nprotocols:      db files\nservices:       db files\n",
        )?;
        self.write_if_missing("etc/timezone", "UTC\n")?;
        self.write_if_missing("etc/default/locale", "LANG=C.UTF-8\n")?;
        self.write_if_missing("etc/locale.gen", "C.UTF-8 UTF-8\nen_US.UTF-8 UTF-8\n")?;
        self.write_if_missing("etc/fstab", "/dev/rootfs / auto defaults 0 1\n")?;
        self.write_if_missing("etc/mtab", "/dev/rootfs / ext4 rw,relatime 0 0\n")?;
        self.write_if_missing(
            "etc/inputrc",
            "set input-meta on\nset output-meta on\nset completion-ignore-case on\n",
        )?;
        self.write_if_missing(
            "etc/profile",
            "export PATH=\"/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\"\n\
             export TERM=xterm-256color\n\
             export COLORTERM=truecolor\n\
             export TERMINFO=/usr/share/terminfo\n\
             export LANG=C.UTF-8\n",
        )?;
        self.write_if_missing(
            "etc/bash.bashrc",
            "export TERM=xterm-256color\n\
             export COLORTERM=truecolor\n\
             export TERMINFO=/usr/share/terminfo\n\
             export CLICOLOR=1\n",
        )?;
        self.write_if_missing("etc/motd", "Debian GNU/Linux 13 (trixie)\n")?;
        self.write_if_missing(
            "proc/version",
            &format!(
                "Linux version 6.12.0-trixie (debian@mobileterm) #1 SMP {}\n",
                self.arch.debian_name()
            ),
        )?;
        self.write_if_missing(
            "proc/cpuinfo",
            &format!(
                "processor\t: 0\nisa\t\t: rv64imafdc\nmmu\t\t: sv39\nmodel name\t: MobileTerm {}\n",
                self.arch.debian_name()
            ),
        )?;
        self.write_if_missing(
            "proc/meminfo",
            "MemTotal:        8388608 kB\nMemFree:         5242880 kB\nMemAvailable:    6291456 kB\nSwapTotal:             0 kB\nSwapFree:              0 kB\n",
        )?;
        self.write_if_missing("proc/uptime", "120.00 110.00\n")?;
        self.write_if_missing("proc/loadavg", "0.10 0.08 0.05 1/32 1000\n")?;
        self.write_if_missing("proc/mounts", "/dev/rootfs / ext4 rw,relatime 0 0\n")?;
        self.ensure_trixie_repos()?;
        self.write_if_missing(
            "var/lib/dpkg/status",
            &default_dpkg_status(self.arch.debian_name()),
        )?;
        self.write_if_missing(
            "usr/local/bin/trixie-setup",
            "#!/bin/sh\n\
             set -e\n\
             apt-get update\n\
             DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \\\n\
               sudo openssh-client ca-certificates curl wget nano less procps \\\n\
               iproute2 net-tools git zsh bash-completion htop tmux\n",
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let script = self.root.join("usr/local/bin/trixie-setup");
            if let Ok(meta) = fs::metadata(&script) {
                let mut perms = meta.permissions();
                perms.set_mode(0o755);
                let _ = fs::set_permissions(&script, perms);
            }
        }
        self.ensure_color_rc_files()?;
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
        self.write_bytes_if_missing("usr/share/terminfo/x/xterm-256color", TERMINFO_XTERM_256COLOR)?;
        self.write_bytes_if_missing("usr/share/terminfo/x/xterm", TERMINFO_XTERM)?;
        self.write_bytes_if_missing("usr/share/terminfo/s/screen-256color", TERMINFO_SCREEN_256COLOR)?;
        self.write_bytes_if_missing("usr/share/terminfo/d/dumb", TERMINFO_DUMB)?;
        self.write_bytes_if_missing("lib/terminfo/x/xterm-256color", TERMINFO_XTERM_256COLOR)?;
        self.write_bytes_if_missing("lib/terminfo/x/xterm", TERMINFO_XTERM)?;
        self.write_bytes_if_missing("lib/terminfo/s/screen-256color", TERMINFO_SCREEN_256COLOR)?;
        self.write_bytes_if_missing("lib/terminfo/d/dumb", TERMINFO_DUMB)?;
        Ok(())
    }

    fn ensure_color_rc_files(&self) -> Result<()> {
        let bash_block = "\n# MobileTerm colors\n\
                          export TERM=xterm-256color\n\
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
                          alias ip='ip -color=auto'\n";
        let bashrc = self.root.join("root/.bashrc");
        match fs::read_to_string(&bashrc) {
            Ok(existing) => {
                let has_active_color_ps1 = existing.lines().any(|raw| {
                    let l = raw.trim();
                    !l.starts_with('#')
                        && (l.starts_with("PS1=") || l.starts_with("export PS1="))
                        && (l.contains("\\e[") || l.contains("\\033[") || l.contains('\x1b'))
                });
                if !has_active_color_ps1 {
                    let mut updated = existing;
                    updated.push_str(bash_block);
                    fs::write(&bashrc, updated)?;
                }
            }
            Err(_) => {
                fs::write(&bashrc, bash_block.trim_start())?;
            }
        }
        Ok(())
    }

    fn ensure_trixie_repos(&self) -> Result<()> {
        let deb822 = "Types: deb\n\
                      URIs: http://deb.debian.org/debian\n\
                      Suites: trixie trixie-updates trixie-backports\n\
                      Components: main contrib non-free non-free-firmware\n\
                      Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg\n\n\
                      Types: deb\n\
                      URIs: http://deb.debian.org/debian-security\n\
                      Suites: trixie-security\n\
                      Components: main contrib non-free non-free-firmware\n\
                      Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg\n";
        let deb822_path = self.root.join("etc/apt/sources.list.d/debian.sources");
        let needs_upgrade = match fs::read_to_string(&deb822_path) {
            Ok(existing) => !existing.contains("non-free-firmware") && existing.contains("deb.debian.org"),
            Err(_) => true,
        };
        if needs_upgrade {
            fs::write(&deb822_path, deb822)?;
        }
        self.write_if_missing(
            "etc/apt/sources.list",
            "# Debian 13 (Trixie) repositories\n\
             deb http://deb.debian.org/debian trixie main contrib non-free non-free-firmware\n\
             deb http://deb.debian.org/debian trixie-updates main contrib non-free non-free-firmware\n\
             deb http://deb.debian.org/debian-security trixie-security main contrib non-free non-free-firmware\n\
             deb http://deb.debian.org/debian trixie-backports main contrib non-free non-free-firmware\n",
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

    fn write_bytes_if_missing(&self, rel: &str, contents: &[u8]) -> Result<()> {
        let p = self.root.join(rel);
        if !p.exists() {
            if let Some(parent) = p.parent() {
                let _ = fs::create_dir_all(parent);
            }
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

    /// Return the default login shell for `root` from `/etc/passwd` (defaults to `/bin/bash`).
    pub fn default_shell(&self) -> String {
        if let Ok(passwd) = fs::read_to_string(self.root.join("etc/passwd")) {
            for line in passwd.lines() {
                if let Some(rest) = line.strip_prefix("root:") {
                    if let Some(shell) = rest.rsplit(':').next() {
                        let shell = shell.trim();
                        if !shell.is_empty() {
                            return shell.to_string();
                        }
                    }
                }
            }
        }
        "/bin/bash".into()
    }

    /// Update `root`'s login shell in `/etc/passwd` (standard `chsh` behavior).
    pub fn set_default_shell(&self, shell: &str) -> Result<()> {
        let shell = shell.trim();
        if shell.is_empty() || !shell.starts_with('/') {
            bail!("invalid shell path: {shell}");
        }
        self.ensure_skeleton()?;
        let passwd_path = self.root.join("etc/passwd");
        let existing = fs::read_to_string(&passwd_path)
            .unwrap_or_else(|_| "root:x:0:0:root:/root:/bin/bash\n".into());
        let mut updated = false;
        let mut lines: Vec<String> = existing
            .lines()
            .map(|line| {
                if line.starts_with("root:") {
                    let mut fields: Vec<&str> = line.split(':').collect();
                    if fields.len() >= 7 {
                        fields[6] = shell;
                        updated = true;
                        return fields.join(":");
                    }
                }
                line.to_string()
            })
            .collect();
        if !updated {
            lines.insert(0, format!("root:x:0:0:root:/root:{shell}"));
        }
        fs::write(&passwd_path, lines.join("\n") + "\n")?;
        Ok(())
    }

    /// List installed / available shells from `/etc/shells` and common rootfs paths.
    pub fn available_shells(&self) -> Vec<String> {
        let mut seen_names = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        let mut push_unique = |path: &str| {
            let trimmed = path.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || !trimmed.starts_with('/') {
                return;
            }
            let base = Path::new(trimmed)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(trimmed)
                .to_string();
            if base == "rbash" || base == "nologin" {
                return;
            }
            if seen_names.insert(base) {
                out.push(trimmed.to_string());
            }
        };

        // Always offer the built-in supported shells first
        push_unique("/bin/bash");
        push_unique("/usr/bin/zsh");
        push_unique("/bin/sh");

        // Also include any additional shells installed into the rootfs (e.g. fish, dash, ash, ksh)
        for candidate in [
            "/usr/bin/fish",
            "/bin/dash",
            "/usr/bin/ash",
            "/usr/bin/ksh",
            "/usr/bin/mksh",
            "/usr/bin/nu",
        ] {
            let rel = candidate.trim_start_matches('/');
            if self.root.join(rel).exists() {
                push_unique(candidate);
            }
        }
        if let Ok(text) = fs::read_to_string(self.root.join("etc/shells")) {
            for line in text.lines() {
                let p = line.trim();
                if p.starts_with('/') && self.root.join(p.trim_start_matches('/')).exists() {
                    push_unique(p);
                }
            }
        }
        let current = self.default_shell();
        if !out.contains(&current) {
            out.push(current);
        }
        out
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

fn default_dpkg_status(arch: &str) -> String {
    let base: &[(&str, &str, &str)] = &[
        ("apt", "2.9.30", "commandline package manager"),
        ("base-files", "13.6", "Debian base system miscellaneous files"),
        ("bash", "5.2.37-1", "GNU Bourne Again SHell"),
        ("coreutils", "9.5-1", "GNU core utilities (ls, df, du, cp, mv, rm, head, tail, wc, sort, uniq, tr, cut, tee, stat, sha256sum, base64, date)"),
        ("curl", "8.12.1-2", "command line tool for transferring data with URL syntax"),
        ("dpkg", "1.22.15", "Debian package management system"),
        ("findutils", "4.10.0-3", "utilities for finding files--find, xargs"),
        ("grep", "3.11-4", "GNU grep, egrep and fgrep"),
        ("gzip", "1.13-1", "GNU compression utilities"),
        ("openssh-client", "1:9.9p2-1", "secure shell (SSH) client, for secure access to remote machines"),
        ("procps", "2:4.0.4-7", "utilities for /proc filesystem (ps, free, uptime)"),
        ("sed", "4.9-2", "GNU stream editor for filtering/transforming text"),
        ("sudo", "1.9.16p2-1", "Provide limited super user privileges to specific users"),
        ("tar", "1.35+dfsg-3.1", "GNU version of the tar archiving utility"),
        ("wget", "1.25.0-2", "retrieves files from the web"),
        ("zsh", "5.9-8", "shell with lots of features"),
    ];
    let mut out = String::new();
    for (pkg, ver, desc) in base {
        out.push_str(&format!(
            "Package: {pkg}\n\
             Status: install ok installed\n\
             Priority: standard\n\
             Architecture: {arch}\n\
             Version: {ver}\n\
             Description: {desc}\n\n"
        ));
    }
    out
}
