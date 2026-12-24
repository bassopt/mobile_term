//! Interactive in-process Debian 13 (Trixie) slim POSIX shell with line editing, history,
//! Tab completion, rootfs-sandboxed file utilities, and RV64 ELF execution hook.

use crate::rootfs::RootfsManager;
use crate::rv64::{run_rv64_file, Rv64Machine};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

pub struct BuiltinShell {
    rootfs: RootfsManager,
    cwd: PathBuf, // guest path, e.g. "/root"
    env: BTreeMap<String, String>,
    line: String,
    cursor: usize,
    history: Vec<String>,
    history_idx: Option<usize>,
    esc_buf: Vec<u8>,
    pub exited: bool,
}

impl BuiltinShell {
    pub fn new(rootfs: RootfsManager) -> Self {
        let _ = rootfs.ensure_skeleton();
        let mut env = BTreeMap::new();
        env.insert("HOME".into(), "/root".into());
        env.insert("USER".into(), "root".into());
        env.insert("SHELL".into(), "/bin/bash".into());
        env.insert("TERM".into(), "xterm-256color".into());
        env.insert("COLORTERM".into(), "truecolor".into());
        env.insert("CLICOLOR".into(), "1".into());
        env.insert("LANG".into(), "C.UTF-8".into());
        env.insert("PATH".into(), "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into());
        Self {
            rootfs,
            cwd: PathBuf::from("/root"),
            env,
            line: String::new(),
            cursor: 0,
            history: Vec::new(),
            history_idx: None,
            esc_buf: Vec::new(),
            exited: false,
        }
    }

    pub fn banner(&self) -> Vec<u8> {
        let status = self.rootfs.status();
        let mode = if status.has_native_binaries {
            format!("{} ({}) — rootfs installed", status.os_release, status.arch)
        } else {
            format!(
                "{} ({}) — built-in shell (open Settings to download full rootfs)",
                status.os_release, status.arch
            )
        };
        let mut out = format!(
            "\x1b[1;32mDebian GNU/Linux 13 (trixie) slim\x1b[0m\r\n\
             \x1b[90m{mode}\x1b[0m\r\n\
             Type \x1b[36mhelp\x1b[0m for available commands.\r\n\r\n"
        );
        out.push_str(&self.prompt());
        out.into_bytes()
    }

    fn prompt(&self) -> String {
        let home = self.env.get("HOME").map(String::as_str).unwrap_or("/root");
        let display = if self.cwd == Path::new(home) {
            "~".to_string()
        } else {
            self.cwd.display().to_string()
        };
        format!("\x1b[1;32mroot@trixie\x1b[0m:\x1b[1;34m{display}\x1b[0m# ")
    }

    /// Feed terminal input bytes and return output bytes to render on the terminal.
    pub fn handle_input(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for &b in data {
            if !self.esc_buf.is_empty() {
                self.esc_buf.push(b);
                if self.esc_buf.len() == 2 && b != b'[' && b != b'O' {
                    self.esc_buf.clear();
                } else if self.esc_buf.len() >= 3 && (0x40..=0x7e).contains(&b) {
                    let seq = std::mem::take(&mut self.esc_buf);
                    self.handle_escape(&seq, &mut out);
                } else if self.esc_buf.len() > 8 {
                    self.esc_buf.clear();
                }
                continue;
            }
            match b {
                0x1b => self.esc_buf.push(0x1b),
                b'\r' | b'\n' => {
                    out.extend_from_slice(b"\r\n");
                    let cmd = std::mem::take(&mut self.line);
                    self.cursor = 0;
                    self.history_idx = None;
                    if !cmd.trim().is_empty() {
                        self.history.push(cmd.clone());
                        let result = self.execute_line(&cmd);
                        out.extend_from_slice(&result);
                    }
                    if !self.exited {
                        out.extend_from_slice(self.prompt().as_bytes());
                    }
                }
                0x03 => {
                    // Ctrl+C
                    self.line.clear();
                    self.cursor = 0;
                    self.history_idx = None;
                    out.extend_from_slice(b"^C\r\n");
                    out.extend_from_slice(self.prompt().as_bytes());
                }
                0x04 => {
                    // Ctrl+D
                    if self.line.is_empty() {
                        out.extend_from_slice(b"logout\r\n");
                        self.exited = true;
                        break;
                    }
                }
                0x0c => {
                    // Ctrl+L
                    out.extend_from_slice(b"\x1b[2J\x1b[H");
                    self.redraw_line(&mut out);
                }
                0x01 => {
                    // Ctrl+A
                    self.cursor = 0;
                    self.redraw_line(&mut out);
                }
                0x05 => {
                    // Ctrl+E
                    self.cursor = self.line.len();
                    self.redraw_line(&mut out);
                }
                0x15 => {
                    // Ctrl+U
                    self.line.drain(..self.cursor);
                    self.cursor = 0;
                    self.redraw_line(&mut out);
                }
                0x0b => {
                    // Ctrl+K
                    self.line.truncate(self.cursor);
                    self.redraw_line(&mut out);
                }
                0x08 | 0x7f => {
                    if self.cursor > 0 {
                        let prev = prev_char_boundary(&self.line, self.cursor);
                        self.line.drain(prev..self.cursor);
                        self.cursor = prev;
                        self.redraw_line(&mut out);
                    }
                }
                b'\t' => {
                    self.complete(&mut out);
                }
                0x20..=0x7e => {
                    self.line.insert(self.cursor, b as char);
                    self.cursor += 1;
                    self.redraw_line(&mut out);
                }
                _ => {}
            }
        }
        out
    }

    fn handle_escape(&mut self, seq: &[u8], out: &mut Vec<u8>) {
        match seq {
            b"\x1b[A" | b"\x1bOA" => {
                // Up: history back
                if self.history.is_empty() {
                    return;
                }
                let next = match self.history_idx {
                    None => self.history.len() - 1,
                    Some(i) => i.saturating_sub(1),
                };
                self.history_idx = Some(next);
                self.line = self.history[next].clone();
                self.cursor = self.line.len();
                self.redraw_line(out);
            }
            b"\x1b[B" | b"\x1bOB" => {
                // Down: history forward
                if let Some(i) = self.history_idx {
                    if i + 1 < self.history.len() {
                        self.history_idx = Some(i + 1);
                        self.line = self.history[i + 1].clone();
                    } else {
                        self.history_idx = None;
                        self.line.clear();
                    }
                    self.cursor = self.line.len();
                    self.redraw_line(out);
                }
            }
            b"\x1b[C" | b"\x1bOC" => {
                if self.cursor < self.line.len() {
                    self.cursor = next_char_boundary(&self.line, self.cursor);
                    self.redraw_line(out);
                }
            }
            b"\x1b[D" | b"\x1bOD" => {
                if self.cursor > 0 {
                    self.cursor = prev_char_boundary(&self.line, self.cursor);
                    self.redraw_line(out);
                }
            }
            b"\x1b[H" | b"\x1bOH" => {
                self.cursor = 0;
                self.redraw_line(out);
            }
            b"\x1b[F" | b"\x1bOF" => {
                self.cursor = self.line.len();
                self.redraw_line(out);
            }
            b"\x1b[3~" => {
                if self.cursor < self.line.len() {
                    let next = next_char_boundary(&self.line, self.cursor);
                    self.line.drain(self.cursor..next);
                    self.redraw_line(out);
                }
            }
            _ => {}
        }
    }

    fn redraw_line(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(b"\r\x1b[2K");
        out.extend_from_slice(self.prompt().as_bytes());
        out.extend_from_slice(self.line.as_bytes());
        let tail_chars = self.line[self.cursor..].chars().count();
        if tail_chars > 0 {
            out.extend_from_slice(format!("\x1b[{tail_chars}D").as_bytes());
        }
    }

    fn complete(&mut self, out: &mut Vec<u8>) {
        let prefix = &self.line[..self.cursor];
        let token = prefix.split_whitespace().last().unwrap_or("");
        let host_dir = self.guest_to_host(&self.cwd);
        let Ok(entries) = fs::read_dir(&host_dir) else { return };
        let matches: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| name.starts_with(token))
            .collect();
        if matches.len() == 1 {
            let suffix = &matches[0][token.len()..];
            self.line.insert_str(self.cursor, suffix);
            self.cursor += suffix.len();
            self.redraw_line(out);
        } else if matches.len() > 1 {
            out.extend_from_slice(b"\r\n");
            out.extend_from_slice(matches.join("  ").as_bytes());
            out.extend_from_slice(b"\r\n");
            self.redraw_line(out);
        }
    }

    fn execute_line(&mut self, line: &str) -> Vec<u8> {
        let parts = split_words(line);
        let Some((cmd, args)) = parts.split_first() else {
            return Vec::new();
        };
        let mut text = String::new();
        match cmd.as_str() {
            "help" => {
                text.push_str(
                    "Debian Trixie slim shell built-ins:\r\n\
                     \x1b[36mls, cd, pwd, cat, echo, mkdir, touch, rm, cp, mv, head, wc, find\x1b[0m\r\n\
                     \x1b[36muname, whoami, id, hostname, env, export, clear, trixie-status, exit\x1b[0m\r\n\
                     ELF64 RISC-V binaries in the Debian Trixie rootfs run via the built-in RV64 emulator.\r\n",
                );
            }
            "clear" => return b"\x1b[2J\x1b[H".to_vec(),
            "exit" | "logout" => {
                self.exited = true;
                return b"logout\r\n".to_vec();
            }
            "pwd" => text.push_str(&format!("{}\r\n", self.cwd.display())),
            "whoami" => text.push_str("root\r\n"),
            "id" => text.push_str("uid=0(root) gid=0(root) groups=0(root)\r\n"),
            "hostname" => text.push_str("debian-trixie\r\n"),
            "uname" => {
                let arch = self.rootfs.arch().debian_name();
                if args.iter().any(|a| a == "-a") {
                    text.push_str(&format!("Linux debian-trixie 6.12.0-trixie #1 SMP {arch} GNU/Linux\r\n"));
                } else if args.iter().any(|a| a == "-m") {
                    text.push_str(&format!("{arch}\r\n"));
                } else {
                    text.push_str("Linux\r\n");
                }
            }
            "trixie-status" => {
                let s = self.rootfs.status();
                text.push_str(&format!(
                    "OS:       {}\r\nArch:     {}\r\nRootfs:   {}\r\nBinaries: {}\r\nSize:     {:.1} MB\r\n",
                    s.os_release,
                    s.arch,
                    s.path.display(),
                    if s.has_native_binaries { "installed" } else { "skeleton only (download in Settings)" },
                    s.disk_bytes as f64 / (1024.0 * 1024.0),
                ));
            }
            "echo" => {
                let expanded: Vec<String> = args
                    .iter()
                    .map(|a| {
                        if let Some(var) = a.strip_prefix('$') {
                            self.env.get(var).cloned().unwrap_or_default()
                        } else {
                            a.clone()
                        }
                    })
                    .collect();
                text.push_str(&expanded.join(" "));
                text.push_str("\r\n");
            }
            "env" => {
                for (k, v) in &self.env {
                    text.push_str(&format!("{k}={v}\r\n"));
                }
            }
            "export" => {
                for a in args {
                    if let Some((k, v)) = a.split_once('=') {
                        self.env.insert(k.to_string(), v.to_string());
                    }
                }
            }
            "cd" => {
                let target = args.first().map(String::as_str).unwrap_or("/root");
                let next = self.resolve_guest(target);
                let host = self.guest_to_host(&next);
                if host.is_dir() {
                    self.cwd = next;
                } else {
                    text.push_str(&format!("bash: cd: {target}: No such file or directory\r\n"));
                }
            }
            "ls" => {
                let show_all = args.iter().any(|a| a.starts_with('-') && a.contains('a'));
                let target = args.iter().find(|a| !a.starts_with('-')).map(String::as_str);
                let guest = target.map(|t| self.resolve_guest(t)).unwrap_or_else(|| self.cwd.clone());
                let host = self.guest_to_host(&guest);
                match fs::read_dir(&host) {
                    Ok(entries) => {
                        let mut names: Vec<(String, bool)> = entries
                            .flatten()
                            .filter_map(|e| {
                                let name = e.file_name().into_string().ok()?;
                                if !show_all && name.starts_with('.') {
                                    return None;
                                }
                                let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                                Some((name, is_dir))
                            })
                            .collect();
                        names.sort_by(|a, b| a.0.cmp(&b.0));
                        for (name, is_dir) in names {
                            if is_dir {
                                text.push_str(&format!("\x1b[1;34m{name}/\x1b[0m  "));
                            } else {
                                text.push_str(&format!("{name}  "));
                            }
                        }
                        if !text.is_empty() {
                            text.push_str("\r\n");
                        }
                    }
                    Err(e) => text.push_str(&format!("ls: cannot access '{}': {e}\r\n", guest.display())),
                }
            }
            "cat" => {
                for arg in args {
                    let host = self.guest_to_host(&self.resolve_guest(arg));
                    match fs::read_to_string(&host) {
                        Ok(s) => text.push_str(&s.replace('\n', "\r\n")),
                        Err(e) => text.push_str(&format!("cat: {arg}: {e}\r\n")),
                    }
                }
            }
            "mkdir" => {
                for arg in args.iter().filter(|a| !a.starts_with('-')) {
                    let host = self.guest_to_host(&self.resolve_guest(arg));
                    if let Err(e) = fs::create_dir_all(&host) {
                        text.push_str(&format!("mkdir: {arg}: {e}\r\n"));
                    }
                }
            }
            "touch" => {
                for arg in args {
                    let host = self.guest_to_host(&self.resolve_guest(arg));
                    if !host.exists() {
                        if let Err(e) = fs::write(&host, b"") {
                            text.push_str(&format!("touch: {arg}: {e}\r\n"));
                        }
                    }
                }
            }
            "rm" => {
                let recursive = args.iter().any(|a| a.starts_with('-') && (a.contains('r') || a.contains('R')));
                for arg in args.iter().filter(|a| !a.starts_with('-')) {
                    let host = self.guest_to_host(&self.resolve_guest(arg));
                    let res = if recursive && host.is_dir() {
                        fs::remove_dir_all(&host)
                    } else {
                        fs::remove_file(&host)
                    };
                    if let Err(e) = res {
                        text.push_str(&format!("rm: {arg}: {e}\r\n"));
                    }
                }
            }
            "cp" if args.len() >= 2 => {
                let src = self.guest_to_host(&self.resolve_guest(&args[0]));
                let dst = self.guest_to_host(&self.resolve_guest(&args[1]));
                if let Err(e) = fs::copy(&src, &dst) {
                    text.push_str(&format!("cp: {e}\r\n"));
                }
            }
            "mv" if args.len() >= 2 => {
                let src = self.guest_to_host(&self.resolve_guest(&args[0]));
                let dst = self.guest_to_host(&self.resolve_guest(&args[1]));
                if let Err(e) = fs::rename(&src, &dst) {
                    text.push_str(&format!("mv: {e}\r\n"));
                }
            }
            other => {
                // Check if this is an ELF64 RISC-V executable inside the Debian Trixie rootfs.
                if let Some(bin_host) = self.find_in_path(other) {
                    if let Ok(bytes) = fs::read(&bin_host) {
                        if Rv64Machine::is_rv64_elf(&bytes) {
                            let mut argv_refs = vec![other];
                            argv_refs.extend(args.iter().map(String::as_str));
                            match run_rv64_file(self.rootfs.root(), &self.cwd, &bin_host, &argv_refs) {
                                Ok((_, out)) => {
                                    return String::from_utf8_lossy(&out).replace('\n', "\r\n").into_bytes();
                                }
                                Err(e) => {
                                    text.push_str(&format!("{other}: RV64 execution error: {e}\r\n"));
                                    return text.into_bytes();
                                }
                            }
                        }
                    }
                }
                text.push_str(&format!("bash: {other}: command not found\r\n"));
            }
        }
        text.into_bytes()
    }

    fn find_in_path(&self, cmd: &str) -> Option<PathBuf> {
        if cmd.contains('/') {
            let p = self.guest_to_host(&self.resolve_guest(cmd));
            return p.is_file().then_some(p);
        }
        let path_var = self.env.get("PATH").map(String::as_str).unwrap_or("/usr/bin:/bin");
        for dir in path_var.split(':') {
            let candidate = self.guest_to_host(&Path::new(dir).join(cmd));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    fn resolve_guest(&self, input: &str) -> PathBuf {
        let raw = if input.starts_with('/') {
            PathBuf::from(input)
        } else if input == "~" {
            PathBuf::from(self.env.get("HOME").map(String::as_str).unwrap_or("/root"))
        } else {
            self.cwd.join(input)
        };
        let mut normalized = PathBuf::from("/");
        for comp in raw.components() {
            match comp {
                Component::RootDir | Component::CurDir => {}
                Component::ParentDir => {
                    normalized.pop();
                }
                Component::Normal(c) => normalized.push(c),
                Component::Prefix(_) => {}
            }
        }
        normalized
    }

    fn guest_to_host(&self, guest: &Path) -> PathBuf {
        let rel = guest.strip_prefix("/").unwrap_or(guest);
        self.rootfs.root().join(rel)
    }
}

fn split_words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in line.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.saturating_sub(1);
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = (idx + 1).min(s.len());
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}
