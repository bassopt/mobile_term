//! Native POSIX PTY backend for Android (`proot` + Debian Trixie slim rootfs) and Unix hosts.

#[cfg(all(unix, not(target_os = "ios")))]
pub mod unix_pty {
    use anyhow::{bail, Context, Result};
    use std::ffi::CString;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{FromRawFd, RawFd};
    use std::path::Path;

    pub struct PtySession {
        master_fd: RawFd,
        child_pid: libc::pid_t,
    }

    impl PtySession {
        /// Spawn Debian Trixie slim via `proot` inside a freshly allocated PTY.
        pub fn spawn_proot(
            proot_bin: &Path,
            rootfs: &Path,
            login_shell: &str,
            cols: u16,
            rows: u16,
        ) -> Result<(Self, File, File)> {
            let mut master: RawFd = -1;
            let mut slave: RawFd = -1;
            let mut ws = libc::winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            let rc = unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut ws,
                )
            };
            if rc != 0 {
                bail!("openpty failed: {}", std::io::Error::last_os_error());
            }

            let proot_c = CString::new(proot_bin.to_string_lossy().as_ref())?;
            let rootfs_s = rootfs.to_string_lossy().to_string();
            let tmp_bind = format!("{rootfs_s}/tmp:/tmp");
            let args_vec = [
                proot_bin.to_string_lossy().to_string(),
                "-0".into(),
                "--link2symlink".into(),
                "-r".into(),
                rootfs_s,
                "-b".into(),
                "/dev".into(),
                "-b".into(),
                "/proc".into(),
                "-b".into(),
                "/sys".into(),
                "-b".into(),
                tmp_bind,
                "-w".into(),
                "/root".into(),
                "/usr/bin/env".into(),
                "-i".into(),
                "HOME=/root".into(),
                "TERM=xterm-256color".into(),
                "COLORTERM=truecolor".into(),
                "CLICOLOR=1".into(),
                "LANG=C.UTF-8".into(),
                "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
                if rootfs.join(login_shell.trim_start_matches('/')).exists() {
                    login_shell.to_string()
                } else {
                    "/bin/bash".into()
                },
                "-l".into(),
            ];
            let c_args: Vec<CString> = args_vec
                .iter()
                .map(|s| CString::new(s.as_str()).context("NUL in arg"))
                .collect::<Result<_>>()?;
            let mut argv_ptrs: Vec<*const libc::c_char> =
                c_args.iter().map(|s| s.as_ptr()).collect();
            argv_ptrs.push(std::ptr::null());

            let pid = unsafe { libc::fork() };
            if pid < 0 {
                unsafe {
                    libc::close(master);
                    libc::close(slave);
                }
                bail!("fork failed: {}", std::io::Error::last_os_error());
            }
            if pid == 0 {
                unsafe {
                    libc::close(master);
                    libc::setsid();
                    #[cfg(target_os = "linux")]
                    libc::ioctl(slave, libc::TIOCSCTTY as _, 0);
                    #[cfg(target_os = "macos")]
                    libc::ioctl(slave, libc::TIOCSCTTY as _, 0);
                    libc::dup2(slave, 0);
                    libc::dup2(slave, 1);
                    libc::dup2(slave, 2);
                    if slave > 2 {
                        libc::close(slave);
                    }
                    libc::execv(proot_c.as_ptr(), argv_ptrs.as_ptr());
                    libc::_exit(127);
                }
            }

            unsafe { libc::close(slave) };
            let dup_fd = unsafe { libc::dup(master) };
            let reader = unsafe { File::from_raw_fd(master) };
            let writer = unsafe { File::from_raw_fd(dup_fd) };
            Ok((Self { master_fd: master, child_pid: pid }, reader, writer))
        }

        pub fn resize(&self, cols: u16, rows: u16) {
            let ws = libc::winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            unsafe {
                libc::ioctl(self.master_fd, libc::TIOCSWINSZ as _, &ws);
            }
        }

        pub fn terminate(&self) {
            unsafe {
                libc::kill(self.child_pid, libc::SIGHUP);
                libc::kill(self.child_pid, libc::SIGTERM);
            }
        }
    }

    pub fn read_chunk(reader: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
        reader.read(buf)
    }

    pub fn write_all(writer: &mut File, data: &[u8]) -> std::io::Result<()> {
        writer.write_all(data)
    }
}
