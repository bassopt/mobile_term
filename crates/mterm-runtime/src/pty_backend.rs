//! Native POSIX PTY backend for Android (`proot` + Debian Trixie slim rootfs) and Unix hosts.

#[cfg(all(unix, not(target_os = "ios")))]
pub mod unix_pty {
    use anyhow::{bail, Context, Result};
    use crate::vfs;
    use std::fs::File;
    use std::os::fd::{AsRawFd, FromRawFd, RawFd};
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::{Child, Command};
    use std::time::Duration;

    pub struct PtySession {
        master: File,
        child: Option<Child>,
    }

    impl PtySession {
        /// Spawn Debian Trixie slim via `proot` inside a freshly allocated PTY.
        pub fn spawn_proot(
            proot_bin: &Path,
            rootfs: &Path,
            shared: Option<&Path>,
            login_shell: &str,
            cols: u16,
            rows: u16,
        ) -> Result<(Self, File, File)> {
            let mut master: RawFd = -1;
            let mut slave: RawFd = -1;
            let mut ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
            let rc = unsafe {
                libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), &mut ws)
            };
            if rc != 0 {
                bail!("openpty failed: {}", std::io::Error::last_os_error());
            }
            unsafe { libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC) };
            // Owned from here on, so that errors close them.
            let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };

            let shell = if vfs::host_path(rootfs, "/", login_shell).is_file() { login_shell } else { "/bin/bash" };
            let tmp = rootfs.join("tmp");
            // proot's own scratch files; apps have no /tmp on Android.
            let proot_tmp = rootfs.with_extension("proot-tmp");
            std::fs::create_dir_all(&tmp)?;
            std::fs::create_dir_all(&proot_tmp)?;

            let mut command = Command::new(proot_bin);
            if let Some(shared) = shared {
                command.arg("-b").arg(format!("{}:{}", shared.display(), crate::rootfs::SHARED_DIR));
            }
            command
                .env("PROOT_TMP_DIR", &proot_tmp)
                // Apps may only execute files that shipped with them.
                .env("PROOT_LOADER", proot_bin.with_file_name("libproot-loader.so"))
                .args(["-0", "--link2symlink", "--kill-on-exit", "--sysvipc", "-r"])
                .arg(rootfs)
                .args(["-b", "/dev", "-b", "/proc", "-b", "/sys", "-b"])
                .arg(format!("{}:/dev/shm", tmp.display()))
                .args(["-w", "/root", "/usr/bin/env", "-i"])
                .args([
                    "HOME=/root",
                    "USER=root",
                    "LOGNAME=root",
                    "TERM=xterm-256color",
                    "COLORTERM=truecolor",
                    "LANG=C.UTF-8",
                    "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                ])
                .arg(format!("SHELL={shell}"))
                .args([shell, "-l"])
                .stdin(slave.try_clone()?)
                .stdout(slave.try_clone()?)
                .stderr(slave);
            unsafe {
                // Make the PTY the controlling terminal, for job control and Ctrl+C.
                command.pre_exec(|| {
                    if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let child = command.spawn().context("could not run proot")?;
            let reader = master.try_clone()?;
            let writer = master.try_clone()?;
            Ok((Self { master, child: Some(child) }, reader, writer))
        }

        pub fn resize(&self, cols: u16, rows: u16) {
            let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
            unsafe {
                libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws);
            }
        }
    }

    impl Drop for PtySession {
        fn drop(&mut self) {
            let Some(mut child) = self.child.take() else { return };
            std::thread::spawn(move || {
                // An exited but unreaped child still holds its pid, so this is safe.
                unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGHUP) };
                std::thread::sleep(Duration::from_millis(500));
                let _ = child.kill();
                let _ = child.wait();
            });
        }
    }
}
