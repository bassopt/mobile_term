//! Pure-Rust Debian 13 (Trixie) `apt`, `apt-get`, `apt-cache`, and `dpkg` engine.
//!
//! Reads `/etc/apt/sources.list.d/*.sources` and `/etc/apt/sources.list`, fetches real Debian
//! `Packages.xz` / `Packages.gz` indices, downloads `.deb` archives, unpacks `data.tar.{xz,gz}`
//! into the sandboxed Debian Trixie rootfs, and maintains `/var/lib/dpkg/status` and
//! `/var/lib/dpkg/info/<pkg>.list`.

use crate::rootfs::RootfsManager;
use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};
use tar::Archive;
use xz2::read::XzDecoder;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RepoSource {
    pub uri: String,
    pub suite: String,
    pub component: String,
}

#[derive(Debug, Clone)]
pub struct PackageEntry {
    pub name: String,
    pub version: String,
    pub arch: String,
    pub section: String,
    pub depends: Vec<String>,
    pub size: u64,
    pub installed_size: u64,
    pub filename: String,
    pub description: String,
    pub repo_uri: String,
    pub suite: String,
}

#[derive(Debug, Clone)]
pub struct InstalledPkg {
    pub name: String,
    pub status: String,
    pub arch: String,
    pub version: String,
    pub description: String,
    pub raw_stanza: String,
}

/// Parse configured Debian repositories from `/etc/apt/sources.list.d/*.sources` and `/etc/apt/sources.list`.
pub fn load_sources(root: &Path) -> Vec<RepoSource> {
    let mut out = BTreeSet::new();

    // 1. DEB822 `.sources` files
    let dir = root.join("etc/apt/sources.list.d");
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|s| s.to_str()) == Some("sources") {
                if let Ok(text) = fs::read_to_string(&p) {
                    parse_deb822_sources(&text, &mut out);
                }
            } else if p.extension().and_then(|s| s.to_str()) == Some("list") {
                if let Ok(text) = fs::read_to_string(&p) {
                    parse_legacy_sources(&text, &mut out);
                }
            }
        }
    }

    // 2. Classic `/etc/apt/sources.list`
    if let Ok(text) = fs::read_to_string(root.join("etc/apt/sources.list")) {
        parse_legacy_sources(&text, &mut out);
    }

    out.into_iter().collect()
}

fn parse_deb822_sources(text: &str, out: &mut BTreeSet<RepoSource>) {
    for stanza in text.split("\n\n") {
        let mut types_deb = false;
        let mut uris = Vec::new();
        let mut suites = Vec::new();
        let mut components = Vec::new();
        for line in stanza.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once(':') {
                let k = k.trim().to_ascii_lowercase();
                let vals: Vec<String> = v.split_whitespace().map(str::to_string).collect();
                match k.as_str() {
                    "types" => types_deb = vals.iter().any(|t| t == "deb"),
                    "uris" => uris.extend(vals),
                    "suites" => suites.extend(vals),
                    "components" => components.extend(vals),
                    _ => {}
                }
            }
        }
        if !types_deb {
            continue;
        }
        for uri in &uris {
            let clean_uri = uri.trim_end_matches('/').to_string();
            for suite in &suites {
                for comp in &components {
                    out.insert(RepoSource {
                        uri: clean_uri.clone(),
                        suite: suite.clone(),
                        component: comp.clone(),
                    });
                }
            }
        }
    }
}

fn parse_legacy_sources(text: &str, out: &mut BTreeSet<RepoSource>) {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut tokens = line.split_whitespace().peekable();
        if tokens.next() != Some("deb") {
            continue;
        }
        // Skip optional `[arch=... signed-by=...]` options
        if tokens.peek().is_some_and(|t| t.starts_with('[')) {
            for t in tokens.by_ref() {
                if t.ends_with(']') {
                    break;
                }
            }
        }
        let Some(uri) = tokens.next() else { continue };
        let Some(suite) = tokens.next() else { continue };
        let clean_uri = uri.trim_end_matches('/').to_string();
        for comp in tokens {
            if comp.starts_with('#') {
                break;
            }
            out.insert(RepoSource {
                uri: clean_uri.clone(),
                suite: suite.to_string(),
                component: comp.to_string(),
            });
        }
    }
}

fn list_filename(src: &RepoSource, arch: &str) -> String {
    let host_part = src
        .uri
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .replace('/', "_");
    format!("{host_part}_dists_{}_{}_binary-{arch}_Packages", src.suite, src.component)
}

fn meta_header(src: &RepoSource) -> String {
    format!("# MobileTerm-Repo-URI: {}\n# MobileTerm-Suite: {}\n", src.uri, src.suite)
}

/// Entrypoint for `apt`, `apt-get`, and `apt-cache`.
pub async fn run_apt<F>(
    rootfs: &RootfsManager,
    cmd_name: &str,
    args: &[String],
    mut emit: F,
) -> Result<()>
where
    F: FnMut(&str) + Send,
{
    let _ = rootfs.ensure_skeleton();
    let mut positional: Vec<String> = Vec::new();
    let mut _assume_yes = false;
    let mut list_installed = false;
    let mut list_upgradable = false;

    for a in args {
        match a.as_str() {
            "-y" | "--yes" | "--assume-yes" | "-q" | "-qq" | "--no-install-recommends" => {
                _assume_yes = true;
            }
            "--installed" => list_installed = true,
            "--upgradable" => list_upgradable = true,
            "-h" | "--help" => {
                emit(&apt_help(cmd_name));
                return Ok(());
            }
            "-v" | "--version" => {
                emit(&format!("{cmd_name} 2.9.30 ({}) [Debian 13 trixie]\r\n", rootfs.arch().debian_name()));
                return Ok(());
            }
            s if s.starts_with('-') => {}
            other => positional.push(other.to_string()),
        }
    }

    let Some((sub, rest)) = positional.split_first() else {
        emit(&apt_help(cmd_name));
        return Ok(());
    };

    match sub.as_str() {
        "update" => apt_update(rootfs, &mut emit).await,
        "upgrade" | "full-upgrade" | "dist-upgrade" => apt_upgrade(rootfs, &mut emit).await,
        "install" => apt_install(rootfs, rest, &mut emit).await,
        "remove" | "purge" => apt_remove(rootfs, rest, &mut emit),
        "search" => apt_search(rootfs, rest, &mut emit),
        "show" | "policy" => apt_show(rootfs, rest, &mut emit),
        "list" => apt_list(rootfs, list_installed, list_upgradable, rest, &mut emit),
        "clean" | "autoclean" => apt_clean(rootfs, &mut emit),
        "autoremove" => {
            emit("Reading package lists... Done\r\n0 upgraded, 0 newly installed, 0 to remove.\r\n");
            Ok(())
        }
        other => {
            emit(&format!("E: Invalid operation {other}\r\n"));
            Ok(())
        }
    }
}

fn apt_help(cmd_name: &str) -> String {
    format!(
        "Usage: {cmd_name} [options] command\r\n\r\n\
         Most used commands:\r\n\
         \x1b[36m  update\x1b[0m       - update list of available packages from Debian Trixie repos\r\n\
         \x1b[36m  upgrade\x1b[0m      - upgrade installed packages to newest versions\r\n\
         \x1b[36m  install\x1b[0m      - install packages (e.g. apt install nano htop curl)\r\n\
         \x1b[36m  remove\x1b[0m       - remove packages\r\n\
         \x1b[36m  search\x1b[0m       - search in package descriptions\r\n\
         \x1b[36m  show\x1b[0m         - show package details\r\n\
         \x1b[36m  list\x1b[0m         - list packages (--installed, --upgradable)\r\n\
         \x1b[36m  clean\x1b[0m        - erase downloaded .deb archive cache\r\n"
    )
}

async fn apt_update<F>(rootfs: &RootfsManager, emit: &mut F) -> Result<()>
where
    F: FnMut(&str) + Send,
{
    let root = rootfs.root();
    let arch = rootfs.arch().debian_name();
    let sources = load_sources(root);
    if sources.is_empty() {
        emit("W: No APT repositories configured in /etc/apt/sources.list\r\n");
        return Ok(());
    }

    let lists_dir = root.join("var/lib/apt/lists");
    fs::create_dir_all(&lists_dir)?;

    let client = reqwest::Client::builder()
        .user_agent("Debian APT-HTTP/1.3 (2.9.30) MobileTerm")
        .timeout(std::time::Duration::from_secs(45))
        .build()?;

    let mut idx = 1usize;
    let mut fetched_bytes = 0u64;
    let mut ok_count = 0usize;

    for src in &sources {
        let base = format!(
            "{}/dists/{}/{}/binary-{arch}",
            src.uri, src.suite, src.component
        );
        let xz_url = format!("{base}/Packages.xz");
        let gz_url = format!("{base}/Packages.gz");

        let (bytes, is_xz) = match client.get(&xz_url).send().await {
            Ok(resp) if resp.status().is_success() => {
                let data = resp.bytes().await?;
                (Some(data), true)
            }
            _ => match client.get(&gz_url).send().await {
                Ok(resp) if resp.status().is_success() => {
                    let data = resp.bytes().await?;
                    (Some(data), false)
                }
                _ => (None, false),
            },
        };

        let Some(compressed) = bytes else {
            // Optional suites like trixie-updates/contrib or security/non-free may be empty.
            continue;
        };

        let sz = compressed.len() as u64;
        fetched_bytes += sz;
        emit(&format!(
            "Get:{idx} {} {}/{} {arch} Packages [{}]\r\n",
            src.uri,
            src.suite,
            src.component,
            human_bytes(sz)
        ));
        idx += 1;

        let decompressed = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
            let mut out = Vec::new();
            if is_xz {
                XzDecoder::new(Cursor::new(compressed)).read_to_end(&mut out)?;
            } else {
                GzDecoder::new(Cursor::new(compressed)).read_to_end(&mut out)?;
            }
            Ok(out)
        })
        .await??;

        let mut content = meta_header(src).into_bytes();
        content.extend_from_slice(&decompressed);
        fs::write(lists_dir.join(list_filename(src, arch)), content)?;
        ok_count += 1;
    }

    emit(&format!("Fetched {} from {ok_count} repository indices.\r\n", human_bytes(fetched_bytes)));
    emit("Reading package lists... Done\r\n");

    let index = load_package_index(root);
    let installed = load_dpkg_status(root);
    let upgradable = count_upgradable(&index, &installed);
    if upgradable > 0 {
        emit(&format!(
            "\x1b[32m{upgradable} packages can be upgraded. Run 'apt list --upgradable' to see them.\x1b[0m\r\n"
        ));
    } else {
        emit(&format!("All packages are up to date ({} packages indexed).\r\n", index.len()));
    }
    Ok(())
}

async fn apt_install<F>(rootfs: &RootfsManager, pkgs: &[String], emit: &mut F) -> Result<()>
where
    F: FnMut(&str) + Send,
{
    if pkgs.is_empty() {
        emit("E: Specify one or more package names to install.\r\n");
        return Ok(());
    }
    let root = rootfs.root();
    let mut index = load_package_index(root);
    if index.is_empty() {
        emit("Package cache is empty — running 'apt update' first...\r\n");
        apt_update(rootfs, emit).await?;
        index = load_package_index(root);
    }

    let mut installed = load_dpkg_status(root);
    emit("Reading package lists... Done\r\nBuilding dependency tree... Done\r\n");

    let mut to_install: Vec<PackageEntry> = Vec::new();
    let mut queued: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();

    for req in pkgs {
        if !index.contains_key(req) {
            emit(&format!("E: Unable to locate package {req}\r\n"));
            return Ok(());
        }
        queue.push_back(req.clone());
    }

    while let Some(name) = queue.pop_front() {
        if installed.contains_key(&name) || queued.contains(&name) {
            continue;
        }
        let Some(entry) = index.get(&name).cloned() else {
            continue;
        };
        queued.insert(name);
        // Resolve direct dependencies (cap depth naturally via `queued`).
        for dep_group in &entry.depends {
            // Handle alternatives `a | b`
            let mut satisfied = false;
            let mut candidate = None;
            for alt in dep_group.split('|') {
                let dep_name = clean_dep_name(alt);
                if dep_name.is_empty() {
                    continue;
                }
                if installed.contains_key(&dep_name) || queued.contains(&dep_name) {
                    satisfied = true;
                    break;
                }
                if candidate.is_none() && index.contains_key(&dep_name) {
                    candidate = Some(dep_name);
                }
            }
            if !satisfied {
                if let Some(c) = candidate {
                    queue.push_back(c);
                }
            }
        }
        to_install.push(entry);
    }

    if to_install.is_empty() {
        for req in pkgs {
            if let Some(inst) = installed.get(req) {
                emit(&format!("{req} is already the newest version ({}).\r\n", inst.version));
            }
        }
        emit("0 upgraded, 0 newly installed, 0 to remove.\r\n");
        return Ok(());
    }

    let names: Vec<&str> = to_install.iter().map(|p| p.name.as_str()).collect();
    let total_dl: u64 = to_install.iter().map(|p| p.size).sum();
    let total_inst_kb: u64 = to_install.iter().map(|p| p.installed_size).sum();
    emit(&format!(
        "The following NEW packages will be installed:\r\n  \x1b[32m{}\x1b[0m\r\n\
         0 upgraded, {} newly installed, 0 to remove.\r\n\
         Need to get {} of archives. After this operation, {} of disk space will be used.\r\n",
        names.join(" "),
        to_install.len(),
        human_bytes(total_dl),
        human_bytes(total_inst_kb * 1024),
    ));

    download_and_unpack_packages(root, &to_install, &mut installed, emit).await?;
    save_dpkg_status(root, &installed)?;
    Ok(())
}

async fn apt_upgrade<F>(rootfs: &RootfsManager, emit: &mut F) -> Result<()>
where
    F: FnMut(&str) + Send,
{
    let root = rootfs.root();
    let mut index = load_package_index(root);
    if index.is_empty() {
        emit("Package cache is empty — running 'apt update' first...\r\n");
        apt_update(rootfs, emit).await?;
        index = load_package_index(root);
    }
    let mut installed = load_dpkg_status(root);
    let mut upgrades = Vec::new();
    for (name, inst) in &installed {
        if let Some(avail) = index.get(name) {
            if version_is_newer(&avail.version, &inst.version) {
                upgrades.push(avail.clone());
            }
        }
    }

    emit("Reading package lists... Done\r\nCalculating upgrade... Done\r\n");
    if upgrades.is_empty() {
        emit("0 upgraded, 0 newly installed, 0 to remove.\r\n");
        return Ok(());
    }

    let names: Vec<&str> = upgrades.iter().map(|p| p.name.as_str()).collect();
    let total_dl: u64 = upgrades.iter().map(|p| p.size).sum();
    emit(&format!(
        "The following packages will be upgraded:\r\n  \x1b[33m{}\x1b[0m\r\n\
         {} upgraded, 0 newly installed, 0 to remove.\r\n\
         Need to get {} of archives.\r\n",
        names.join(" "),
        upgrades.len(),
        human_bytes(total_dl),
    ));

    download_and_unpack_packages(root, &upgrades, &mut installed, emit).await?;
    save_dpkg_status(root, &installed)?;
    Ok(())
}

async fn download_and_unpack_packages<F>(
    root: &Path,
    pkgs: &[PackageEntry],
    installed: &mut BTreeMap<String, InstalledPkg>,
    emit: &mut F,
) -> Result<()>
where
    F: FnMut(&str) + Send,
{
    let archives_dir = root.join("var/cache/apt/archives");
    fs::create_dir_all(&archives_dir)?;
    let client = reqwest::Client::builder()
        .user_agent("Debian APT-HTTP/1.3 (2.9.30) MobileTerm")
        .timeout(std::time::Duration::from_secs(60))
        .build()?;

    let mut downloaded: Vec<(&PackageEntry, PathBuf)> = Vec::new();
    for (i, pkg) in pkgs.iter().enumerate() {
        let url = format!("{}/{}", pkg.repo_uri.trim_end_matches('/'), pkg.filename);
        let file_name = Path::new(&pkg.filename)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("pkg.deb");
        let deb_path = archives_dir.join(file_name);

        if !deb_path.exists() {
            emit(&format!(
                "Get:{} {} {}/{} {} {} [{}]\r\n",
                i + 1,
                pkg.repo_uri,
                pkg.suite,
                pkg.arch,
                pkg.name,
                pkg.version,
                human_bytes(pkg.size)
            ));
            let resp = client
                .get(&url)
                .send()
                .await
                .with_context(|| format!("failed to download {url}"))?
                .error_for_status()
                .with_context(|| format!("HTTP error downloading {url}"))?;
            let bytes = resp.bytes().await?;
            fs::write(&deb_path, &bytes)?;
        }
        downloaded.push((pkg, deb_path));
    }

    for (pkg, deb_path) in downloaded {
        emit(&format!("Unpacking {} ({}) ...\r\n", pkg.name, pkg.version));
        let root_clone = root.to_path_buf();
        let deb_clone = deb_path.clone();
        let files = tokio::task::spawn_blocking(move || extract_deb_data(&deb_clone, &root_clone))
            .await??;

        let list_path = root.join("var/lib/dpkg/info").join(format!("{}.list", pkg.name));
        let _ = fs::create_dir_all(root.join("var/lib/dpkg/info"));
        let _ = fs::write(list_path, files.join("\n") + "\n");

        let stanza = format!(
            "Package: {}\nStatus: install ok installed\nArchitecture: {}\nVersion: {}\nDescription: {}\n",
            pkg.name, pkg.arch, pkg.version, pkg.description
        );
        installed.insert(
            pkg.name.clone(),
            InstalledPkg {
                name: pkg.name.clone(),
                status: "install ok installed".into(),
                arch: pkg.arch.clone(),
                version: pkg.version.clone(),
                description: pkg.description.clone(),
                raw_stanza: stanza,
            },
        );
        emit(&format!("Setting up {} ({}) ...\r\n", pkg.name, pkg.version));
    }
    Ok(())
}

fn apt_remove<F>(rootfs: &RootfsManager, pkgs: &[String], emit: &mut F) -> Result<()>
where
    F: FnMut(&str),
{
    if pkgs.is_empty() {
        emit("E: Specify one or more package names to remove.\r\n");
        return Ok(());
    }
    let root = rootfs.root();
    let mut installed = load_dpkg_status(root);
    let mut removed = 0usize;
    for name in pkgs {
        if installed.remove(name).is_none() {
            emit(&format!("Package '{name}' is not installed, so not removed\r\n"));
            continue;
        }
        emit(&format!("Removing {name} ...\r\n"));
        let list_path = root.join("var/lib/dpkg/info").join(format!("{name}.list"));
        if let Ok(list) = fs::read_to_string(&list_path) {
            for rel in list.lines().rev() {
                let p = root.join(rel.trim_start_matches('/'));
                if p.is_file() || p.is_symlink() {
                    let _ = fs::remove_file(&p);
                }
            }
            let _ = fs::remove_file(&list_path);
        }
        removed += 1;
    }
    save_dpkg_status(root, &installed)?;
    emit(&format!("0 upgraded, 0 newly installed, {removed} to remove.\r\n"));
    Ok(())
}

fn apt_search<F>(rootfs: &RootfsManager, terms: &[String], emit: &mut F) -> Result<()>
where
    F: FnMut(&str) + Send,
{
    if terms.is_empty() {
        emit("E: You must give at least one search pattern\r\n");
        return Ok(());
    }
    let root = rootfs.root();
    let index = load_package_index(root);
    if index.is_empty() {
        emit("No package lists cached yet. Run \x1b[36mapt update\x1b[0m first.\r\n");
        return Ok(());
    }
    let installed = load_dpkg_status(root);
    let needles: Vec<String> = terms.iter().map(|t| t.to_ascii_lowercase()).collect();

    emit("Sorting... Done\r\nFull Text Search... Done\r\n");
    let mut shown = 0usize;
    for pkg in index.values() {
        let hay = format!("{} {}", pkg.name, pkg.description).to_ascii_lowercase();
        if needles.iter().all(|n| hay.contains(n)) {
            let tag = if installed.contains_key(&pkg.name) {
                " [installed]"
            } else {
                ""
            };
            emit(&format!(
                "\x1b[1;32m{}\x1b[0m/{} {} {}{tag}\r\n  {}\r\n\r\n",
                pkg.name, pkg.suite, pkg.version, pkg.arch, pkg.description
            ));
            shown += 1;
            if shown >= 40 {
                emit("\x1b[90m... (showing first 40 matches; refine your search term)\x1b[0m\r\n");
                break;
            }
        }
    }
    if shown == 0 {
        emit("No matching packages found.\r\n");
    }
    Ok(())
}

fn apt_show<F>(rootfs: &RootfsManager, pkgs: &[String], emit: &mut F) -> Result<()>
where
    F: FnMut(&str) + Send,
{
    let root = rootfs.root();
    let index = load_package_index(root);
    let installed = load_dpkg_status(root);
    for name in pkgs {
        if let Some(p) = index.get(name) {
            emit(&format!(
                "Package: {}\r\nVersion: {}\r\nArchitecture: {}\r\nSection: {}\r\n\
                 Download-Size: {}\r\nInstalled-Size: {} kB\r\nDepends: {}\r\n\
                 APT-Sources: {} {}\r\nDescription: {}\r\n\r\n",
                p.name,
                p.version,
                p.arch,
                p.section,
                human_bytes(p.size),
                p.installed_size,
                if p.depends.is_empty() { "(none)".into() } else { p.depends.join(", ") },
                p.repo_uri,
                p.suite,
                p.description,
            ));
        } else if let Some(i) = installed.get(name) {
            emit(&format!(
                "Package: {}\r\nVersion: {}\r\nArchitecture: {}\r\nStatus: {}\r\nDescription: {}\r\n\r\n",
                i.name, i.version, i.arch, i.status, i.description
            ));
        } else {
            emit(&format!("N: Unable to locate package {name}\r\n"));
        }
    }
    Ok(())
}

fn apt_list<F>(
    rootfs: &RootfsManager,
    only_installed: bool,
    only_upgradable: bool,
    filter: &[String],
    emit: &mut F,
) -> Result<()>
where
    F: FnMut(&str) + Send,
{
    let root = rootfs.root();
    let installed = load_dpkg_status(root);
    let index = load_package_index(root);
    let pat = filter.first().map(|s| s.to_ascii_lowercase());

    emit("Listing... Done\r\n");
    if only_upgradable {
        for (name, inst) in &installed {
            if let Some(avail) = index.get(name) {
                if version_is_newer(&avail.version, &inst.version) {
                    emit(&format!(
                        "\x1b[1;32m{name}\x1b[0m/{} {} {} [upgradable from: {}]\r\n",
                        avail.suite, avail.version, avail.arch, inst.version
                    ));
                }
            }
        }
        return Ok(());
    }

    if only_installed || index.is_empty() {
        for inst in installed.values() {
            if pat.as_ref().is_some_and(|p| !inst.name.to_ascii_lowercase().contains(p)) {
                continue;
            }
            emit(&format!(
                "\x1b[1;32m{}\x1b[0m/trixie,now {} {} [installed]\r\n",
                inst.name, inst.version, inst.arch
            ));
        }
    } else {
        let mut shown = 0usize;
        for pkg in index.values() {
            if pat.as_ref().is_some_and(|p| !pkg.name.to_ascii_lowercase().contains(p)) {
                continue;
            }
            let tag = if installed.contains_key(&pkg.name) { " [installed]" } else { "" };
            emit(&format!(
                "\x1b[1;32m{}\x1b[0m/{} {} {}{tag}\r\n",
                pkg.name, pkg.suite, pkg.version, pkg.arch
            ));
            shown += 1;
            if shown >= 80 {
                emit("\x1b[90m... (use 'apt list --installed' or 'apt search <name>')\x1b[0m\r\n");
                break;
            }
        }
    }
    Ok(())
}

fn apt_clean<F>(rootfs: &RootfsManager, emit: &mut F) -> Result<()>
where
    F: FnMut(&str) + Send,
{
    let dir = rootfs.root().join("var/cache/apt/archives");
    let mut freed = 0u64;
    if let Ok(entries) = fs::read_dir(&dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) == Some("deb") {
                if let Ok(m) = fs::metadata(&p) {
                    freed += m.len();
                }
                let _ = fs::remove_file(&p);
            }
        }
    }
    emit(&format!("Cleaned APT archive cache ({} freed).\r\n", human_bytes(freed)));
    Ok(())
}

/// Entrypoint for `dpkg`.
pub fn run_dpkg<F>(rootfs: &RootfsManager, cwd: &Path, args: &[String], mut emit: F) -> Result<()>
where
    F: FnMut(&str),
{
    let root = rootfs.root();
    let Some(first) = args.first().map(String::as_str) else {
        emit("Usage: dpkg -l [pattern] | -L <pkg> | -s <pkg> | -i <file.deb> | -r <pkg> | --print-architecture\r\n");
        return Ok(());
    };
    match first {
        "--print-architecture" => {
            emit(&format!("{}\r\n", rootfs.arch().debian_name()));
        }
        "-l" | "--list" => {
            let installed = load_dpkg_status(root);
            let pat = args.get(1).map(|s| s.to_ascii_lowercase());
            emit("Desired=Unknown/Install/Remove/Purge/Hold\r\n");
            emit("| Status=Not/Inst/Conf-files/Unpacked/halF-conf/Half-inst/trig-aWait/Trig-pend\r\n");
            emit("||/ Name                 Version          Architecture Description\r\n");
            emit("+++-====================-================-============-==============================\r\n");
            for pkg in installed.values() {
                if pat.as_ref().is_some_and(|p| !pkg.name.to_ascii_lowercase().contains(p)) {
                    continue;
                }
                emit(&format!(
                    "ii  {:<20} {:<16} {:<12} {}\r\n",
                    truncate(&pkg.name, 20),
                    truncate(&pkg.version, 16),
                    truncate(&pkg.arch, 12),
                    truncate(&pkg.description, 44),
                ));
            }
        }
        "-L" | "--listfiles" => {
            let Some(name) = args.get(1) else {
                emit("dpkg: -L requires a package name\r\n");
                return Ok(());
            };
            let list_path = root.join("var/lib/dpkg/info").join(format!("{name}.list"));
            match fs::read_to_string(&list_path) {
                Ok(s) => emit(&s.replace('\n', "\r\n")),
                Err(_) => emit(&format!("dpkg-query: package '{name}' has no file list recorded\r\n")),
            }
        }
        "-s" | "--status" => {
            let Some(name) = args.get(1) else {
                emit("dpkg: -s requires a package name\r\n");
                return Ok(());
            };
            let installed = load_dpkg_status(root);
            if let Some(p) = installed.get(name) {
                emit(&p.raw_stanza.replace('\n', "\r\n"));
                emit("\r\n");
            } else {
                emit(&format!("dpkg-query: package '{name}' is not installed\r\n"));
            }
        }
        "-i" | "--install" => {
            let Some(file_arg) = args.get(1) else {
                emit("dpkg: -i requires a .deb file path\r\n");
                return Ok(());
            };
            let guest = if file_arg.starts_with('/') {
                PathBuf::from(file_arg)
            } else {
                cwd.join(file_arg)
            };
            let host = root.join(guest.strip_prefix("/").unwrap_or(&guest));
            let files = extract_deb_data(&host, root)?;
            emit(&format!("Unpacked {} ({} files installed).\r\n", file_arg, files.len()));
        }
        "-r" | "--remove" => {
            apt_remove(rootfs, &args[1..], &mut emit)?;
        }
        other => {
            emit(&format!("dpkg: unknown option '{other}'\r\n"));
        }
    }
    Ok(())
}

/// Extract `data.tar.xz` or `data.tar.gz` from a Debian `.deb` (`ar` archive) into `dest_root`.
pub fn extract_deb_data(deb_path: &Path, dest_root: &Path) -> Result<Vec<String>> {
    let data = fs::read(deb_path).with_context(|| format!("reading {}", deb_path.display()))?;
    if !data.starts_with(b"!<arch>\n") {
        bail!("not a valid Debian .deb (ar) archive");
    }
    let mut pos = 8usize;
    while pos + 60 <= data.len() {
        let header = &data[pos..pos + 60];
        let name = std::str::from_utf8(&header[0..16])
            .unwrap_or("")
            .trim()
            .trim_end_matches('/');
        let size_str = std::str::from_utf8(&header[48..58]).unwrap_or("0").trim();
        let size: usize = size_str.parse().unwrap_or(0);
        let body_start = pos + 60;
        let body_end = (body_start + size).min(data.len());
        let body = &data[body_start..body_end];

        if name == "data.tar.xz" || name == "data.tar.gz" || name == "data.tar" {
            let reader: Box<dyn Read> = if name.ends_with(".xz") {
                Box::new(XzDecoder::new(Cursor::new(body)))
            } else if name.ends_with(".gz") {
                Box::new(GzDecoder::new(Cursor::new(body)))
            } else {
                Box::new(Cursor::new(body))
            };
            let mut archive = Archive::new(reader);
            let mut installed_files = Vec::new();
            for entry in archive.entries()? {
                let mut entry = entry?;
                let raw_path = entry.path()?.into_owned();
                let rel = raw_path
                    .strip_prefix("./")
                    .or_else(|_| raw_path.strip_prefix("/"))
                    .unwrap_or(&raw_path)
                    .to_path_buf();
                if rel.as_os_str().is_empty()
                    || rel.components().any(|c| matches!(c, Component::ParentDir))
                {
                    continue;
                }
                let target = dest_root.join(&rel);
                let et = entry.header().entry_type();
                if et.is_dir() {
                    let _ = fs::create_dir_all(&target);
                } else if et.is_file() {
                    if let Some(p) = target.parent() {
                        let _ = fs::create_dir_all(p);
                    }
                    let _ = entry.unpack(&target);
                    installed_files.push(format!("/{}", rel.display()));
                } else if et.is_symlink() {
                    #[cfg(unix)]
                    if let Ok(Some(link)) = entry.link_name() {
                        if let Some(p) = target.parent() {
                            let _ = fs::create_dir_all(p);
                        }
                        let _ = fs::remove_file(&target);
                        let _ = std::os::unix::fs::symlink(link, &target);
                        installed_files.push(format!("/{}", rel.display()));
                    }
                }
            }
            return Ok(installed_files);
        }

        // `ar` members are 2-byte aligned.
        pos = body_end + (size & 1);
    }
    bail!("no supported data.tar.{{xz,gz}} member found in {}", deb_path.display())
}

pub fn load_package_index(root: &Path) -> BTreeMap<String, PackageEntry> {
    let mut map = BTreeMap::new();
    let lists_dir = root.join("var/lib/apt/lists");
    let Ok(entries) = fs::read_dir(&lists_dir) else {
        return map;
    };
    for e in entries.flatten() {
        let p = e.path();
        if !p.file_name().and_then(|s| s.to_str()).is_some_and(|n| n.ends_with("_Packages")) {
            continue;
        }
        let Ok(text) = fs::read_to_string(&p) else { continue };
        let mut repo_uri = "http://deb.debian.org/debian".to_string();
        let mut suite = "trixie".to_string();
        for line in text.lines().take(4) {
            if let Some(u) = line.strip_prefix("# MobileTerm-Repo-URI: ") {
                repo_uri = u.trim().to_string();
            } else if let Some(s) = line.strip_prefix("# MobileTerm-Suite: ") {
                suite = s.trim().to_string();
            }
        }
        for stanza in text.split("\n\n") {
            if let Some(pkg) = parse_package_stanza(stanza, &repo_uri, &suite) {
                let replace = match map.get(&pkg.name) {
                    None => true,
                    Some(prev) => version_is_newer(&pkg.version, &prev.version),
                };
                if replace {
                    map.insert(pkg.name.clone(), pkg);
                }
            }
        }
    }
    map
}

fn parse_package_stanza(stanza: &str, repo_uri: &str, suite: &str) -> Option<PackageEntry> {
    let mut name = String::new();
    let mut version = String::new();
    let mut arch = String::new();
    let mut section = String::new();
    let mut depends = Vec::new();
    let mut size = 0u64;
    let mut installed_size = 0u64;
    let mut filename = String::new();
    let mut description = String::new();

    for line in stanza.lines() {
        if line.starts_with('#') || line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else { continue };
        let v = v.trim();
        match k {
            "Package" => name = v.to_string(),
            "Version" => version = v.to_string(),
            "Architecture" => arch = v.to_string(),
            "Section" => section = v.to_string(),
            "Depends" => {
                depends = v
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            "Size" => size = v.parse().unwrap_or(0),
            "Installed-Size" => installed_size = v.parse().unwrap_or(0),
            "Filename" => filename = v.to_string(),
            "Description" => description = v.to_string(),
            _ => {}
        }
    }
    if name.is_empty() || version.is_empty() || filename.is_empty() {
        return None;
    }
    Some(PackageEntry {
        name,
        version,
        arch,
        section,
        depends,
        size,
        installed_size,
        filename,
        description,
        repo_uri: repo_uri.to_string(),
        suite: suite.to_string(),
    })
}

pub fn load_dpkg_status(root: &Path) -> BTreeMap<String, InstalledPkg> {
    let mut map = BTreeMap::new();
    let Ok(text) = fs::read_to_string(root.join("var/lib/dpkg/status")) else {
        return map;
    };
    for stanza in text.split("\n\n") {
        let stanza = stanza.trim();
        if stanza.is_empty() {
            continue;
        }
        let mut name = String::new();
        let mut status = String::new();
        let mut arch = String::new();
        let mut version = String::new();
        let mut description = String::new();
        for line in stanza.lines() {
            if line.starts_with(' ') || line.starts_with('\t') {
                continue;
            }
            if let Some((k, v)) = line.split_once(':') {
                let v = v.trim();
                match k {
                    "Package" => name = v.to_string(),
                    "Status" => status = v.to_string(),
                    "Architecture" => arch = v.to_string(),
                    "Version" => version = v.to_string(),
                    "Description" => description = v.to_string(),
                    _ => {}
                }
            }
        }
        if !name.is_empty() && status.contains("installed") {
            map.insert(
                name.clone(),
                InstalledPkg {
                    name,
                    status,
                    arch,
                    version,
                    description,
                    raw_stanza: stanza.to_string(),
                },
            );
        }
    }
    map
}

fn save_dpkg_status(root: &Path, installed: &BTreeMap<String, InstalledPkg>) -> Result<()> {
    let mut out = String::new();
    for pkg in installed.values() {
        out.push_str(pkg.raw_stanza.trim());
        out.push_str("\n\n");
    }
    let path = root.join("var/lib/dpkg/status");
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    fs::write(path, out)?;
    Ok(())
}

fn count_upgradable(
    index: &BTreeMap<String, PackageEntry>,
    installed: &BTreeMap<String, InstalledPkg>,
) -> usize {
    installed
        .iter()
        .filter(|(name, inst)| {
            index.get(*name).is_some_and(|avail| version_is_newer(&avail.version, &inst.version))
        })
        .count()
}

fn clean_dep_name(raw: &str) -> String {
    raw.trim()
        .split_whitespace()
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_string()
}

/// Simplified Debian version comparison (`epoch:upstream-revision`).
pub fn version_is_newer(candidate: &str, current: &str) -> bool {
    if candidate == current {
        return false;
    }
    let (e1, r1) = split_epoch(candidate);
    let (e2, r2) = split_epoch(current);
    if e1 != e2 {
        return e1 > e2;
    }
    compare_alnum_chunks(r1, r2) == std::cmp::Ordering::Greater
}

fn split_epoch(v: &str) -> (u64, &str) {
    match v.split_once(':') {
        Some((e, rest)) => (e.parse().unwrap_or(0), rest),
        None => (0, v),
    }
}

fn compare_alnum_chunks(mut a: &str, mut b: &str) -> std::cmp::Ordering {
    while !a.is_empty() || !b.is_empty() {
        let a_non = a.find(|c: char| c.is_ascii_digit()).unwrap_or(a.len());
        let b_non = b.find(|c: char| c.is_ascii_digit()).unwrap_or(b.len());
        let cmp = a[..a_non].cmp(&b[..b_non]);
        if cmp != std::cmp::Ordering::Equal {
            return cmp;
        }
        a = &a[a_non..];
        b = &b[b_non..];

        let a_num = a.find(|c: char| !c.is_ascii_digit()).unwrap_or(a.len());
        let b_num = b.find(|c: char| !c.is_ascii_digit()).unwrap_or(b.len());
        let na: u128 = a[..a_num].parse().unwrap_or(0);
        let nb: u128 = b[..b_num].parse().unwrap_or(0);
        if na != nb {
            return na.cmp(&nb);
        }
        a = &a[a_num..];
        b = &b[b_num..];
    }
    std::cmp::Ordering::Equal
}

pub fn human_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} kB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_deb822_and_legacy_sources() {
        let mut set = BTreeSet::new();
        parse_deb822_sources(
            "Types: deb\nURIs: http://deb.debian.org/debian\nSuites: trixie trixie-updates\nComponents: main contrib\n",
            &mut set,
        );
        assert_eq!(set.len(), 4);
        parse_legacy_sources(
            "deb [arch=arm64] http://deb.debian.org/debian-security trixie-security main non-free-firmware\n",
            &mut set,
        );
        assert_eq!(set.len(), 6);
    }

    #[test]
    fn compares_debian_versions() {
        assert!(version_is_newer("1:9.9p2-2", "1:9.9p2-1"));
        assert!(version_is_newer("2.10.0-1", "2.9.30-1"));
        assert!(!version_is_newer("1.0", "1.0"));
        assert!(!version_is_newer("1.0", "1:0.1"));
    }
}
