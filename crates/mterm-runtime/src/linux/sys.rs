//! The Linux riscv64 (asm-generic) system calls.


use super::elf;
use super::fd::{DirEntry, Fd, Kind, OpenFile, PipeEnd, PIPE_CAPACITY};
use super::procfs;
use super::signal::*;
use super::cpu::Cpu;
use super::{Kernel, Output, Proc, State, MAX_PROCESSES};
use crate::vfs;
use std::cell::Cell;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const MMAP_BASE: u64 = 0x10_0000_0000;
const MMAP_END: u64 = 0x30_0000_0000;
const MAX_IO: usize = 1 << 20;

const EPERM: i64 = 1;
const ENOENT: i64 = 2;
const ESRCH: i64 = 3;
pub const EINTR: i64 = 4;
const EIO: i64 = 5;
const ENOEXEC: i64 = 8;
pub const EBADF: i64 = 9;
const ECHILD: i64 = 10;
pub const EAGAIN: i64 = 11;
const ENOMEM: i64 = 12;
const EACCES: i64 = 13;
const EEXIST: i64 = 17;
const EXDEV: i64 = 18;
const ENODEV: i64 = 19;
const ENOTDIR: i64 = 20;
const EISDIR: i64 = 21;
pub const EINVAL: i64 = 22;
pub const EMFILE: i64 = 24;
const ENOTTY: i64 = 25;
const ENOSPC: i64 = 28;
const ESPIPE: i64 = 29;
const EPIPE: i64 = 32;
const ERANGE: i64 = 34;
const ENOSYS: i64 = 38;
const ENOTEMPTY: i64 = 39;
const ELOOP: i64 = 40;
const ENODATA: i64 = 61;
const EOPNOTSUPP: i64 = 95;
const ETIMEDOUT: i64 = 110;

pub const O_WRONLY: u32 = 1;
const O_CREAT: u32 = 0o100;
const O_EXCL: u32 = 0o200;
const O_TRUNC: u32 = 0o1000;
pub const O_APPEND: u32 = 0o2000;
pub const O_NONBLOCK: u32 = 0o4000;
const O_DIRECTORY: u32 = 0o200000;
const O_NOFOLLOW: u32 = 0o400000;
pub const O_CLOEXEC: u32 = 0o2000000;

const AT_FDCWD: i32 = -100;
const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
const AT_REMOVEDIR: u64 = 0x200;
const AT_EMPTY_PATH: u64 = 0x1000;

/// Host `errno` to Linux `errno`: the two differ on Apple platforms.
fn errno(e: &io::Error) -> i64 {
    match e.raw_os_error() {
        Some(libc::EPERM) => EPERM,
        Some(libc::ENOENT) => ENOENT,
        Some(libc::EACCES) => EACCES,
        Some(libc::EEXIST) => EEXIST,
        Some(libc::EXDEV) => EXDEV,
        Some(libc::ENOTDIR) => ENOTDIR,
        Some(libc::EISDIR) => EISDIR,
        Some(libc::EINVAL) => EINVAL,
        Some(libc::ENOSPC) => ENOSPC,
        Some(libc::ENOTEMPTY) => ENOTEMPTY,
        Some(libc::ELOOP) => ELOOP,
        Some(libc::EBADF) => EBADF,
        _ => match e.kind() {
            io::ErrorKind::NotFound => ENOENT,
            io::ErrorKind::PermissionDenied => EACCES,
            io::ErrorKind::AlreadyExists => EEXIST,
            io::ErrorKind::InvalidInput => EINVAL,
            _ => EIO,
        },
    }
}

pub fn host_errno(linux: i64) -> i32 {
    match linux {
        ENOENT => libc::ENOENT,
        EACCES => libc::EACCES,
        ENOEXEC => libc::ENOEXEC,
        ENOMEM => libc::ENOMEM,
        ELOOP => libc::ELOOP,
        _ => libc::EIO,
    }
}

fn done<T>(r: io::Result<T>) -> i64 {
    match r {
        Ok(_) => 0,
        Err(e) => -errno(&e),
    }
}

pub(super) enum Sys {
    Ret(i64),
    /// Retry this call later.
    Block,
    /// The call replaced the register state (`execve`, `rt_sigreturn`, `exit`).
    Jumped,
}

fn is_dev(path: &str) -> bool {
    matches!(
        path,
        "/dev/null" | "/dev/zero" | "/dev/full" | "/dev/random" | "/dev/urandom" | "/dev/tty" | "/dev/console"
    )
}

/// Metadata in the shape of both `struct stat` and `struct statx`.
#[derive(Default)]
struct Stat {
    dev: u64,
    ino: u64,
    mode: u32,
    nlink: u32,
    rdev: u64,
    size: u64,
    blocks: u64,
    atime: (i64, i64),
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Stat {
    fn of(m: &fs::Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            // Apple hosts report real permission bits on symlinks; Linux says 0777.
            mode: if m.is_symlink() { m.mode() | 0o777 } else { m.mode() },
            nlink: m.nlink() as u32,
            rdev: 0,
            size: m.len(),
            blocks: m.blocks(),
            atime: (m.atime(), m.atime_nsec()),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
        }
    }

    fn special(mode: u32, rdev: u64, ino: u64) -> Self {
        let now = now();
        let t = (now.as_secs() as i64, now.subsec_nanos() as i64);
        Self { dev: 5, ino, mode, nlink: 1, rdev, atime: t, mtime: t, ctime: t, ..Self::default() }
    }

    fn dev(path: &str) -> Self {
        let (major, minor) = match path {
            "/dev/null" => (1, 3),
            "/dev/zero" => (1, 5),
            "/dev/full" => (1, 7),
            "/dev/random" => (1, 8),
            "/dev/urandom" => (1, 9),
            _ => (136, 0),
        };
        Self::special(0o020666, major << 8 | minor, major << 8 | minor)
    }

    fn linux(&self) -> [u8; 128] {
        let mut b = [0u8; 128];
        let mut put = |at: usize, v: u64, n: usize| b[at..at + n].copy_from_slice(&v.to_le_bytes()[..n]);
        put(0, self.dev, 8);
        put(8, self.ino, 8);
        put(16, self.mode as u64, 4);
        put(20, self.nlink as u64, 4);
        put(32, self.rdev, 8);
        put(48, self.size, 8);
        put(56, 4096, 4);
        put(64, self.blocks, 8);
        for (at, t) in [(72, self.atime), (88, self.mtime), (104, self.ctime)] {
            put(at, t.0 as u64, 8);
            put(at + 8, t.1 as u64, 8);
        }
        b
    }

    fn statx(&self) -> [u8; 256] {
        let mut b = [0u8; 256];
        let mut put = |at: usize, v: u64, n: usize| b[at..at + n].copy_from_slice(&v.to_le_bytes()[..n]);
        put(0, 0x7ff, 4);
        put(4, 4096, 4);
        put(16, self.nlink as u64, 4);
        put(28, self.mode as u64, 2);
        put(32, self.ino, 8);
        put(40, self.size, 8);
        put(48, self.blocks, 8);
        for (at, t) in [(64, self.atime), (96, self.ctime), (112, self.mtime)] {
            put(at, t.0 as u64, 8);
            put(at + 8, t.1 as u64, 4);
        }
        put(128, self.rdev >> 8, 4);
        put(132, self.rdev & 0xff, 4);
        put(136, self.dev >> 8, 4);
        put(140, self.dev & 0xff, 4);
        b
    }
}

fn now() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
}

fn cpath(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

fn join_guest(base: &str, path: &str) -> String {
    if path.starts_with('/') {
        path.into()
    } else {
        format!("{}/{path}", base.trim_end_matches('/'))
    }
}

impl Kernel {
    /// Run the pending system call. Returns false if the process must wait.
    pub(super) fn syscall(&mut self, p: &mut Proc) -> bool {
        let nr = p.cpu.regs[17];
        let mut a = [0u64; 6];
        a.copy_from_slice(&p.cpu.regs[10..16]);
        let r = self.dispatch(p, nr, a);
        match r {
            Sys::Block => {
                p.cpu.pc -= 4;
                p.state = State::Blocked;
                false
            }
            Sys::Ret(v) => {
                p.cpu.regs[10] = v as u64;
                p.deadline = None;
                if matches!(nr, 72 | 73) {
                    if let Some(mask) = p.saved_mask.take() {
                        p.mask = mask;
                    }
                }
                true
            }
            Sys::Jumped => {
                p.deadline = None;
                true
            }
        }
    }

    fn guest_path(&self, p: &Proc, dirfd: i32, path: &str) -> Result<String, i64> {
        if path.starts_with('/') || dirfd == AT_FDCWD {
            return Ok(join_guest(&p.cwd, path));
        }
        let fd = p.fds.get(&dirfd).ok_or(-EBADF)?;
        match fd.file.kind {
            Kind::Dir { .. } => Ok(join_guest(&fd.file.path, path)),
            _ => Err(-ENOTDIR),
        }
    }

    /// Resolve a path argument to `(guest, host)`.
    fn resolve(&self, p: &Proc, dirfd: i32, addr: u64, follow: bool) -> Result<(String, PathBuf), i64> {
        let path = p.cpu.mem.read_cstring(addr);
        if path.is_empty() {
            return Err(-ENOENT);
        }
        let full = self.guest_path(p, dirfd, &path)?;
        // `/proc/self` is per-process, so rewrite it before touching the host.
        let full = match full.strip_prefix("/proc/self") {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("/proc/{}{rest}", p.pid),
            _ => full,
        };
        let r = vfs::resolve(&self.root, "/", &full, follow).map_err(|e| -errno(&e))?;
        Ok((r.guest, r.host))
    }

    fn stat_path(&self, p: &Proc, dirfd: i32, addr: u64, flags: u64) -> Result<Stat, i64> {
        let path = p.cpu.mem.read_cstring(addr);
        if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
            if dirfd == AT_FDCWD {
                return fs::metadata(vfs::host_path(&self.root, "/", &p.cwd))
                    .map(|m| Stat::of(&m))
                    .map_err(|e| -errno(&e));
            }
            return self.stat_fd(p, dirfd);
        }
        let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
        let (guest, host) = self.resolve(p, dirfd, addr, follow)?;
        if is_dev(&guest) {
            return Ok(Stat::dev(&guest));
        }
        if let Some(fd) = self.dev_fd(&guest) {
            return self.stat_fd(p, fd);
        }
        if let Some(node) = procfs::lookup(self, p, &guest) {
            return Ok(match node {
                procfs::Node::Dir(_) => Stat::special(0o040555, 0, procfs::ino(&guest)),
                procfs::Node::File(_) => Stat::special(0o100444, 0, procfs::ino(&guest)),
                procfs::Node::Link(t) if follow => fs::metadata(vfs::host_path(&self.root, "/", &t))
                    .map(|m| Stat::of(&m))
                    .map_err(|e| -errno(&e))?,
                procfs::Node::Link(_) => Stat::special(0o120777, 0, procfs::ino(&guest)),
            });
        }
        let meta = if follow { fs::metadata(&host) } else { fs::symlink_metadata(&host) };
        meta.map(|m| Stat::of(&m)).map_err(|e| -errno(&e))
    }

    fn stat_fd(&self, p: &Proc, fd: i32) -> Result<Stat, i64> {
        let file = &p.fds.get(&fd).ok_or(-EBADF)?.file;
        Ok(match &file.kind {
            Kind::File(f) => Stat::of(&f.metadata().map_err(|e| -errno(&e))?),
            Kind::Dir { .. } if file.path.starts_with("/proc") => {
                Stat::special(0o040555, 0, procfs::ino(&file.path))
            }
            Kind::Dir { .. } => fs::metadata(vfs::host_path(&self.root, "/", &file.path))
                .map(|m| Stat::of(&m))
                .map_err(|e| -errno(&e))?,
            Kind::Pipe(_) => Stat::special(0o010600, 0, Rc::as_ptr(file) as u64),
            Kind::Tty => Stat::dev("/dev/tty"),
            Kind::Null => Stat::dev("/dev/null"),
            Kind::Zero => Stat::dev("/dev/zero"),
            Kind::Random => Stat::dev("/dev/urandom"),
            Kind::Buffer { data, .. } => {
                let mut s = Stat::special(0o100444, 0, Rc::as_ptr(file) as u64);
                s.size = data.len() as u64;
                s
            }
            Kind::Capture(_) => Stat::special(0o010600, 0, Rc::as_ptr(file) as u64),
            Kind::Socket(_) | Kind::Duplex(..) => Stat::special(0o140777, 0, Rc::as_ptr(file) as u64),
            Kind::Event(..) => Stat::special(0o600, 0, Rc::as_ptr(file) as u64),
        })
    }

    fn dev_fd(&self, guest: &str) -> Option<i32> {
        match guest {
            "/dev/stdin" => Some(0),
            "/dev/stdout" => Some(1),
            "/dev/stderr" => Some(2),
            _ => {
                let rest = guest.strip_prefix("/dev/fd/").or_else(|| {
                    guest.strip_prefix("/proc/")?.split_once("/fd/").map(|(_, n)| n)
                })?;
                rest.parse().ok()
            }
        }
    }

    fn open(&mut self, p: &mut Proc, dirfd: i32, addr: u64, flags: u32, mode: u32) -> i64 {
        let follow = flags & O_NOFOLLOW == 0 && !(flags & O_CREAT != 0 && flags & O_EXCL != 0);
        let (guest, host) = match self.resolve(p, dirfd, addr, follow) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let cloexec = flags & O_CLOEXEC != 0;
        let special = match guest.as_str() {
            "/dev/null" => Some(Kind::Null),
            "/dev/zero" | "/dev/full" => Some(Kind::Zero),
            "/dev/random" | "/dev/urandom" => Some(Kind::Random),
            "/dev/tty" | "/dev/console" => match self.output {
                Output::Terminal(_) => Some(Kind::Tty),
                Output::Captured => return -6, // ENXIO: no controlling terminal
            },
            _ => None,
        };
        if let Some(kind) = special {
            return p.add_fd(OpenFile::new(kind, flags, guest), cloexec);
        }
        if let Some(n) = self.dev_fd(&guest) {
            return match p.fds.get(&n).map(|f| f.file.clone()) {
                Some(file) => p.add_fd(file, cloexec),
                None => -ENOENT,
            };
        }
        if let Some(node) = procfs::lookup(self, p, &guest) {
            let kind = match node {
                procfs::Node::File(data) => Kind::Buffer { data, pos: Cell::new(0) },
                procfs::Node::Dir(entries) => {
                    Kind::Dir { entries: Some(entries).into(), pos: Cell::new(0) }
                }
                procfs::Node::Link(_) => return -ELOOP,
            };
            return p.add_fd(OpenFile::new(kind, flags, guest), cloexec);
        }
        let meta = fs::symlink_metadata(&host).ok();
        if meta.as_ref().is_some_and(|m| m.is_symlink()) {
            return -ELOOP;
        }
        if meta.as_ref().is_some_and(|m| m.is_dir()) {
            if flags & 3 != 0 || flags & O_CREAT != 0 {
                return -EISDIR;
            }
            let kind = Kind::Dir { entries: None.into(), pos: Cell::new(0) };
            return p.add_fd(OpenFile::new(kind, flags, guest), cloexec);
        }
        if flags & O_DIRECTORY != 0 {
            return if meta.is_some() { -ENOTDIR } else { -ENOENT };
        }
        // Opening a host FIFO or device node would block the whole machine.
        if meta.is_some_and(|m| !m.is_file()) {
            return -ENODEV;
        }
        let acc = flags & 3;
        let mut opts = OpenOptions::new();
        opts.read(acc != O_WRONLY).write(acc != 0).custom_flags(libc::O_NOFOLLOW);
        // O_APPEND is applied at write time so F_SETFL can toggle it.
        if flags & O_CREAT != 0 {
            opts.mode(mode & !p.umask & 0o7777 | 0o600);
            if flags & O_EXCL != 0 {
                opts.create_new(true);
            } else if acc != 0 {
                opts.create(true);
            } else if !host.exists() {
                if let Err(e) = OpenOptions::new().write(true).create(true).truncate(false).open(&host) {
                    return -errno(&e);
                }
            }
        }
        if flags & O_TRUNC != 0 && acc != 0 {
            opts.truncate(true);
        }
        match opts.open(&host) {
            Ok(f) => p.add_fd(OpenFile::new(Kind::File(f), flags, guest), cloexec),
            Err(e) => -errno(&e),
        }
    }

    fn dir_entries(&self, p: &Proc, guest: &str) -> Vec<DirEntry> {
        if let Some(procfs::Node::Dir(e)) = procfs::lookup(self, p, guest) {
            return e;
        }
        let host = vfs::host_path(&self.root, "/", guest);
        let ino = |p: &Path| fs::symlink_metadata(p).map(|m| m.ino()).unwrap_or(1);
        let mut out = vec![
            DirEntry { name: ".".into(), kind: 4, ino: ino(&host) },
            DirEntry { name: "..".into(), kind: 4, ino: ino(host.parent().unwrap_or(&host)) },
        ];
        if let Ok(rd) = fs::read_dir(&host) {
            for e in rd.flatten() {
                let Ok(name) = e.file_name().into_string() else { continue };
                let kind = match e.file_type() {
                    Ok(t) if t.is_dir() => 4,
                    Ok(t) if t.is_symlink() => 10,
                    Ok(t) if t.is_file() => 8,
                    _ => 0,
                };
                out.push(DirEntry { name, kind, ino: e.metadata().map(|m| m.ino()).unwrap_or(1) });
            }
        }
        if guest == "/dev" {
            for (name, kind) in [("null", 2), ("zero", 2), ("random", 2), ("urandom", 2), ("tty", 2), ("fd", 10)] {
                if !out.iter().any(|e| e.name == name) {
                    out.push(DirEntry { name: name.into(), kind, ino: procfs::ino(name) });
                }
            }
        }
        out
    }

    fn getdents(&mut self, p: &mut Proc, fd: i32, buf: u64, len: usize) -> i64 {
        let Some(file) = p.fds.get(&fd).map(|f| f.file.clone()) else { return -EBADF };
        let Kind::Dir { entries, pos } = &file.kind else { return -ENOTDIR };
        if entries.borrow().is_none() {
            let list = self.dir_entries(p, &file.path);
            *entries.borrow_mut() = Some(list);
        }
        let entries = entries.borrow();
        let entries = entries.as_deref().unwrap_or_default();
        let mut out = Vec::new();
        let mut i = pos.get();
        while i < entries.len() {
            let e = &entries[i];
            let reclen = (19 + e.name.len() + 1 + 7) & !7;
            if out.len() + reclen > len {
                if out.is_empty() {
                    return -EINVAL;
                }
                break;
            }
            let start = out.len();
            out.resize(start + reclen, 0);
            let rec = &mut out[start..];
            rec[0..8].copy_from_slice(&e.ino.to_le_bytes());
            rec[8..16].copy_from_slice(&(i as u64 + 1).to_le_bytes());
            rec[16..18].copy_from_slice(&(reclen as u16).to_le_bytes());
            rec[18] = e.kind;
            rec[19..19 + e.name.len()].copy_from_slice(e.name.as_bytes());
            i += 1;
        }
        pos.set(i);
        p.cpu.mem.write_bytes(buf, &out);
        out.len() as i64
    }

    fn lseek(&self, p: &Proc, fd: i32, off: i64, whence: u64) -> i64 {
        let Some(file) = p.fds.get(&fd).map(|f| &f.file) else { return -EBADF };
        match &file.kind {
            Kind::File(f) => {
                let mut f = f;
                let pos = match whence {
                    0 if off >= 0 => SeekFrom::Start(off as u64),
                    1 => SeekFrom::Current(off),
                    2 => SeekFrom::End(off),
                    _ => return -EINVAL,
                };
                f.seek(pos).map(|n| n as i64).unwrap_or(-EINVAL)
            }
            Kind::Dir { entries, pos } => {
                if whence != 0 && !(whence == 1 && off == 0) {
                    return -EINVAL;
                }
                if whence == 0 {
                    // `rewinddir` re-reads the directory.
                    if off == 0 && !file.path.starts_with("/proc") {
                        *entries.borrow_mut() = None;
                    }
                    pos.set(off.max(0) as usize);
                }
                pos.get() as i64
            }
            Kind::Buffer { data, pos } => {
                let base = match whence {
                    0 => 0,
                    1 => pos.get() as i64,
                    2 => data.len() as i64,
                    _ => return -EINVAL,
                };
                let new = base.saturating_add(off);
                if new < 0 {
                    return -EINVAL;
                }
                pos.set(new as usize);
                new
            }
            Kind::Null | Kind::Zero | Kind::Random => 0,
            _ => -ESPIPE,
        }
    }

    /// `Ok(None)` means the read would block.
    fn read_file(&mut self, p: &mut Proc, file: &OpenFile, max: usize) -> Result<Option<Vec<u8>>, i64> {
        let max = max.min(MAX_IO);
        if file.flags.get() & 3 == O_WRONLY && !matches!(file.kind, Kind::Tty) {
            return Err(-EBADF);
        }
        Ok(match &file.kind {
            Kind::File(f) => {
                let mut f = f;
                let mut buf = vec![0; max];
                let n = f.read(&mut buf).map_err(|e| -errno(&e))?;
                buf.truncate(n);
                Some(buf)
            }
            Kind::Dir { .. } => return Err(-EISDIR),
            Kind::Pipe(end) => {
                if end.write {
                    return Err(-EBADF);
                }
                let mut pipe = end.pipe.borrow_mut();
                if !pipe.buf.is_empty() {
                    let n = max.min(pipe.buf.len());
                    Some(pipe.buf.drain(..n).collect())
                } else if pipe.writers == 0 {
                    Some(Vec::new())
                } else {
                    None
                }
            }
            Kind::Tty => {
                if p.pgid != self.tty.fg_pgrp {
                    if p.mask & bit(SIGTTIN) != 0 || p.actions[SIGTTIN as usize].handler == SIG_IGN {
                        return Err(-EIO);
                    }
                    self.signal_group(p.pgid, SIGTTIN);
                    p.post(SIGTTIN);
                    return Ok(None);
                }
                if max == 0 {
                    return Ok(Some(Vec::new()));
                }
                let data = self.tty.read(max);
                if data.is_none() && !self.tty.canonical() && self.tty.cc(super::tty::VMIN) == 0 {
                    // VMIN=0: return empty once VTIME (tenths of a second) passes.
                    let tenths = self.tty.cc(super::tty::VTIME) as u64;
                    let end = *p.deadline.get_or_insert_with(|| Instant::now() + Duration::from_millis(tenths * 100));
                    return Ok((Instant::now() >= end).then(Vec::new));
                }
                data
            }
            Kind::Null => Some(Vec::new()),
            Kind::Zero => Some(vec![0; max]),
            Kind::Random => {
                let mut buf = vec![0; max];
                rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut buf);
                Some(buf)
            }
            Kind::Buffer { data, pos } => {
                let start = pos.get().min(data.len());
                let end = start + max.min(data.len() - start);
                pos.set(end);
                Some(data[start..end].to_vec())
            }
            Kind::Capture(_) => return Err(-EBADF),
            Kind::Socket(s) => super::net::recv(s, max, false)?.map(|(data, _)| data),
            Kind::Duplex(end, _) => {
                let mut pipe = end.pipe.borrow_mut();
                if !pipe.buf.is_empty() {
                    let n = max.min(pipe.buf.len());
                    Some(pipe.buf.drain(..n).collect())
                } else {
                    (pipe.writers == 0).then(Vec::new)
                }
            }
            Kind::Event(count, semaphore) => {
                if max < 8 {
                    return Err(-EINVAL);
                }
                let n = count.get();
                (n != 0).then(|| {
                    let take = if *semaphore { 1 } else { n };
                    count.set(n - take);
                    take.to_le_bytes().to_vec()
                })
            }
        })
    }

    /// Read into up to 64 buffers (`read` and `readv`).
    pub(super) fn sys_read(&mut self, p: &mut Proc, fd: i32, iov: &[(u64, u64)]) -> Sys {
        let Some(file) = p.fds.get(&fd).map(|f| f.file.clone()) else { return Sys::Ret(-EBADF) };
        let total = iov.iter().fold(0u64, |s, v| s.saturating_add(v.1)).min(MAX_IO as u64) as usize;
        match self.read_file(p, &file, total) {
            Err(e) => Sys::Ret(e),
            Ok(None) if file.flags.get() & O_NONBLOCK != 0 => Sys::Ret(-EAGAIN),
            Ok(None) => Sys::Block,
            Ok(Some(data)) => {
                let mut done = 0;
                for &(base, len) in iov {
                    let n = (len as usize).min(data.len() - done);
                    p.cpu.mem.write_bytes(base, &data[done..done + n]);
                    done += n;
                }
                Sys::Ret(done as i64)
            }
        }
    }

    pub(super) fn sys_write(&mut self, p: &mut Proc, fd: i32, iov: &[(u64, u64)]) -> Sys {
        let Some(file) = p.fds.get(&fd).map(|f| f.file.clone()) else { return Sys::Ret(-EBADF) };
        if let Kind::Pipe(end) = &file.kind {
            if !end.write {
                return Sys::Ret(-EBADF);
            }
            let pipe = end.pipe.borrow();
            if pipe.readers == 0 {
                drop(pipe);
                p.post(SIGPIPE);
                return Sys::Ret(-EPIPE);
            }
            if pipe.buf.len() >= PIPE_CAPACITY {
                return if file.flags.get() & O_NONBLOCK != 0 { Sys::Ret(-EAGAIN) } else { Sys::Block };
            }
        }
        let mut data = Vec::new();
        for &(base, len) in iov {
            let n = (len as usize).min(MAX_IO - data.len());
            data.extend(p.cpu.mem.read_bytes(base, n));
        }
        let n = data.len() as i64;
        match &file.kind {
            Kind::Socket(s) => match super::net::send(s, &data, None) {
                Ok(Some(n)) => Sys::Ret(n as i64),
                Ok(None) if file.flags.get() & O_NONBLOCK != 0 => Sys::Ret(-EAGAIN),
                Ok(None) => Sys::Block,
                Err(e) => {
                    if e == -EPIPE {
                        p.post(SIGPIPE);
                    }
                    Sys::Ret(e)
                }
            },
            Kind::Event(count, _) => {
                let add = data.get(..8).map_or(0, |b| u64::from_le_bytes(b.try_into().unwrap()));
                count.set(count.get().saturating_add(add));
                Sys::Ret(8)
            }
            Kind::File(f) => {
                if file.flags.get() & 3 == 0 {
                    return Sys::Ret(-EBADF);
                }
                let mut f = f;
                if file.flags.get() & O_APPEND != 0 {
                    let _ = f.seek(SeekFrom::End(0));
                }
                Sys::Ret(match f.write_all(&data) {
                    Ok(()) => n,
                    Err(e) => -errno(&e),
                })
            }
            Kind::Dir { .. } | Kind::Buffer { .. } => Sys::Ret(-EBADF),
            _ => {
                self.write_file(&file, &data);
                Sys::Ret(n)
            }
        }
    }

    pub(super) fn iovecs(p: &Proc, addr: u64, count: u64) -> Vec<(u64, u64)> {
        (0..count.min(1024))
            .map(|i| (p.cpu.mem.load_u64(addr + i * 16), p.cpu.mem.load_u64(addr + i * 16 + 8)))
            .collect()
    }

    /// `(readable, writable, hung_up)` for `poll` and `select`.
    fn readiness(&self, file: &OpenFile) -> (bool, bool, bool) {
        match &file.kind {
            Kind::Tty => (!self.tty.ready.is_empty(), true, false),
            Kind::Socket(s) => super::net::readiness(s),
            Kind::Duplex(r, _) => {
                let p = r.pipe.borrow();
                (!p.buf.is_empty(), true, p.writers == 0)
            }
            Kind::Event(n, _) => (n.get() > 0, true, false),
            Kind::Pipe(end) => {
                let p = end.pipe.borrow();
                if end.write {
                    (false, p.buf.len() < PIPE_CAPACITY || p.readers == 0, false)
                } else {
                    (!p.buf.is_empty(), false, p.writers == 0)
                }
            }
            _ => (true, true, false),
        }
    }

    /// Common tail of `pselect6`/`ppoll` when nothing is ready yet.
    fn wait_ready(&self, p: &mut Proc, timeout: u64, sigmask: u64) -> Option<Sys> {
        if timeout != 0 {
            let wait = Duration::new(p.cpu.mem.load_u64(timeout).min(1 << 31), 0)
                + Duration::from_nanos(p.cpu.mem.load_u64(timeout + 8).min(999_999_999));
            let end = *p.deadline.get_or_insert_with(|| Instant::now() + wait);
            if Instant::now() >= end {
                return None;
            }
        }
        if sigmask != 0 && p.saved_mask.is_none() {
            p.saved_mask = Some(p.mask);
            p.mask = p.cpu.mem.load_u64(sigmask);
        }
        Some(Sys::Block)
    }

    fn pselect(&mut self, p: &mut Proc, a: [u64; 6]) -> Sys {
        let nfds = (a[0] as usize).min(1024);
        let words = nfds.div_ceil(64);
        let load = |p: &Proc, addr: u64| -> Vec<u64> {
            if addr == 0 {
                vec![0; words]
            } else {
                (0..words).map(|i| p.cpu.mem.load_u64(addr + i as u64 * 8)).collect()
            }
        };
        let want = [load(p, a[1]), load(p, a[2]), load(p, a[3])];
        let mut got = [vec![0u64; words], vec![0u64; words], vec![0u64; words]];
        let mut count = 0;
        for fd in 0..nfds {
            let (w, b) = (fd / 64, 1u64 << (fd % 64));
            if (want[0][w] | want[1][w] | want[2][w]) & b == 0 {
                continue;
            }
            let Some(file) = p.fds.get(&(fd as i32)).map(|f| &f.file) else { return Sys::Ret(-EBADF) };
            let (r, wr, hup) = self.readiness(file);
            for (set, ready) in [(0, r || hup), (1, wr)] {
                if want[set][w] & b != 0 && ready {
                    got[set][w] |= b;
                    count += 1;
                }
            }
        }
        if count == 0 {
            // The sixth argument points at `{ const sigset_t *ss; size_t len }`.
            let sigmask = if a[5] != 0 { p.cpu.mem.load_u64(a[5]) } else { 0 };
            if let Some(wait) = self.wait_ready(p, a[4], sigmask) {
                return wait;
            }
        }
        for (set, addr) in got.iter().zip([a[1], a[2], a[3]]) {
            if addr != 0 {
                for (i, w) in set.iter().enumerate() {
                    p.cpu.mem.store_u64(addr + i as u64 * 8, *w);
                }
            }
        }
        Sys::Ret(count)
    }

    fn ppoll(&mut self, p: &mut Proc, a: [u64; 6]) -> Sys {
        let nfds = a[1].min(1024);
        let mut count = 0;
        let mut revents = Vec::with_capacity(nfds as usize);
        for i in 0..nfds {
            let at = a[0] + i * 8;
            let fd = p.cpu.mem.load_u32(at) as i32;
            let events = p.cpu.mem.load_u16(at + 4);
            let mut re = 0u16;
            if fd >= 0 {
                match p.fds.get(&fd) {
                    None => re = 0x20, // POLLNVAL
                    Some(f) => {
                        let (r, w, hup) = self.readiness(&f.file);
                        if r {
                            re |= events & 0x41;
                        }
                        if w {
                            re |= events & 0x104;
                        }
                        if hup {
                            re |= 0x10;
                        }
                    }
                }
            }
            count += (re != 0) as i64;
            revents.push(re);
        }
        if count == 0 {
            if let Some(wait) = self.wait_ready(p, a[2], a[3]) {
                return wait;
            }
        }
        for (i, re) in revents.into_iter().enumerate() {
            p.cpu.mem.store_u16(a[0] + i as u64 * 8 + 6, re);
        }
        Sys::Ret(count)
    }

    fn ioctl(&mut self, p: &mut Proc, fd: i32, req: u64, arg: u64) -> i64 {
        let Some(f) = p.fds.get_mut(&fd) else { return -EBADF };
        match req {
            0x5450 => {
                f.cloexec = false;
                return 0;
            }
            0x5451 => {
                f.cloexec = true;
                return 0;
            }
            0x5421 => {
                let on = p.cpu.mem.load_u32(arg) != 0;
                let flags = f.file.flags.get();
                f.file.flags.set(if on { flags | O_NONBLOCK } else { flags & !O_NONBLOCK });
                return 0;
            }
            0x541b => {
                let n = match &f.file.kind {
                    Kind::Tty => self.tty.available(),
                    Kind::Pipe(end) => end.pipe.borrow().buf.len(),
                    _ => return -ENOTTY,
                };
                p.cpu.mem.store_u32(arg, n as u32);
                return 0;
            }
            _ => {}
        }
        if !matches!(f.file.kind, Kind::Tty) {
            return -ENOTTY;
        }
        match req {
            0x5401 => p.cpu.mem.write_bytes(arg, &self.tty.termios),
            0x5402..=0x5404 => {
                let mut t = [0u8; 36];
                t.copy_from_slice(&p.cpu.mem.read_bytes(arg, 36));
                self.tty.set_termios(t, req == 0x5404);
            }
            0x5409 | 0x540a | 0x540b | 0x540e | 0x5414 | 0x5422 => {} // drain/flow/flush/ctty
            0x540f => p.cpu.mem.store_u32(arg, self.tty.fg_pgrp as u32),
            0x5410 => self.tty.fg_pgrp = p.cpu.mem.load_u32(arg) as i32,
            0x5413 => {
                p.cpu.mem.store_u16(arg, self.tty.rows);
                p.cpu.mem.store_u16(arg + 2, self.tty.cols);
                p.cpu.mem.store_u32(arg + 4, 0);
            }
            0x5429 => p.cpu.mem.store_u32(arg, p.sid as u32),
            _ => return -ENOTTY,
        }
        0
    }

    fn fcntl(&mut self, p: &mut Proc, fd: i32, cmd: u64, arg: u64) -> i64 {
        let Some(entry) = p.fds.get(&fd).cloned() else { return -EBADF };
        match cmd {
            0 | 1030 => {
                if arg >= 1024 {
                    return -EINVAL;
                }
                let n = p.free_fd(arg as i32);
                p.fds.insert(n, Fd { file: entry.file, cloexec: cmd == 1030 });
                n as i64
            }
            1 => entry.cloexec as i64,
            2 => {
                p.fds.insert(fd, Fd { file: entry.file, cloexec: arg & 1 != 0 });
                0
            }
            3 => (entry.file.flags.get() & !(O_CREAT | O_EXCL | O_TRUNC | O_CLOEXEC)) as i64,
            4 => {
                let keep = entry.file.flags.get() & !(O_APPEND | O_NONBLOCK);
                entry.file.flags.set(keep | arg as u32 & (O_APPEND | O_NONBLOCK));
                0
            }
            5 => {
                // F_GETLK: report "unlocked".
                p.cpu.mem.store_u16(arg, 2);
                0
            }
            6 | 7 | 36 | 37 | 38 => 0,
            _ => -EINVAL,
        }
    }

    fn mmap(&mut self, p: &mut Proc, a: [u64; 6]) -> i64 {
        let [addr, len, _prot, flags, fd, offset] = a;
        const FIXED: u64 = 0x10;
        const ANONYMOUS: u64 = 0x20;
        const FIXED_NOREPLACE: u64 = 0x100000;
        if len == 0 {
            return -EINVAL;
        }
        if len > MMAP_END - MMAP_BASE {
            return -ENOMEM;
        }
        let len = (len + 0xfff) & !0xfff;
        let target = if flags & (FIXED | FIXED_NOREPLACE) != 0 {
            if addr & 0xfff != 0 || addr < 0x1000 || addr.checked_add(len).is_none_or(|e| e > MMAP_END) {
                return -EINVAL;
            }
            addr
        } else {
            if p.mmap_next + len > MMAP_END {
                return -ENOMEM;
            }
            let t = p.mmap_next;
            p.mmap_next += len;
            t
        };
        p.cpu.mem.zero_range(target, len);
        if flags & ANONYMOUS == 0 {
            let Some(file) = p.fds.get(&(fd as i32)).map(|f| f.file.clone()) else { return -EBADF };
            let Kind::File(f) = &file.kind else { return -ENODEV };
            let size = f.metadata().map(|m| m.len()).unwrap_or(0);
            let want = len.min(size.saturating_sub(offset)).min(512 << 20) as usize;
            let mut buf = vec![0; want];
            let mut got = 0;
            while got < want {
                match f.read_at(&mut buf[got..], offset + got as u64) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => got += n,
                }
            }
            p.cpu.mem.write_bytes(target, &buf[..got]);
        }
        target as i64
    }

    /// Replace the process image. Returns a negative errno on failure.
    pub(super) fn execve(&mut self, p: &mut Proc, path: &str, argv: Vec<String>, envp: Vec<String>) -> i64 {
        let mut path = join_guest(&p.cwd, path);
        let mut argv = if argv.is_empty() { vec![path.clone()] } else { argv };
        for _ in 0..5 {
            let Ok(r) = vfs::resolve(&self.root, "/", &path, true) else { return -ELOOP };
            let data = match fs::metadata(&r.host) {
                Ok(m) if m.is_dir() => return -EACCES,
                Ok(m) if m.permissions().mode() & 0o111 == 0 => return -EACCES,
                Ok(m) if m.len() > 256 << 20 => return -ENOMEM,
                Ok(_) => match fs::read(&r.host) {
                    Ok(d) => d,
                    Err(e) => return -errno(&e),
                },
                Err(e) => return -errno(&e),
            };
            if let Some(line) = data.strip_prefix(b"#!") {
                let line = line.split(|&b| b == b'\n').next().unwrap_or_default();
                let line = String::from_utf8_lossy(&line[..line.len().min(256)]).trim().to_string();
                let (interp, arg) = match line.split_once([' ', '\t']) {
                    Some((i, a)) => (i.to_string(), Some(a.trim().to_string())),
                    None => (line, None),
                };
                if interp.is_empty() {
                    return -ENOEXEC;
                }
                let mut next = vec![interp.clone()];
                next.extend(arg);
                next.push(path);
                next.extend(argv.into_iter().skip(1));
                argv = next;
                path = interp;
                continue;
            }
            if !elf::is_rv64_elf(&data) {
                return -ENOEXEC;
            }
            return match elf::exec(&self.root, &data, &argv, &envp) {
                Ok(image) => {
                    self.end_other_threads(p);
                    self.after_exec(p, &r.guest, argv);
                    p.cpu = image.cpu;
                    p.brk = image.brk;
                    p.mmap_next = MMAP_BASE;
                    0
                }
                Err(e) => {
                    log_exec_error(&mut self.tty, &path, &e);
                    -ENOEXEC
                }
            };
        }
        -ELOOP
    }

    fn after_exec(&mut self, p: &mut Proc, exe: &str, argv: Vec<String>) {
        p.fds.retain(|_, f| !f.cloexec);
        p.clear_tid = 0;
        for a in p.actions.iter_mut() {
            if a.handler != SIG_IGN {
                *a = Action::default();
            }
        }
        p.saved_mask = None;
        p.exe = exe.to_string();
        p.argv = argv;
        p.started = self.boot.elapsed().as_millis() as u64 / 10;
        self.release_vfork(p);
    }

    fn clone(&mut self, p: &mut Proc, a: [u64; 6]) -> i64 {
        let [flags, stack, ptid, tls, ctid, _] = a;
        const VFORK: u64 = 0x4000;
        const THREAD: u64 = 0x10000;
        const SETTLS: u64 = 0x80000;
        const PARENT_SETTID: u64 = 0x100000;
        const CHILD_CLEARTID: u64 = 0x200000;
        const CHILD_SETTID: u64 = 0x1000000;
        if self.procs.len() + 1 >= MAX_PROCESSES {
            return -EAGAIN;
        }
        let pid = self.next_pid;
        self.next_pid += 1;
        if flags & PARENT_SETTID != 0 {
            p.cpu.mem.store_u32(ptid, pid as u32);
        }
        let thread = flags & THREAD != 0;
        if thread && flags & CHILD_SETTID != 0 {
            p.cpu.mem.store_u32(ctid, pid as u32);
        }
        // A thread starts with empty stand-ins: the real state is in `group`.
        let mem = if thread { super::mem::Mem::new() } else { p.cpu.mem.clone() };
        let mut cpu = Cpu { mem, ..Cpu::new(super::mem::Mem::new()) };
        cpu.regs = p.cpu.regs;
        cpu.fregs = p.cpu.fregs;
        cpu.fcsr = p.cpu.fcsr;
        cpu.pc = p.cpu.pc;
        cpu.regs[10] = 0;
        if stack != 0 {
            cpu.regs[2] = stack;
        }
        if flags & SETTLS != 0 {
            cpu.regs[4] = tls;
        }
        if !thread && flags & CHILD_SETTID != 0 {
            cpu.mem.store_u32(ctid, pid as u32);
        }
        let vfork = !thread && flags & VFORK != 0;
        p.waiting_vfork = vfork;
        if thread && p.group.is_none() {
            p.group = Some(Default::default());
        }
        let child = Proc {
            pid,
            tgid: if thread { p.tgid } else { pid },
            group: if thread { p.group.clone() } else { None },
            clear_tid: if flags & CHILD_CLEARTID != 0 { ctid } else { 0 },
            futex: None,
            ppid: if thread { p.ppid } else { p.tgid },
            pgid: p.pgid,
            sid: p.sid,
            cpu,
            state: State::Ready,
            fds: if thread { Default::default() } else { p.fds.clone() },
            cwd: if thread { String::new() } else { p.cwd.clone() },
            exe: p.exe.clone(),
            argv: p.argv.clone(),
            brk: p.brk,
            mmap_next: p.mmap_next,
            umask: p.umask,
            actions: if thread { Vec::new() } else { p.actions.clone() },
            mask: p.mask,
            pending: 0,
            saved_mask: None,
            deadline: None,
            vfork_parent: vfork.then_some(p.pid),
            waiting_vfork: false,
            stop_report: None,
            alarm: None,
            ticks: 0,
            started: self.boot.elapsed().as_millis() as u64 / 10,
        };
        self.procs.insert(pid, child);
        pid as i64
    }

    fn futex(&mut self, p: &mut Proc, a: [u64; 6]) -> Sys {
        let [addr, op, val, timeout, ..] = a;
        match op & 0x7f {
            0 | 9 => {
                let woken = matches!(p.futex, Some((_, true)));
                if woken {
                    p.futex = None;
                    return Sys::Ret(0);
                }
                if p.futex.is_none() {
                    if p.cpu.mem.load_u32(addr) != val as u32 {
                        return Sys::Ret(-EAGAIN);
                    }
                    p.futex = Some((addr, false));
                }
                if timeout != 0 {
                    let t = Duration::new(p.cpu.mem.load_u64(timeout).min(1 << 31), 0)
                        + Duration::from_nanos(p.cpu.mem.load_u64(timeout + 8).min(999_999_999));
                    let boot = self.boot;
                    let end = *p.deadline.get_or_insert_with(|| {
                        if op & 0x7f == 0 {
                            return Instant::now() + t;
                        }
                        // FUTEX_WAIT_BITSET takes an absolute time.
                        let clock = if op & 256 != 0 { now() } else { boot.elapsed() + Duration::from_secs(60) };
                        Instant::now() + t.saturating_sub(clock)
                    });
                    if Instant::now() >= end {
                        p.futex = None;
                        return Sys::Ret(-ETIMEDOUT);
                    }
                }
                Sys::Block
            }
            1 | 10 => Sys::Ret(self.wake_futex(p.tgid, addr, val)),
            // Requeue: waking everyone is a permitted spurious wake-up.
            3 | 4 => Sys::Ret(self.wake_futex(p.tgid, addr, u64::MAX)),
            _ => Sys::Ret(-ENOSYS),
        }
    }

    fn wait4(&mut self, p: &mut Proc, want: i32, status_at: u64, options: u64, usage: u64) -> Sys {
        const WNOHANG: u64 = 1;
        const WUNTRACED: u64 = 2;
        const WCONTINUED: u64 = 8;
        let matches = |c: &Proc| {
            c.pid == c.tgid
                && c.ppid == p.tgid
                && match want {
                    -1 => true,
                    0 => c.pgid == p.pgid,
                    n if n > 0 => c.pid == n,
                    n => c.pgid == -n,
                }
        };
        let mut found = None;
        let mut any = false;
        for c in self.procs.values_mut().filter(|c| matches(c)) {
            any = true;
            if let State::Zombie(s) = c.state {
                found = Some((c.pid, s, true));
                break;
            }
            if let Some(s) = c.stop_report {
                let wanted = if s == 0xffff { WCONTINUED } else { WUNTRACED };
                if options & wanted != 0 {
                    c.stop_report = None;
                    found = Some((c.pid, s, false));
                    break;
                }
            }
        }
        match found {
            Some((pid, status, reap)) => {
                if reap {
                    self.procs.remove(&pid);
                }
                if status_at != 0 {
                    p.cpu.mem.store_u32(status_at, status as u32);
                }
                if usage != 0 {
                    p.cpu.mem.zero_range(usage, 144);
                }
                Sys::Ret(pid as i64)
            }
            None if !any => Sys::Ret(-ECHILD),
            None if options & WNOHANG != 0 => Sys::Ret(0),
            None => Sys::Block,
        }
    }

    fn kill(&mut self, p: &mut Proc, target: i32, sig: u32) -> i64 {
        if sig > 64 {
            return -EINVAL;
        }
        let pgrp = match target {
            0 => Some(p.pgid),
            -1 => None,
            n if n < 0 => Some(n.checked_neg().unwrap_or(0)),
            n => {
                if n == p.pid {
                    p.post(sig);
                    return 0;
                }
                return match self.procs.get_mut(&n) {
                    Some(c) => {
                        c.post(sig);
                        0
                    }
                    None => -ESRCH,
                };
            }
        };
        let mut hit = false;
        match pgrp {
            Some(g) => {
                if p.pgid == g {
                    p.post(sig);
                    hit = true;
                }
                hit |= self.signal_group(g, sig);
            }
            None => {
                for c in self.procs.values_mut() {
                    c.post(sig);
                    hit = true;
                }
            }
        }
        if hit { 0 } else { -ESRCH }
    }

    fn set_times(&self, p: &Proc, dirfd: i32, path: u64, times: u64, flags: u64) -> i64 {
        let host = if path == 0 {
            match p.fds.get(&dirfd) {
                Some(f) => vfs::host_path(&self.root, "/", &f.file.path),
                None => return -EBADF,
            }
        } else {
            match self.resolve(p, dirfd, path, flags & AT_SYMLINK_NOFOLLOW == 0) {
                Ok((_, host)) => host,
                Err(e) => return e,
            }
        };
        let spec = |i: u64| {
            let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
            if times == 0 {
                ts.tv_nsec = libc::UTIME_NOW;
                return ts;
            }
            ts.tv_sec = p.cpu.mem.load_u64(times + i * 16) as libc::time_t;
            ts.tv_nsec = match p.cpu.mem.load_u64(times + i * 16 + 8) {
                0x3fff_ffff => libc::UTIME_NOW,
                0x3fff_fffe => libc::UTIME_OMIT,
                n => n.min(999_999_999) as _,
            };
            ts
        };
        let ts = [spec(0), spec(1)];
        let Ok(c) = cpath(&host) else { return -EINVAL };
        // SAFETY: `c` is NUL-terminated and `ts` holds the two required entries.
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
        if rc == 0 { 0 } else { -errno(&io::Error::last_os_error()) }
    }

    fn chmod(&self, host: &Path, mode: u32) -> i64 {
        // The app must stay able to read and remove what it owns.
        let keep = if host.is_dir() { 0o700 } else { 0o600 };
        done(fs::set_permissions(host, fs::Permissions::from_mode(mode & 0o7777 | keep)))
    }

    fn dispatch(&mut self, p: &mut Proc, nr: u64, a: [u64; 6]) -> Sys {
        use Sys::Ret;
        let fd = a[0] as i32;
        let ret = |r: Result<i64, i64>| Ret(r.unwrap_or_else(|e| e));
        match nr {
            5..=16 => Ret(if nr >= 11 && nr <= 13 { 0 } else { -ENODATA }),
            17 => {
                let s = format!("{}\0", p.cwd);
                if s.len() as u64 > a[1] {
                    return Ret(-ERANGE);
                }
                p.cpu.mem.write_bytes(a[0], s.as_bytes());
                Ret(s.len() as i64)
            }
            23 => Ret(match p.fds.get(&fd).map(|f| f.file.clone()) {
                Some(f) => p.add_fd(f, false),
                None => -EBADF,
            }),
            24 => Ret(match p.fds.get(&fd).map(|f| f.file.clone()) {
                Some(_) if a[1] >= 1024 => -EBADF,
                Some(_) if a[0] == a[1] => -EINVAL,
                Some(file) => {
                    p.fds.insert(a[1] as i32, Fd { file, cloexec: a[2] as u32 & O_CLOEXEC != 0 });
                    a[1] as i64
                }
                None => -EBADF,
            }),
            25 => Ret(self.fcntl(p, fd, a[1], a[2])),
            29 => Ret(self.ioctl(p, fd, a[1], a[2])),
            32 => Ret(0), // flock: a single app owns the filesystem
            34 => ret(self.resolve(p, fd, a[1], false).map(|(_, h)| {
                let r = fs::create_dir(&h);
                if r.is_ok() {
                    self.chmod(&h, a[2] as u32 & !p.umask);
                }
                done(r)
            })),
            35 => ret(self.resolve(p, fd, a[1], false).map(|(_, h)| {
                let meta = match fs::symlink_metadata(&h) {
                    Ok(m) => m,
                    Err(e) => return -errno(&e),
                };
                if a[2] & AT_REMOVEDIR != 0 {
                    done(fs::remove_dir(&h))
                } else if meta.is_dir() {
                    -EISDIR
                } else {
                    done(fs::remove_file(&h))
                }
            })),
            36 => {
                let target = p.cpu.mem.read_cstring(a[0]);
                ret(self.resolve(p, a[1] as i32, a[2], false).map(|(_, h)| done(std::os::unix::fs::symlink(target, h))))
            }
            37 => ret(self.resolve(p, fd, a[1], a[4] & 0x400 != 0).and_then(|(_, old)| {
                let (_, new) = self.resolve(p, a[2] as i32, a[3], false)?;
                Ok(done(fs::hard_link(old, new)))
            })),
            38 | 276 => ret(self.resolve(p, fd, a[1], false).and_then(|(_, old)| {
                let (_, new) = self.resolve(p, a[2] as i32, a[3], false)?;
                if nr == 276 && a[4] & 1 != 0 && fs::symlink_metadata(&new).is_ok() {
                    return Ok(-EEXIST); // RENAME_NOREPLACE
                }
                Ok(done(fs::rename(old, new)))
            })),
            39 | 40 | 51 | 117 => Ret(-EPERM),
            43 | 44 => {
                let c = cpath(&self.root).ok();
                let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
                // SAFETY: valid path and out-pointer.
                if let Some(c) = c {
                    unsafe { libc::statvfs(c.as_ptr(), &mut st) };
                }
                let mut b = [0u8; 120];
                let frsize = (st.f_frsize as u64).max(512);
                for (i, v) in [0xef53, frsize, st.f_blocks as u64, st.f_bfree as u64, st.f_bavail as u64, st.f_files as u64, st.f_ffree as u64, 0, 255, frsize]
                    .into_iter()
                    .enumerate()
                {
                    b[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
                }
                p.cpu.mem.write_bytes(a[1], &b);
                Ret(0)
            }
            45 => ret(self.resolve(p, AT_FDCWD, a[0], true).map(|(_, h)| {
                done(OpenOptions::new().write(true).open(h).and_then(|f| f.set_len(a[1])))
            })),
            46 | 47 => Ret(match p.fds.get(&fd).map(|f| &f.file.kind) {
                Some(Kind::File(f)) if nr == 46 => done(f.set_len(a[1])),
                Some(Kind::File(f)) => {
                    let end = a[2].saturating_add(a[3]);
                    if a[1] == 0 && f.metadata().is_ok_and(|m| m.len() < end) {
                        done(f.set_len(end))
                    } else {
                        0
                    }
                }
                _ => -EBADF,
            }),
            48 | 439 => ret(self.stat_path(p, fd, a[1], if nr == 439 { a[3] } else { 0 }).map(|s| {
                // Running as root: only execute permission can be missing.
                if a[2] & 1 != 0 && s.mode & 0o170000 != 0o040000 && s.mode & 0o111 == 0 { -EACCES } else { 0 }
            })),
            49 | 50 => {
                let target = if nr == 49 {
                    self.resolve(p, AT_FDCWD, a[0], true)
                } else {
                    match p.fds.get(&fd) {
                        Some(f) => Ok((f.file.path.clone(), vfs::host_path(&self.root, "/", &f.file.path))),
                        None => Err(-EBADF),
                    }
                };
                ret(target.map(|(guest, host)| {
                    if host.is_dir() || matches!(procfs::lookup(self, p, &guest), Some(procfs::Node::Dir(_))) {
                        p.cwd = guest;
                        0
                    } else if host.exists() {
                        -ENOTDIR
                    } else {
                        -ENOENT
                    }
                }))
            }
            52 => Ret(match p.fds.get(&fd) {
                Some(f) if matches!(f.file.kind, Kind::File(_) | Kind::Dir { .. }) => {
                    self.chmod(&vfs::host_path(&self.root, "/", &f.file.path), a[1] as u32)
                }
                Some(_) => 0,
                None => -EBADF,
            }),
            53 => ret(self.resolve(p, fd, a[1], true).map(|(_, h)| self.chmod(&h, a[2] as u32))),
            54 | 55 => Ret(0), // everything belongs to root
            // fchmodat2, which apk uses to set modes without following links.
            452 => ret(self.resolve(p, fd, a[1], a[3] & 0x100 == 0).map(|(_, h)| {
                if h.is_symlink() { -EOPNOTSUPP } else { self.chmod(&h, a[2] as u32) }
            })),
            56 => Ret(self.open(p, fd, a[1], a[2] as u32, a[3] as u32)),
            57 => Ret(if p.fds.remove(&fd).is_some() { 0 } else { -EBADF }),
            59 => {
                let (r, w) = PipeEnd::pair();
                let cloexec = a[1] as u32 & O_CLOEXEC != 0;
                let nb = a[1] as u32 & O_NONBLOCK;
                let r = p.add_fd(OpenFile::new(Kind::Pipe(r), nb, ""), cloexec);
                let w = p.add_fd(OpenFile::new(Kind::Pipe(w), O_WRONLY | nb, ""), cloexec);
                if r < 0 || w < 0 {
                    return Ret(-EMFILE);
                }
                p.cpu.mem.store_u32(a[0], r as u32);
                p.cpu.mem.store_u32(a[0] + 4, w as u32);
                Ret(0)
            }
            61 => Ret(self.getdents(p, fd, a[1], (a[2] as usize).min(MAX_IO))),
            62 => Ret(self.lseek(p, fd, a[1] as i64, a[2])),
            63 => self.sys_read(p, fd, &[(a[1], a[2])]),
            64 => self.sys_write(p, fd, &[(a[1], a[2])]),
            65 => {
                let iov = Self::iovecs(p, a[1], a[2]);
                self.sys_read(p, fd, &iov)
            }
            66 => {
                let iov = Self::iovecs(p, a[1], a[2]);
                self.sys_write(p, fd, &iov)
            }
            67 | 68 => Ret(match p.fds.get(&fd).map(|f| f.file.clone()).as_deref().map(|f| &f.kind) {
                Some(Kind::File(f)) => {
                    let len = (a[2] as usize).min(MAX_IO);
                    if nr == 67 {
                        let mut buf = vec![0; len];
                        match f.read_at(&mut buf, a[3]) {
                            Ok(n) => {
                                p.cpu.mem.write_bytes(a[1], &buf[..n]);
                                n as i64
                            }
                            Err(e) => -errno(&e),
                        }
                    } else {
                        let buf = p.cpu.mem.read_bytes(a[1], len);
                        match f.write_at(&buf, a[3]) {
                            Ok(n) => n as i64,
                            Err(e) => -errno(&e),
                        }
                    }
                }
                Some(Kind::Buffer { data, .. }) if nr == 67 => {
                    let start = (a[3] as usize).min(data.len());
                    let n = (a[2] as usize).min(data.len() - start);
                    p.cpu.mem.write_bytes(a[1], &data[start..start + n]);
                    n as i64
                }
                Some(_) => -ESPIPE,
                None => -EBADF,
            }),
            // sendfile and copy_file_range: callers fall back to read/write.
            71 | 76 | 285 => Ret(-EINVAL),
            72 => self.pselect(p, a),
            73 => self.ppoll(p, a),
            78 => ret(self.resolve(p, fd, a[1], false).and_then(|(guest, host)| {
                let target = match procfs::lookup(self, p, &guest) {
                    Some(procfs::Node::Link(t)) => t,
                    Some(_) => return Err(-EINVAL),
                    None => fs::read_link(&host).map_err(|e| -errno(&e))?.to_string_lossy().into_owned(),
                };
                let n = target.len().min(a[3] as usize);
                p.cpu.mem.write_bytes(a[2], &target.as_bytes()[..n]);
                Ok(n as i64)
            })),
            79 => ret(self.stat_path(p, fd, a[1], a[3]).map(|s| {
                p.cpu.mem.write_bytes(a[2], &s.linux());
                0
            })),
            80 => ret(self.stat_fd(p, fd).map(|s| {
                p.cpu.mem.write_bytes(a[1], &s.linux());
                0
            })),
            81..=84 => Ret(0),
            88 => Ret(self.set_times(p, fd, a[1], a[2], a[3])),
            93 | 94 => {
                let status = (a[0] as i32 & 0xff) << 8;
                if nr == 93 {
                    self.exit_thread(p, status);
                } else {
                    self.exit(p, status);
                }
                Sys::Jumped
            }
            96 => {
                p.clear_tid = a[0];
                Ret(p.pid as i64)
            }
            98 => self.futex(p, a),
            19 => {
                let flags = a[1] as u32;
                let kind = Kind::Event(Cell::new(a[0]), flags & 1 != 0);
                Ret(p.add_fd(OpenFile::new(kind, 2 | flags & O_NONBLOCK, ""), flags & O_CLOEXEC != 0))
            }
            198..=212 | 242 | 243 | 269 => self.sys_socket(p, nr, a),
            99 => Ret(0),
            101 | 115 => {
                let (req, abs) = if nr == 101 { (a[0], false) } else { (a[2], a[1] & 1 != 0) };
                let want = Duration::new(p.cpu.mem.load_u64(req).min(1 << 31), 0)
                    + Duration::from_nanos(p.cpu.mem.load_u64(req + 8).min(999_999_999));
                let boot = self.boot;
                let end = *p.deadline.get_or_insert_with(|| {
                    if !abs {
                        return Instant::now() + want;
                    }
                    // Absolute times are on the clock given to clock_gettime.
                    let clock = if a[0] == 0 { now() } else { boot.elapsed() };
                    Instant::now() + want.saturating_sub(clock)
                });
                if Instant::now() >= end { Ret(0) } else { Sys::Block }
            }
            102 => {
                p.cpu.mem.zero_range(a[1], 32);
                Ret(0)
            }
            103 => {
                if a[0] == 0 && a[1] != 0 {
                    let d = Duration::new(p.cpu.mem.load_u64(a[1] + 16).min(1 << 31), 0)
                        + Duration::from_micros(p.cpu.mem.load_u64(a[1] + 24).min(999_999));
                    p.alarm = (!d.is_zero()).then(|| Instant::now() + d);
                }
                if a[2] != 0 {
                    p.cpu.mem.zero_range(a[2], 32);
                }
                Ret(0)
            }
            113 => {
                let t = match a[0] {
                    0 | 5 => now(),
                    2 | 3 => Duration::from_nanos(p.ticks * 10),
                    _ => self.boot.elapsed() + Duration::from_secs(60),
                };
                p.cpu.mem.store_u64(a[1], t.as_secs());
                p.cpu.mem.store_u64(a[1] + 8, t.subsec_nanos() as u64);
                Ret(0)
            }
            114 => {
                if a[1] != 0 {
                    p.cpu.mem.store_u64(a[1], 0);
                    p.cpu.mem.store_u64(a[1] + 8, 1);
                }
                Ret(0)
            }
            123 => {
                p.cpu.mem.zero_range(a[2], a[1].min(128));
                p.cpu.mem.store_u64(a[2], 1);
                Ret(8)
            }
            124 => Ret(0),
            129 => Ret(self.kill(p, a[0] as i32, a[1] as u32)),
            130 => Ret(self.kill(p, a[0] as i32, a[1] as u32)),
            131 => Ret(self.kill(p, a[1] as i32, a[2] as u32)),
            132 => {
                if a[1] != 0 {
                    p.cpu.mem.zero_range(a[1], 24);
                    p.cpu.mem.store_u32(a[1] + 8, 2); // SS_DISABLE
                }
                Ret(0)
            }
            133 => {
                if p.saved_mask.is_none() {
                    p.saved_mask = Some(p.mask);
                    p.mask = p.cpu.mem.load_u64(a[0]);
                }
                Sys::Block
            }
            134 => {
                let sig = a[0] as usize;
                if !(1..=64).contains(&sig) || (a[1] != 0 && matches!(sig as u32, SIGKILL | SIGSTOP)) {
                    return Ret(-EINVAL);
                }
                let old = p.actions[sig];
                if a[1] != 0 {
                    p.actions[sig] = Action {
                        handler: p.cpu.mem.load_u64(a[1]),
                        flags: p.cpu.mem.load_u64(a[1] + 8),
                        mask: p.cpu.mem.load_u64(a[1] + 16),
                    };
                }
                if a[2] != 0 {
                    p.cpu.mem.store_u64(a[2], old.handler);
                    p.cpu.mem.store_u64(a[2] + 8, old.flags);
                    p.cpu.mem.store_u64(a[2] + 16, old.mask);
                }
                Ret(0)
            }
            135 => {
                let old = p.mask;
                if a[1] != 0 {
                    let set = p.cpu.mem.load_u64(a[1]);
                    p.mask = match a[0] {
                        0 => old | set,
                        1 => old & !set,
                        2 => set,
                        _ => return Ret(-EINVAL),
                    } & !UNMASKABLE;
                }
                if a[2] != 0 {
                    p.cpu.mem.store_u64(a[2], old);
                }
                Ret(0)
            }
            136 => {
                p.cpu.mem.store_u64(a[0], p.pending & p.mask);
                Ret(0)
            }
            137 => Ret(-EAGAIN),
            139 => {
                p.mask = pop_frame(&mut p.cpu) & !UNMASKABLE;
                Sys::Jumped
            }
            140 | 143..=147 | 149 | 151 | 152 | 159 | 161 | 164 => Ret(0),
            141 => Ret(20),
            148 | 150 => {
                for i in 0..3 {
                    p.cpu.mem.store_u32(a[i], 0);
                }
                Ret(0)
            }
            153 => {
                p.cpu.mem.zero_range(a[0], 32);
                Ret(self.boot.elapsed().as_millis() as i64 / 10)
            }
            154 => {
                let pid = if a[0] == 0 { p.pid } else { a[0] as i32 };
                let pgid = if a[1] == 0 { pid } else { a[1] as i32 };
                if pid == p.pid {
                    p.pgid = pgid;
                    return Ret(0);
                }
                let parent = p.pid;
                Ret(match self.procs.get_mut(&pid) {
                    Some(c) if c.ppid == parent => {
                        c.pgid = pgid;
                        0
                    }
                    _ => -ESRCH,
                })
            }
            155 | 156 => {
                let of = |c: &Proc| if nr == 155 { c.pgid } else { c.sid } as i64;
                Ret(if a[0] == 0 || a[0] as i32 == p.pid {
                    of(p)
                } else {
                    self.procs.get(&(a[0] as i32)).map(of).unwrap_or(-ESRCH)
                })
            }
            157 => {
                p.sid = p.pid;
                p.pgid = p.pid;
                Ret(p.pid as i64)
            }
            158 => Ret(0),
            160 => {
                let host = fs::read_to_string(self.root.join("etc/hostname")).unwrap_or_default();
                let host = host.trim();
                let host = if host.is_empty() { "debian-trixie" } else { host };
                let fields = ["Linux", host, "6.12.0-mobileterm", "#1 SMP MobileTerm RV64GC", "riscv64", "(none)"];
                for (i, f) in fields.iter().enumerate() {
                    let mut buf = [0u8; 65];
                    let n = f.len().min(64);
                    buf[..n].copy_from_slice(&f.as_bytes()[..n]);
                    p.cpu.mem.write_bytes(a[0] + i as u64 * 65, &buf);
                }
                Ret(0)
            }
            163 | 261 => {
                let (res, at) = if nr == 163 { (a[0], a[1]) } else { (a[1], a[3]) };
                if at != 0 {
                    let (cur, max) = match res {
                        3 => (8 << 20, u64::MAX),
                        7 => (1024, 1024),
                        _ => (u64::MAX, u64::MAX),
                    };
                    p.cpu.mem.store_u64(at, cur);
                    p.cpu.mem.store_u64(at + 8, max);
                }
                Ret(0)
            }
            165 => {
                p.cpu.mem.zero_range(a[1], 144);
                Ret(0)
            }
            166 => {
                let old = p.umask;
                p.umask = a[0] as u32 & 0o777;
                Ret(old as i64)
            }
            167 => Ret(0),
            168 => {
                for at in [a[0], a[1]] {
                    if at != 0 {
                        p.cpu.mem.store_u32(at, 0);
                    }
                }
                Ret(0)
            }
            169 => {
                let t = now();
                p.cpu.mem.store_u64(a[0], t.as_secs());
                p.cpu.mem.store_u64(a[0] + 8, t.subsec_micros() as u64);
                Ret(0)
            }
            172 => Ret(p.tgid as i64),
            178 => Ret(p.pid as i64),
            173 => Ret(p.ppid as i64),
            174..=177 => Ret(0),
            179 => {
                p.cpu.mem.zero_range(a[0], 112);
                p.cpu.mem.store_u64(a[0], self.boot.elapsed().as_secs() + 60);
                for (off, v) in [(32, 4u64 << 30), (40, 2u64 << 30)] {
                    p.cpu.mem.store_u64(a[0] + off, v);
                }
                p.cpu.mem.store_u16(a[0] + 80, self.procs.len() as u16 + 1);
                p.cpu.mem.store_u32(a[0] + 104, 1);
                Ret(0)
            }
            214 => {
                if a[0] >= 0x1000 && a[0] < 0x1800_0000 {
                    if a[0] < p.brk {
                        p.cpu.mem.zero_range(a[0], p.brk - a[0]);
                    }
                    p.brk = a[0];
                }
                Ret(p.brk as i64)
            }
            215 => {
                if a[0] >= MMAP_BASE && a[1] <= MMAP_END - MMAP_BASE {
                    p.cpu.mem.zero_range(a[0], a[1]);
                }
                Ret(0)
            }
            216 => Ret(-ENOMEM), // mremap: glibc falls back to mmap + copy
            220 => Ret(self.clone(p, a)),
            221 => {
                let strings = |p: &Proc, addr: u64| -> Vec<String> {
                    (0..4096u64)
                        .map(|i| p.cpu.mem.load_u64(addr + i * 8))
                        .take_while(|&s| s != 0 && addr != 0)
                        .map(|s| p.cpu.mem.read_cstring(s))
                        .collect()
                };
                let path = p.cpu.mem.read_cstring(a[0]);
                if path.is_empty() {
                    return Ret(-ENOENT);
                }
                let argv = strings(p, a[1]);
                let envp = strings(p, a[2]);
                let path = if path == "/proc/self/exe" { p.exe.clone() } else { path };
                match self.execve(p, &path, argv, envp) {
                    0 => Sys::Jumped,
                    e => Ret(e),
                }
            }
            222 => Ret(self.mmap(p, a)),
            233 => {
                // MADV_DONTNEED must make anonymous pages read as zero again.
                if a[2] == 4 && a[0] >= MMAP_BASE && a[1] <= MMAP_END - MMAP_BASE {
                    p.cpu.mem.zero_range(a[0], a[1]);
                }
                Ret(0)
            }
            223 | 226..=231 => Ret(0),
            // mincore: answering "mapped" sends gnulib probing the whole address space.
            232 => Ret(-ENOSYS),
            260 => self.wait4(p, a[0] as i32, a[1], a[2], a[3]),
            278 => {
                let mut buf = vec![0; (a[1] as usize).min(4096)];
                rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut buf);
                p.cpu.mem.write_bytes(a[0], &buf);
                Ret(buf.len() as i64)
            }
            291 => ret(self.stat_path(p, fd, a[1], a[2]).map(|s| {
                p.cpu.mem.write_bytes(a[4], &s.statx());
                0
            })),
            _ => Ret(-ENOSYS),
        }
    }
}

fn log_exec_error(tty: &mut super::tty::Tty, path: &str, e: &anyhow::Error) {
    tty.write(format!("mterm: {path}: {e:#}\n").as_bytes());
}

