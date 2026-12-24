//! Tar extraction that cannot write outside its destination.

use crate::vfs;
use std::fs::{self, File, Permissions};
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use tar::{Entry, EntryType};

/// Extract one entry as `rel` below `root`. Symlinks already on the way (from
/// this or an earlier archive) are resolved inside `root`.
pub fn extract_entry<R: Read>(entry: &mut Entry<'_, R>, root: &Path, rel: &str) -> io::Result<()> {
    let target = vfs::link_path(root, "/", rel);
    if target == root {
        return Ok(());
    }
    let parent = target.parent().unwrap_or(root);
    let kind = entry.header().entry_type();
    let mode = entry.header().mode().unwrap_or(0o644) & 0o7777;
    let replace = || -> io::Result<()> {
        fs::create_dir_all(parent)?;
        match fs::symlink_metadata(&target) {
            Ok(m) if !m.is_dir() => fs::remove_file(&target),
            _ => Ok(()),
        }
    };
    match kind {
        EntryType::Directory => {
            // A symlinked directory (usrmerge) stays a symlink.
            if fs::symlink_metadata(&target).is_ok_and(|m| m.is_symlink()) {
                return Ok(());
            }
            fs::create_dir_all(&target)?;
            fs::set_permissions(&target, Permissions::from_mode(mode | 0o700))
        }
        EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse => {
            replace()?;
            let mut out = File::create(&target)?;
            io::copy(entry, &mut out)?;
            out.set_permissions(Permissions::from_mode(mode | 0o600))
        }
        EntryType::Symlink => {
            let Some(link) = entry.link_name()? else { return Ok(()) };
            replace()?;
            std::os::unix::fs::symlink(link, &target)
        }
        EntryType::Link => {
            let Some(link) = entry.link_name()? else { return Ok(()) };
            let source = vfs::host_path(root, "/", &link.to_string_lossy());
            replace()?;
            // Some sandboxes forbid hard links.
            fs::hard_link(&source, &target).or_else(|_| fs::copy(&source, &target).map(drop))
        }
        _ => Ok(()), // device nodes and FIFOs are provided by the emulator
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symlink_then_file_cannot_escape() {
        let dir = std::env::temp_dir().join(format!("mterm-tar-{}", std::process::id()));
        let (root, outside) = (dir.join("root"), dir.join("outside"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(EntryType::Symlink);
        h.set_size(0);
        h.set_mode(0o777);
        b.append_link(&mut h, "x", &outside).unwrap();
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(EntryType::Regular);
        h.set_size(2);
        h.set_mode(0o644);
        b.append_data(&mut h, "x/file", &b"hi"[..]).unwrap();
        let bytes = b.into_inner().unwrap();
        for e in tar::Archive::new(&bytes[..]).entries().unwrap() {
            let mut e = e.unwrap();
            let rel = e.path().unwrap().to_string_lossy().into_owned();
            extract_entry(&mut e, &root, &rel).unwrap();
        }
        assert!(!outside.join("file").exists());
        let _ = fs::remove_dir_all(dir);
    }
}
