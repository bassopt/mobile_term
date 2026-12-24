//! Guest path resolution confined to the rootfs.
//!
//! Every guest path goes through [`resolve`], which walks it one component at a
//! time and follows symlinks *inside* the rootfs: absolute link targets restart
//! at the rootfs, and `..` never climbs above it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

const MAX_LINKS: usize = 40;

pub struct Resolved {
    /// Normalized absolute guest path with all followed symlinks expanded.
    pub guest: String,
    /// Matching host path. No component above the last one is a symlink.
    pub host: PathBuf,
}

/// Host directories that appear inside a rootfs, as `(rootfs, guest dir, host dir)`.
static MOUNTS: RwLock<Vec<(PathBuf, String, PathBuf)>> = RwLock::new(Vec::new());

/// Make host directory `source` appear at guest path `target` of the rootfs at `root`.
pub fn mount(root: &Path, target: &str, source: &Path) {
    let mut mounts = MOUNTS.write().unwrap_or_else(|e| e.into_inner());
    mounts.retain(|(r, t, _)| r != root || t != target);
    mounts.push((root.to_path_buf(), target.to_string(), source.to_path_buf()));
}

/// Host path of the guest directory named by `stack`, whose symlinks are already expanded.
fn host_of(root: &Path, stack: &[String]) -> PathBuf {
    let guest = join(stack);
    let mounts = MOUNTS.read().unwrap_or_else(|e| e.into_inner());
    for (r, target, source) in mounts.iter() {
        if r != root {
            continue;
        }
        if let Some(rest) = guest.strip_prefix(target.as_str()) {
            if rest.is_empty() {
                return source.clone();
            }
            if let Some(rest) = rest.strip_prefix('/') {
                return source.join(rest);
            }
        }
    }
    stack.iter().fold(root.to_path_buf(), |path, part| path.join(part))
}

fn join(stack: &[String]) -> String {
    format!("/{}", stack.join("/"))
}

/// Resolve `path` relative to guest directory `cwd`. `follow_last` controls
/// whether a symlink in the final position is followed (`stat`) or kept (`lstat`).
pub fn resolve(root: &Path, cwd: &str, path: &str, follow_last: bool) -> io::Result<Resolved> {
    let full = if path.starts_with('/') { path.to_string() } else { format!("{cwd}/{path}") };
    // A trailing slash means "the directory this names", so follow the link.
    let follow_last = follow_last || full.ends_with('/');
    let mut todo: Vec<String> = full.split('/').rev().map(str::to_string).collect();
    let mut stack: Vec<String> = Vec::new();
    let mut host = root.to_path_buf();
    let mut links = 0;
    while let Some(comp) = todo.pop() {
        match comp.as_str() {
            "" | "." => continue,
            ".." => {
                if stack.pop().is_some() {
                    host = host_of(root, &stack);
                }
                continue;
            }
            _ => {}
        }
        stack.push(comp);
        host = host_of(root, &stack);
        let last = todo.iter().all(|c| c.is_empty() || c == ".");
        if last && !follow_last {
            continue;
        }
        if let Ok(target) = fs::read_link(&host) {
            links += 1;
            if links > MAX_LINKS {
                return Err(io::Error::from_raw_os_error(libc::ELOOP));
            }
            let target = target.to_string_lossy().into_owned();
            stack.pop();
            if target.starts_with('/') {
                stack.clear();
            }
            host = host_of(root, &stack);
            todo.extend(target.split('/').rev().map(str::to_string));
        }
    }
    Ok(Resolved { guest: join(&stack), host })
}

/// Host path for `path`, following a final symlink. Unresolvable loops map to a
/// path that does not exist.
pub fn host_path(root: &Path, cwd: &str, path: &str) -> PathBuf {
    resolve(root, cwd, path, true)
        .map(|r| r.host)
        .unwrap_or_else(|_| root.join(".symlink-loop"))
}

/// Host path for `path` without following a final symlink (for unlink/rename).
pub fn link_path(root: &Path, cwd: &str, path: &str) -> PathBuf {
    resolve(root, cwd, path, false)
        .map(|r| r.host)
        .unwrap_or_else(|_| root.join(".symlink-loop"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symlinks_and_dotdot_stay_inside_root() {
        let dir = std::env::temp_dir().join(format!("mterm-vfs-{}", std::process::id()));
        let root = dir.join("root");
        fs::create_dir_all(root.join("usr/bin")).unwrap();
        std::os::unix::fs::symlink("/etc", root.join("abs")).unwrap();
        std::os::unix::fs::symlink("../../../..", root.join("up")).unwrap();
        std::os::unix::fs::symlink("usr/bin", root.join("bin")).unwrap();
        for p in ["/abs/passwd", "/up/outside", "/../../outside", "up/../../x"] {
            assert!(host_path(&root, "/", p).starts_with(&root), "{p}");
        }
        assert_eq!(host_path(&root, "/", "/abs/passwd"), root.join("etc/passwd"));
        assert_eq!(host_path(&root, "/", "/bin/ls"), root.join("usr/bin/ls"));
        assert_eq!(resolve(&root, "/usr", "bin/..", true).unwrap().guest, "/usr");
        assert_eq!(link_path(&root, "/", "/bin"), root.join("bin"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn mounted_directories_are_reached_only_through_their_target() {
        let dir = std::env::temp_dir().join(format!("mterm-mount-{}", std::process::id()));
        let (root, shared) = (dir.join("root"), dir.join("shared"));
        fs::create_dir_all(root.join("mnt/shared")).unwrap();
        fs::create_dir_all(shared.join("sub")).unwrap();
        std::os::unix::fs::symlink("/mnt/shared", root.join("link")).unwrap();
        std::os::unix::fs::symlink("../../etc", shared.join("out")).unwrap();
        mount(&root, "/mnt/shared", &shared);
        assert_eq!(host_path(&root, "/", "/mnt/shared"), shared);
        assert_eq!(host_path(&root, "/", "/link/sub/a"), shared.join("sub/a"));
        assert_eq!(host_path(&root, "/", "/mnt/shared/sub/../.."), root.join("mnt"));
        assert_eq!(host_path(&root, "/", "/mnt/shared/out/passwd"), root.join("etc/passwd"));
        assert_eq!(host_path(&root, "/", "/mnt/shared/.."), root.join("mnt"));
        assert_eq!(host_path(&root, "/", "/mnt/sharedx"), root.join("mnt/sharedx"));
        let _ = fs::remove_dir_all(dir);
    }
}
