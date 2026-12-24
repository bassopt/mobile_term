//! Alpine Linux rootfs provisioning, metadata initialization, and extraction.

use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use tar::Archive;
use xz2::read::XzDecoder;


/// Architecture of the Alpine rootfs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootfsArch {
    Arm64,
    Amd64,
    Riscv64,
}

/// Where the default rootfs comes from, as shown in Settings.
/// Where the folder shared with the host appears inside Alpine.
pub const SHARED_DIR: &str = "/mnt/shared";
const SHARED_NOTE: &str = "Files placed in this folder appear in Alpine at /mnt/shared (also ~/shared).\n";
pub const DEFAULT_SOURCE: &str = "docker.io/library/alpine:3.25";
const IMAGE_TAG: &str = "3.25";

impl RootfsArch {
    /// Android runs its own architecture natively under proot. Everywhere else,
    /// programs run in the built-in RV64 emulator.
    pub fn for_current_platform() -> Self {
        if cfg!(all(target_os = "android", target_arch = "aarch64")) {
            Self::Arm64
        } else if cfg!(all(target_os = "android", target_arch = "x86_64")) {
            Self::Amd64
        } else {
            Self::Riscv64
        }
    }

    /// The architecture as Docker images name it.
    pub fn oci_name(self) -> &'static str {
        match self {
            Self::Arm64 => "arm64",
            Self::Amd64 => "amd64",
            Self::Riscv64 => "riscv64",
        }
    }

    /// The architecture as `uname -m` names it.
    pub fn machine(self) -> &'static str {
        match self {
            Self::Arm64 => "aarch64",
            Self::Amd64 => "x86_64",
            Self::Riscv64 => "riscv64",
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

/// Manages `<data_dir>/rootfs/alpine`.
#[derive(Debug, Clone)]
pub struct RootfsManager {
    root: PathBuf,
    arch: RootfsArch,
}

impl RootfsManager {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        let manager = Self::with_arch(data_dir, RootfsArch::for_current_platform());
        manager.adopt_debian();
        manager
    }

    pub fn with_arch(data_dir: impl AsRef<Path>, arch: RootfsArch) -> Self {
        Self { root: data_dir.as_ref().join("rootfs").join("alpine"), arch }
    }

    /// Earlier versions installed Debian. Move it to where Alpine goes, so that
    /// installing Alpine keeps `/root` and `/home` and removes the rest.
    fn adopt_debian(&self) {
        let old = self.root.with_file_name("debian-trixie-slim");
        if !self.root.exists() && fs::rename(&old, &self.root).is_ok() {
            let _ = fs::remove_file(old.with_extension("ready"));
            // Completion caches of the old system.
            for name in [".zcompdump", ".zcompdump.zwc"] {
                let _ = fs::remove_file(self.root.join("root").join(name));
            }
        }
    }

    /// Show the host directory the user can reach from the system's file app
    /// at [`SHARED_DIR`], with a `~/shared` shortcut to it.
    pub fn share(&self, host: &Path) -> Result<()> {
        fs::create_dir_all(host)?;
        // iOS only lists an app's folder in Files once there is something in it.
        if fs::read_dir(host)?.next().is_none() {
            fs::write(host.join("Read me.txt"), SHARED_NOTE)?;
        }
        fs::create_dir_all(crate::vfs::host_path(&self.root, "/", SHARED_DIR))?;
        let shortcut = crate::vfs::link_path(&self.root, "/", "/root/shared");
        if shortcut.symlink_metadata().is_err() && shortcut.parent().is_some_and(Path::is_dir) {
            std::os::unix::fs::symlink(SHARED_DIR, shortcut)?;
        }
        crate::vfs::mount(&self.root, SHARED_DIR, host);
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn arch(&self) -> RootfsArch {
        self.arch
    }

    fn marker(&self) -> PathBuf {
        self.root.with_extension("ready")
    }

    /// Create the starter directory layout and `/etc` files, once, for the
    /// built-in shell. The user owns the tree afterwards: nothing they delete
    /// comes back.
    pub fn ensure_skeleton(&self) -> Result<()> {
        if self.marker().exists() && self.root.join("etc").exists() {
            return Ok(());
        }
        // A real install needs no starter files.
        if self.has_native_binaries() || self.has_guest_shell() {
            fs::write(self.marker(), b"")?;
            return Ok(());
        }
        for rel in ["bin", "etc", "home", "root/.ssh", "tmp", "usr/bin", "usr/local/bin", "var/tmp"] {
            fs::create_dir_all(self.root.join(rel))?;
        }
        self.write_if_missing(
            "etc/os-release",
            "PRETTY_NAME=\"Alpine Linux v3.25\"\nNAME=\"Alpine Linux\"\nID=alpine\nVERSION_ID=3.25\n",
        )?;
        self.write_if_missing("etc/hostname", "alpine\n")?;
        self.write_if_missing(
            "etc/passwd",
            "root:x:0:0:root:/root:/bin/bash\nnobody:x:65534:65534:nobody:/:/sbin/nologin\n",
        )?;
        self.write_if_missing("etc/group", "root:x:0:\nnogroup:x:65534:\n")?;
        self.write_if_missing("etc/shells", "/bin/sh\n/bin/ash\n/bin/bash\n/bin/zsh\n")?;
        self.write_if_missing("etc/resolv.conf", "nameserver 1.1.1.1\nnameserver 8.8.8.8\n")?;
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
             alias grep='grep --color=auto'\n",
        )?;
        fs::write(self.marker(), b"")?;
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
                          alias diff='diff --color=auto'\n";
        let bashrc = self.root.join("root/.bashrc");
        match fs::read(&bashrc) {
            Ok(bytes) => {
                let existing = String::from_utf8_lossy(&bytes).into_owned();
                let has_active_color_ps1 = existing.lines().any(|raw| {
                    let l = raw.trim();
                    !l.starts_with('#')
                        && (l.starts_with("PS1=") || l.starts_with("export PS1="))
                        && (l.contains("\\e[") || l.contains("\\033[") || l.contains('\x1b'))
                });
                if !has_active_color_ps1 && !existing.contains("# MobileTerm colors") {
                    let mut updated = bytes;
                    updated.extend_from_slice(bash_block.as_bytes());
                    fs::write(&bashrc, updated)?;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::write(&bashrc, bash_block.trim_start())?;
            }
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }

    fn write_if_missing(&self, rel: &str, contents: &str) -> Result<()> {
        let p = self.root.join(rel);
        if !p.exists() {
            fs::write(p, contents)?;
        }
        Ok(())
    }

    /// Whether a real Alpine for this architecture is installed.
    pub fn has_native_binaries(&self) -> bool {
        // The ELF `e_machine` of each architecture.
        let machine: u16 = match self.arch {
            RootfsArch::Arm64 => 183,
            RootfsArch::Amd64 => 62,
            RootfsArch::Riscv64 => 243,
        };
        ["/bin/sh", "/sbin/apk"].iter().all(|p| {
            let mut head = [0u8; 20];
            let file = fs::File::open(crate::vfs::host_path(&self.root, "/", p));
            file.and_then(|mut f| f.read_exact(&mut head)).is_ok()
                && head.starts_with(b"\x7fELF")
                && u16::from_le_bytes([head[18], head[19]]) == machine
        })
    }

    /// The login shell to run in the emulator, if the rootfs has a RISC-V one.
    pub fn guest_shell(&self) -> Option<String> {
        let runs = |p: &str| {
            let mut head = [0u8; 64];
            let file = fs::File::open(crate::vfs::host_path(&self.root, "/", p));
            file.and_then(|mut f| f.read_exact(&mut head)).is_ok() && crate::linux::elf::is_rv64_elf(&head)
        };
        let chosen = self.default_shell();
        let found = [chosen.as_str(), "/bin/bash", "/bin/sh"].into_iter().find(|p| runs(p)).map(str::to_string);
        found
    }

    pub fn has_guest_shell(&self) -> bool {
        self.guest_shell().is_some()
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

        // The built-in shell imitates these until Alpine is installed.
        let installed = self.has_guest_shell();
        for shell in ["/bin/bash", "/bin/zsh", "/bin/sh"] {
            if !installed || crate::vfs::host_path(&self.root, "/", shell).is_file() {
                push_unique(shell);
            }
        }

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
            .unwrap_or_else(|_| "Alpine Linux [not initialized]".into());
        let pretty = os_release
            .lines()
            .find_map(|l| l.strip_prefix("PRETTY_NAME="))
            .map(|v| v.trim_matches('"').to_string())
            .unwrap_or_else(|| "Alpine Linux".into());
        RootfsStatus {
            installed: self.root.join("etc/os-release").exists(),
            has_native_binaries: self.has_native_binaries(),
            arch: self.arch.machine().to_string(),
            path: self.root.clone(),
            os_release: pretty,
            disk_bytes: dir_size(&self.root),
        }
    }

    /// Download and install an Alpine rootfs: by default the official
    /// `alpine` image, verified against its SHA-256 digest, or a
    /// `.tar.xz`/`.tar.gz` from `custom_url`. `/root` and `/home` are kept.
    pub async fn download_and_install<F>(
        &self,
        custom_url: Option<&str>,
        mut on_progress: F,
    ) -> Result<()>
    where
        F: FnMut(u64, u64, &str) + Send,
    {
        self.ensure_skeleton()?;
        let custom = custom_url.map(str::trim).filter(|u| !u.is_empty());
        if custom.is_some_and(|u| !u.starts_with("https://")) {
            bail!("the rootfs URL must use https://");
        }
        on_progress(0, 0, "Connecting…");
        let client = reqwest::Client::builder()
            .user_agent("MobileTerm")
            .https_only(true)
            .build()?;
        let (url, token, digest) = match custom {
            Some(u) => (u.to_string(), None, None),
            None => {
                let (url, token, digest) = docker_layer(&client, self.arch.oci_name()).await?;
                (url, Some(token), Some(digest))
            }
        };
        let mut request = client.get(&url);
        if let Some(t) = &token {
            request = request.bearer_auth(t);
        }
        let mut response = request
            .send()
            .await
            .with_context(|| format!("failed to fetch {url}"))?
            .error_for_status()?;

        let total = response.content_length().unwrap_or(0);
        let archive_path = self.root.with_extension("tar.download");
        let mut file = fs::File::create(&archive_path)?;
        let mut downloaded = 0u64;
        let mut hash = Sha256::new();
        while let Some(chunk) = response.chunk().await? {
            file.write_all(&chunk)?;
            hash.update(&chunk);
            downloaded += chunk.len() as u64;
            on_progress(downloaded, total, "Downloading Alpine…");
        }
        drop(file);
        if let Some(digest) = digest {
            if format!("sha256:{:x}", hash.finalize()) != digest {
                let _ = fs::remove_file(&archive_path);
                bail!("downloaded rootfs does not match its SHA-256 digest");
            }
        }

        on_progress(downloaded, total, "Extracting Alpine…");
        let manager = self.clone();
        let is_xz = url.ends_with(".xz") || url.ends_with(".txz");
        let archive = archive_path.clone();
        let result = tokio::task::spawn_blocking(move || manager.install_tarball(&archive, is_xz)).await?;
        let _ = fs::remove_file(&archive_path);
        result?;
        on_progress(total.max(downloaded), total.max(downloaded), "Ready");
        Ok(())
    }

    /// Install the image that shipped with the app, unless a rootfs with
    /// programs is already there. Safe to call from several sessions at once.
    pub fn install_bundled(&self, image: &Path) -> Result<()> {
        static INSTALLING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = INSTALLING.lock().unwrap_or_else(|e| e.into_inner());
        if self.has_native_binaries() {
            return Ok(());
        }
        self.ensure_skeleton()?;
        self.install_tarball(image, true)
    }

    /// Unpack next to the current rootfs and swap it in only when complete.
    fn install_tarball(&self, archive: &Path, is_xz: bool) -> Result<()> {
        let staging = self.root.with_extension("new");
        if staging.exists() {
            fs::remove_dir_all(&staging)?;
        }
        fs::create_dir_all(&staging)?;
        extract_tarball(archive, &staging, is_xz)?;
        let installed = RootfsManager { root: staging.clone(), arch: self.arch };
        installed.configure_installed()?;
        // The user's own files win over the image's defaults.
        for dir in ["root", "home"] {
            merge_tree(&self.root.join(dir), &staging.join(dir))?;
        }
        if self.root.exists() {
            fs::remove_dir_all(&self.root)?;
        }
        fs::rename(&staging, &self.root)?;
        fs::write(self.marker(), b"")?;
        Ok(())
    }

    /// Settings a freshly unpacked image needs inside the emulator.
    fn configure_installed(&self) -> Result<()> {
        let write = |rel: &str, text: &str| -> Result<()> {
            let path = crate::vfs::host_path(&self.root, "/", rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            Ok(fs::write(path, text)?)
        };
        write("/etc/resolv.conf", "nameserver 1.1.1.1\nnameserver 8.8.8.8\n")?;
        write("/etc/hostname", "alpine\n")?;
        write("/etc/hosts", "127.0.0.1\tlocalhost alpine\n::1\t\tlocalhost ip6-localhost\n")?;
        self.ensure_color_rc_files()
    }

    /// Delete and recreate the starter rootfs.
    pub fn reset(&self) -> Result<()> {
        if self.root.exists() {
            fs::remove_dir_all(&self.root)?;
        }
        let _ = fs::remove_file(self.marker());
        self.ensure_skeleton()
    }
}

/// Resolve `debian:trixie-slim` for `arch` to its single layer:
/// `(blob URL, pull token, digest)`.
async fn docker_layer(client: &reqwest::Client, arch: &str) -> Result<(String, String, String)> {
    const REPO: &str = "https://registry-1.docker.io/v2/library/alpine";
    let token: serde_json::Value = client
        .get("https://auth.docker.io/token?service=registry.docker.io&scope=repository:library/alpine:pull")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let token = token["token"].as_str().context("registry returned no token")?.to_string();
    let get = |reference: String| {
        client
            .get(format!("{REPO}/manifests/{reference}"))
            .bearer_auth(&token)
            .header(
                "Accept",
                "application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, \
                 application/vnd.docker.distribution.manifest.list.v2+json, \
                 application/vnd.docker.distribution.manifest.v2+json",
            )
            .send()
    };
    let index: serde_json::Value = get(IMAGE_TAG.into()).await?.error_for_status()?.json().await?;
    let wanted = index["manifests"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|m| m["platform"]["architecture"] == arch)
        .and_then(|m| m["digest"].as_str())
        .with_context(|| format!("no {arch} image for this Alpine image"))?
        .to_string();
    let body = get(wanted.clone()).await?.error_for_status()?.bytes().await?;
    if format!("sha256:{:x}", Sha256::digest(&body)) != wanted {
        bail!("image manifest does not match its digest");
    }
    let manifest: serde_json::Value = serde_json::from_slice(&body)?;
    let layers = manifest["layers"].as_array().context("image has no layers")?;
    if layers.len() != 1 {
        bail!("expected a single-layer image");
    }
    let digest = layers[0]["digest"].as_str().context("layer has no digest")?.to_string();
    Ok((format!("{REPO}/blobs/{digest}"), token, digest))
}

/// Copy `from` over `to`, keeping symlinks as symlinks.
fn merge_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    let Ok(entries) = fs::read_dir(from) else { return Ok(()) };
    fs::create_dir_all(to)?;
    for entry in entries {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if fs::symlink_metadata(&target).is_ok_and(|m| !m.is_dir()) {
            fs::remove_file(&target)?;
        }
        if kind.is_dir() {
            merge_tree(&source, &target)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&source)?, &target)?;
        } else {
            fs::copy(&source, &target)?;
        }
    }
    Ok(())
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
        let stripped = strip_top_dir(&entry.path()?);
        let rel = stripped.to_string_lossy().into_owned();
        if !rel.is_empty() {
            crate::archive::extract_entry(&mut entry, dest, &rel)
                .with_context(|| format!("failed to extract {rel}"))?;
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
    // e.g. `alpine-aarch64/`, but not a real directory of the image.
    if name.starts_with("alpine-") || name == "." {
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
