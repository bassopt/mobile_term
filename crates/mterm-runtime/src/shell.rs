//! Interactive in-process POSIX shell with line editing, history,
//! Tab completion, pipes (`|`), redirection (`>`, `>>`), chaining (`;`, `&&`, `||`),
//! `sudo`, `df`, `ssh`/`ssh-keygen`, GNU coreutils, and RV64 ELF execution.

use crate::rootfs::RootfsManager;
use crate::vfs;
use crate::words::{self, Redirect, Token};
use crate::linux::{self, elf::is_rv64_elf};
use crate::ssh::{parse_ssh_args, run_ssh_keygen, SshSpec, OPENSSH_VERSION};
use base64::Engine as _;
use chrono::Local;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::Instant;
use tar::Archive;

/// Output of feeding terminal bytes into `BuiltinShell`.
pub struct ShellStep {
    pub output: Vec<u8>,
    pub async_job: Option<AsyncJob>,
}

/// Long-running or interactive command executed asynchronously by the session loop.
pub enum AsyncJob {
    Curl { args: Vec<String>, cwd: PathBuf },
    Wget { args: Vec<String>, cwd: PathBuf },
    Ssh { spec: SshSpec },
    /// A guest program; `program` is its guest path.
    Guest { program: String, argv: Vec<String>, cwd: PathBuf, env: Vec<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellFlavor {
    Bash,
    Zsh,
}

pub struct BuiltinShell {
    rootfs: RootfsManager,
    cwd: PathBuf, // guest path, e.g. "/root"
    env: BTreeMap<String, String>,
    aliases: BTreeMap<String, String>,
    flavor: ShellFlavor,
    started_at: Instant,
    last_status: i32,
    line: String,
    cursor: usize,
    history: Vec<String>,
    history_idx: Option<usize>,
    esc_buf: Vec<u8>,
    /// Bytes of a UTF-8 character still being received.
    utf8_buf: Vec<u8>,
    /// What is left of a command chain after an asynchronous job.
    pending: Vec<(ChainOp, String)>,
    pub exited: bool,
}

impl BuiltinShell {
    pub fn new(rootfs: RootfsManager) -> Self {
        let _ = rootfs.ensure_skeleton();
        let default_shell = rootfs.default_shell();
        let flavor = if default_shell.ends_with("zsh") {
            ShellFlavor::Zsh
        } else {
            ShellFlavor::Bash
        };
        let mut env = BTreeMap::new();
        env.insert("HOME".into(), "/root".into());
        env.insert("USER".into(), "root".into());
        env.insert("LOGNAME".into(), "root".into());
        env.insert("SHELL".into(), default_shell);
        env.insert("TERM".into(), "xterm-256color".into());
        env.insert("COLORTERM".into(), "truecolor".into());
        env.insert("CLICOLOR".into(), "1".into());
        env.insert("TERMINFO".into(), "/usr/share/terminfo".into());
        env.insert("TERMINFO_DIRS".into(), "/usr/share/terminfo:/lib/terminfo:/etc/terminfo".into());
        env.insert("LANG".into(), "C.UTF-8".into());
        env.insert(
            "PATH".into(),
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
        );
        let mut aliases = BTreeMap::new();
        aliases.insert("ll".into(), "ls -alF".into());
        aliases.insert("la".into(), "ls -A".into());
        let mut shell = Self {
            rootfs,
            cwd: PathBuf::from("/root"),
            env,
            aliases,
            flavor,
            started_at: Instant::now(),
            last_status: 0,
            line: String::new(),
            cursor: 0,
            history: Vec::new(),
            history_idx: None,
            esc_buf: Vec::new(),
            utf8_buf: Vec::new(),
            pending: Vec::new(),
            exited: false,
        };
        shell.source_rc_file("/etc/profile");
        match flavor {
            ShellFlavor::Bash => {
                shell.source_rc_file("/etc/bash.bashrc");
                shell.source_rc_file("/root/.bashrc");
            }
            ShellFlavor::Zsh => {
                shell.source_rc_file("/root/.zshrc");
            }
        }
        shell
    }

    /// Source exports, aliases, and `source`/`.` includes from an rc file (e.g. `/root/.bashrc` or `/root/.zshrc`).
    fn source_rc_file(&mut self, guest_path: &str) -> bool {
        self.source_rc_depth(guest_path, 0)
    }

    fn source_rc_depth(&mut self, guest_path: &str, depth: usize) -> bool {
        if depth > 4 {
            return false;
        }
        let host = self.guest_to_host(&self.resolve_guest(guest_path));
        let Ok(bytes) = fs::read(&host) else {
            return false;
        };
        // One entry per open `if`: true once its first branch has ended.
        let mut ifs: Vec<bool> = Vec::new();
        let mut in_function = false;
        for raw_line in String::from_utf8_lossy(&bytes).lines() {
            let line = raw_line.trim();
            if in_function {
                in_function = raw_line != "}";
                continue;
            }
            if line.ends_with('{') && line.contains("()") {
                in_function = true;
                continue;
            }
            if line.starts_with("if ") {
                ifs.push(false);
                continue;
            }
            if line == "else" || line.starts_with("elif ") {
                if let Some(done) = ifs.last_mut() {
                    *done = true;
                }
                continue;
            }
            if line == "fi" || line.starts_with("fi ") || line.starts_with("fi;") {
                ifs.pop();
                continue;
            }
            if ifs.iter().any(|&done| done) {
                continue;
            }
            if line.is_empty()
                || line.starts_with('#')
                || line.starts_with("if ")
                || line.starts_with("elif ")
                || line.starts_with("else")
                || line.starts_with("fi")
                || line.starts_with("eval ")
                || line.starts_with("autoload ")
                || line.starts_with("setopt ")
                || line.starts_with("zstyle ")
            {
                continue;
            }
            if let Some(rest) = line.strip_prefix("source ").or_else(|| line.strip_prefix(". ")) {
                let target = self.expand_env_inline(&unquote(rest.trim()));
                if !target.is_empty() {
                    self.source_rc_depth(&target, depth + 1);
                }
            } else if let Some(rest) = line.strip_prefix("export ") {
                if let Some((k, v)) = rest.split_once('=') {
                    let k = k.trim();
                    let raw_v = v.trim();
                    let v = if raw_v.starts_with('\'') && raw_v.ends_with('\'') {
                        unquote(raw_v)
                    } else {
                        self.expand_env_inline(&unquote(raw_v))
                    };
                    if !k.is_empty() {
                        self.env.insert(k.to_string(), v);
                    }
                }
            } else if let Some(rest) = line.strip_prefix("alias ") {
                if let Some((k, v)) = rest.split_once('=') {
                    let k = k.trim();
                    let v = unquote(v.trim());
                    if !k.is_empty() {
                        // Avoid infinite alias recursion like `alias ls='ls --color=auto'` in BuiltinShell
                        let first_word = v.split_whitespace().next().unwrap_or("");
                        if first_word != k {
                            self.aliases.insert(k.to_string(), v);
                        }
                    }
                }
            } else if let Some((k, v)) = line.split_once('=') {
                let k = k.trim();
                if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    let raw_v = v.trim();
                    let val = if raw_v.starts_with('\'') && raw_v.ends_with('\'') {
                        unquote(raw_v)
                    } else {
                        self.expand_env_inline(&unquote(raw_v))
                    };
                    self.env.insert(k.to_string(), val);
                }
            }
        }
        true
    }

    fn expand_env_inline(&self, s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let chars: Vec<char> = s.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            if chars[i] == '$' && i + 1 < chars.len() {
                if chars[i + 1] == '{' {
                    if let Some(end) = chars[i + 2..].iter().position(|&c| c == '}') {
                        let name: String = chars[i + 2..i + 2 + end].iter().collect();
                        if let Some(v) = self.env.get(&name) {
                            out.push_str(v);
                        }
                        i += 3 + end;
                        continue;
                    }
                } else if chars[i + 1].is_ascii_alphabetic() || chars[i + 1] == '_' {
                    let mut j = i + 1;
                    while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                        j += 1;
                    }
                    let name: String = chars[i + 1..j].iter().collect();
                    if let Some(v) = self.env.get(&name) {
                        out.push_str(v);
                    }
                    i = j;
                    continue;
                }
            }
            out.push(chars[i]);
            i += 1;
        }
        out
    }

    pub fn rootfs(&self) -> &RootfsManager {
        &self.rootfs
    }

    pub fn banner(&self) -> Vec<u8> {
        let status = self.rootfs.status();
        let mut out = format!(
            "\x1b[1;32m{}\x1b[0m\r\n\
             Built-in shell. Type \x1b[36mhelp\x1b[0m.\r\n\
             For real bash and apk, get\r\n\
             Alpine in Settings.\r\n\r\n",
            status.os_release
        );
        out.push_str(&self.prompt());
        out.into_bytes()
    }

    pub fn prompt(&self) -> String {
        let home = self.env.get("HOME").map(String::as_str).unwrap_or("/root");
        let user = self.env.get("USER").map(String::as_str).unwrap_or("root");
        let host = fs::read_to_string(self.rootfs.root().join("etc/hostname"))
            .unwrap_or_else(|_| "alpine".into());
        let host = host.trim();
        let display = if self.cwd == Path::new(home) {
            "~".to_string()
        } else if let Some(rest) = self.cwd.to_string_lossy().strip_prefix(&format!("{home}/")) {
            format!("~/{rest}")
        } else {
            self.cwd.display().to_string()
        };
        let basename = self
            .cwd
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".into());

        match self.flavor {
            ShellFlavor::Bash => {
                if let Some(ps1) = self.env.get("PS1").filter(|s| !s.is_empty()) {
                    return render_bash_ps1(ps1, user, host, &display, &basename);
                }
                format!("\x1b[1;32m{user}@{host}\x1b[0m:\x1b[1;34m{display}\x1b[0m# ")
            }
            ShellFlavor::Zsh => {
                if let Some(prompt) = self.env.get("PROMPT").or_else(|| self.env.get("PS1")).filter(|s| !s.is_empty()) {
                    return render_zsh_prompt(prompt, user, host, &display, &self.cwd.display().to_string());
                }
                format!("\x1b[1;32m{user}@{host}\x1b[0m \x1b[1;36m{display}\x1b[0m \x1b[1;35m%\x1b[0m ")
            }
        }
    }

    /// Feed terminal input bytes and return output bytes + optional async job to execute.
    pub fn handle_input(&mut self, data: &[u8]) -> ShellStep {
        let mut out = Vec::new();
        let mut async_job = None;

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
                        let (result, job) = self.execute_command_line(&cmd);
                        out.extend_from_slice(&result);
                        if job.is_some() {
                            async_job = job;
                            break;
                        }
                    }
                    if !self.exited {
                        out.extend_from_slice(self.prompt().as_bytes());
                    }
                }
                0x03 => {
                    self.line.clear();
                    self.cursor = 0;
                    self.history_idx = None;
                    out.extend_from_slice(b"^C\r\n");
                    out.extend_from_slice(self.prompt().as_bytes());
                }
                0x04 => {
                    if self.line.is_empty() {
                        out.extend_from_slice(b"logout\r\n");
                        self.exited = true;
                        break;
                    }
                }
                0x0c => {
                    out.extend_from_slice(b"\x1b[2J\x1b[H");
                    self.redraw_line(&mut out);
                }
                0x01 => {
                    self.cursor = 0;
                    self.redraw_line(&mut out);
                }
                0x05 => {
                    self.cursor = self.line.len();
                    self.redraw_line(&mut out);
                }
                0x15 => {
                    self.line.drain(..self.cursor);
                    self.cursor = 0;
                    self.redraw_line(&mut out);
                }
                0x0b => {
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
                0x20..=0x7e => self.insert(b as char, &mut out),
                0x80..=0xff => {
                    self.utf8_buf.push(b);
                    match std::str::from_utf8(&self.utf8_buf) {
                        Ok(s) => {
                            let c = s.chars().next();
                            self.utf8_buf.clear();
                            if let Some(c) = c {
                                self.insert(c, &mut out);
                            }
                        }
                        Err(e) if e.error_len().is_some() || self.utf8_buf.len() >= 4 => {
                            self.utf8_buf.clear();
                        }
                        Err(_) => {}
                    }
                }
                _ => {}
            }
        }
        ShellStep { output: out, async_job }
    }

    fn handle_escape(&mut self, seq: &[u8], out: &mut Vec<u8>) {
        match seq {
            b"\x1b[A" | b"\x1bOA" => {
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
        let prompt = self.prompt();
        let last = prompt.rsplit('\n').next().unwrap_or(&prompt);
        out.extend_from_slice(b"\r\x1b[2K");
        out.extend_from_slice(last.as_bytes());
        out.extend_from_slice(self.line.as_bytes());
        let tail_chars = self.line[self.cursor..].chars().count();
        if tail_chars > 0 {
            out.extend_from_slice(format!("\x1b[{tail_chars}D").as_bytes());
        }
    }

    fn insert(&mut self, c: char, out: &mut Vec<u8>) {
        self.line.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        if self.cursor == self.line.len() {
            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        } else {
            self.redraw_line(out);
        }
    }

    fn complete(&mut self, out: &mut Vec<u8>) {
        let prefix = &self.line[..self.cursor];
        let token = prefix.split_whitespace().last().unwrap_or("");
        let (dir_prefix, file_prefix) = match token.rfind('/') {
            Some(idx) => (&token[..=idx], &token[idx + 1..]),
            None => ("", token),
        };
        let search_guest = if dir_prefix.is_empty() {
            self.cwd.clone()
        } else {
            self.resolve_guest(dir_prefix)
        };
        let host_dir = self.guest_to_host(&search_guest);
        let Ok(entries) = fs::read_dir(&host_dir) else { return };
        let matches: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| name.starts_with(file_prefix))
            .collect();
        if matches.len() == 1 {
            let suffix = &matches[0][file_prefix.len()..];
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

    /// Execute a full command line with `;`, `&&`, `||` chaining, pipes and redirects.
    fn execute_command_line(&mut self, line: &str) -> (Vec<u8>, Option<AsyncJob>) {
        self.pending = split_chain(line);
        self.run_pending()
    }

    fn run_pending(&mut self) -> (Vec<u8>, Option<AsyncJob>) {
        let mut combined = Vec::new();
        while !self.pending.is_empty() && !self.exited {
            let (op, seg) = self.pending.remove(0);
            let ok = self.last_status == 0;
            if seg.trim().is_empty() || matches!(op, ChainOp::And) && !ok || matches!(op, ChainOp::Or) && ok {
                continue;
            }
            let (out, status, job) = self.execute_pipeline(seg.trim());
            combined.extend_from_slice(&out);
            self.last_status = status;
            if job.is_some() {
                return (combined, job);
            }
        }
        (combined, None)
    }

    /// Continue after an asynchronous job finished with `status`.
    pub fn resume(&mut self, status: i32) -> ShellStep {
        self.last_status = status;
        // Ctrl+C abandons the rest of the line.
        if status == 130 {
            self.pending.clear();
        }
        let (mut output, async_job) = self.run_pending();
        if async_job.is_none() && !self.exited {
            output.extend_from_slice(self.prompt().as_bytes());
        }
        ShellStep { output, async_job }
    }

    fn glob(&self, pattern: &str) -> Vec<String> {
        let (dir, name) = match pattern.rfind('/') {
            Some(i) => (&pattern[..=i], &pattern[i + 1..]),
            None => ("", pattern),
        };
        let dir: String = dir.replace('\\', "");
        let base = if dir.is_empty() { self.cwd.clone() } else { self.resolve_guest(&dir) };
        let mut found: Vec<String> = fs::read_dir(self.guest_to_host(&base))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| words::matches(name, n))
            .map(|n| format!("{dir}{n}"))
            .collect();
        found.sort();
        found
    }

    fn execute_pipeline(&mut self, segment: &str) -> (Vec<u8>, i32, Option<AsyncJob>) {
        let stages = split_pipes(segment);
        let mut stdin_buf: Option<String> = None;
        let mut shown = String::new();
        let mut last_status = 0;

        for (idx, stage) in stages.iter().enumerate() {
            let is_last = idx + 1 == stages.len();
            let home = self.env.get("HOME").cloned().unwrap_or_else(|| "/root".into());
            let tokens = words::tokenize(stage, &home, &|name| {
                if name == "?" {
                    Some(self.last_status.to_string())
                } else {
                    self.env.get(name).cloned()
                }
            });
            let mut argv = Vec::new();
            let mut redirects = Vec::new();
            let mut tokens = tokens.into_iter();
            while let Some(token) = tokens.next() {
                match token {
                    Token::Word(word, pattern) => match pattern.map(|p| self.glob(&p)) {
                        Some(found) if !found.is_empty() => argv.extend(found),
                        _ => argv.push(word),
                    },
                    Token::Redirect(r @ (Redirect::ErrToOut | Redirect::OutToErr)) => {
                        redirects.push((r, String::new()));
                    }
                    Token::Redirect(r) => match tokens.next() {
                        Some(Token::Word(target, _)) => redirects.push((r, target)),
                        _ => return (b"bash: syntax error near redirection\r\n".to_vec(), 2, None),
                    },
                }
            }
            let Some((raw_cmd, raw_args)) = argv.split_first() else {
                continue;
            };

            // Expand simple aliases
            let mut expanded = self.aliases.get(raw_cmd).map(|a| split_words(a)).unwrap_or_default();
            if expanded.is_empty() {
                expanded.push(raw_cmd.clone());
            }
            expanded.extend(raw_args.iter().cloned());
            let cmd = expanded.remove(0);
            let args = expanded;

            for (redirect, target) in &redirects {
                if *redirect == Redirect::In {
                    let host = self.guest_to_host(&self.resolve_guest(target));
                    match fs::read(&host) {
                        Ok(b) => stdin_buf = Some(String::from_utf8_lossy(&b).into_owned()),
                        Err(e) => return (format!("bash: {target}: {e}\r\n").into_bytes(), 1, None),
                    }
                }
            }

            // Dispatch single command (may return an AsyncJob)
            let (out_text, status, job) = self.dispatch_command(&cmd, &args, stdin_buf.as_deref());
            last_status = status;

            if job.is_some() {
                if !is_last || redirects.iter().any(|r| r.0 != Redirect::ErrToOut) {
                    let msg = format!("bash: piping or redirecting `{cmd}` needs the full Debian install (Settings)\r\n");
                    return (msg.into_bytes(), 1, None);
                }
                shown.push_str(&out_text);
                return (to_crlf(&shown).into_bytes(), status, job);
            }

            // Failed builtins report on the same string, so treat that as stderr.
            let failed = status != 0 && !matches!(cmd.as_str(), "grep" | "egrep" | "fgrep");
            let (mut stdout, mut stderr) =
                if failed { (String::new(), out_text) } else { (out_text, String::new()) };
            let mut stdout_to: Option<(PathBuf, bool)> = None;
            let mut stderr_to: Option<(PathBuf, bool)> = None;
            for (redirect, target) in &redirects {
                let path = || Some(self.resolve_guest(target));
                match *redirect {
                    Redirect::Out { append } => stdout_to = path().map(|p| (p, append)),
                    Redirect::Err { append } => stderr_to = path().map(|p| (p, append)),
                    Redirect::Both => {
                        stdout.push_str(&std::mem::take(&mut stderr));
                        stdout_to = path().map(|p| (p, false));
                    }
                    Redirect::ErrToOut => match &stdout_to {
                        Some(to) => stderr_to = Some((to.0.clone(), true)),
                        None => stdout.push_str(&std::mem::take(&mut stderr)),
                    },
                    Redirect::OutToErr => stderr.push_str(&std::mem::take(&mut stdout)),
                    Redirect::In => {}
                }
            }
            for (text, to) in [(&mut stdout, &stdout_to), (&mut stderr, &stderr_to)] {
                let Some((guest, append)) = to else { continue };
                if guest != Path::new("/dev/null") {
                    let res = OpenOptions::new()
                        .create(true)
                        .write(true)
                        .append(*append)
                        .truncate(!*append)
                        .open(self.guest_to_host(guest))
                        .and_then(|mut f| f.write_all(text.as_bytes()));
                    if let Err(e) = res {
                        return (format!("bash: {}: {e}\r\n", guest.display()).into_bytes(), 1, None);
                    }
                }
                text.clear();
            }
            shown.push_str(&stderr);
            if is_last {
                shown.push_str(&stdout);
            } else {
                stdin_buf = Some(stdout);
            }
        }
        (to_crlf(&shown).into_bytes(), last_status, None)
    }

    fn dispatch_command(
        &mut self,
        cmd: &str,
        args: &[String],
        stdin: Option<&str>,
    ) -> (String, i32, Option<AsyncJob>) {
        match cmd {
            "sudo" => self.cmd_sudo(args, stdin),
            "apk" | "apt" | "apt-get" => (
                format!("{cmd}: install Alpine in Settings to get the `apk` package manager\n"),
                127,
                None,
            ),
            "ssh" => {
                let default_user = self.env.get("USER").map(String::as_str).unwrap_or("root");
                match parse_ssh_args(args, default_user) {
                    Ok(spec) if spec.show_version => (format!("{OPENSSH_VERSION}\n"), 0, None),
                    Ok(spec) => (String::new(), 0, Some(AsyncJob::Ssh { spec })),
                    Err(e) => (format!("{e}\n"), 2, None),
                }
            }
            "ssh-keygen" => match run_ssh_keygen(&self.rootfs, &self.cwd, args) {
                Ok(s) => (s, 0, None),
                Err(e) => (format!("ssh-keygen: {e}\n"), 1, None),
            },
            "curl" => (
                String::new(),
                0,
                Some(AsyncJob::Curl {
                    args: args.to_vec(),
                    cwd: self.cwd.clone(),
                }),
            ),
            "wget" => (
                String::new(),
                0,
                Some(AsyncJob::Wget {
                    args: args.to_vec(),
                    cwd: self.cwd.clone(),
                }),
            ),
            "help" => (self.cmd_help(), 0, None),
            "clear" => ("\x1b[2J\x1b[H".into(), 0, None),
            "exit" | "logout" => {
                self.exited = true;
                ("logout\n".into(), 0, None)
            }
            "true" => (String::new(), 0, None),
            "false" => (String::new(), 1, None),
            "bash" | "sh" => self.cmd_subshell(ShellFlavor::Bash, args),
            "zsh" => self.cmd_subshell(ShellFlavor::Zsh, args),
            "chsh" => self.cmd_chsh(args),
            "source" | "." => {
                let Some(path) = args.first() else {
                    return ("source: filename argument required\n".into(), 2, None);
                };
                if self.source_rc_file(path) {
                    (String::new(), 0, None)
                } else {
                    (format!("bash: {path}: No such file or directory\n"), 1, None)
                }
            }
            "pwd" => (format!("{}\n", self.cwd.display()), 0, None),
            "whoami" => (
                format!("{}\n", self.env.get("USER").map(String::as_str).unwrap_or("root")),
                0,
                None,
            ),
            "id" => ("uid=0(root) gid=0(root) groups=0(root),27(sudo)\n".into(), 0, None),
            "hostname" => {
                let h = fs::read_to_string(self.rootfs.root().join("etc/hostname"))
                    .unwrap_or_else(|_| "alpine\n".into());
                (h, 0, None)
            }
            "uname" => {
                let arch = self.rootfs.arch().machine();
                if args.iter().any(|a| a == "-a") {
                    (format!("Linux alpine 6.12.0 #1 SMP {arch} Linux\n"), 0, None)
                } else if args.iter().any(|a| a == "-m") {
                    (format!("{arch}\n"), 0, None)
                } else if args.iter().any(|a| a == "-r") {
                    ("6.12.0\n".into(), 0, None)
                } else {
                    ("Linux\n".into(), 0, None)
                }
            }
            "df" => (self.cmd_df(args), 0, None),
            "du" => (self.cmd_du(args), 0, None),
            "free" => (self.cmd_free(args), 0, None),
            "uptime" => (self.cmd_uptime(), 0, None),
            "date" => (format!("{}\n", Local::now().format("%a %b %e %H:%M:%S %Z %Y")), 0, None),
            "ps" => (
                "  PID TTY          TIME CMD\n    1 pts/0    00:00:00 init\n   42 pts/0    00:00:00 bash\n   99 pts/0    00:00:00 ps\n"
                    .into(),
                0,
                None,
            ),
            "rootfs-status" => {
                let s = self.rootfs.status();
                (
                    format!(
                        "OS:       {}\nArch:     {}\nRootfs:   {}\nBinaries: {}\nSize:     {:.1} MB\n",
                        s.os_release,
                        s.arch,
                        s.path.display(),
                        if s.has_native_binaries {
                            "installed"
                        } else {
                            "built-in (download full rootfs in Settings)"
                        },
                        s.disk_bytes as f64 / (1024.0 * 1024.0),
                    ),
                    0,
                    None,
                )
            }
            "echo" => {
                let no_nl = args.first().map(String::as_str) == Some("-n");
                let rest = if no_nl { &args[1..] } else { args };
                let mut s = rest.join(" ");
                if !no_nl {
                    s.push('\n');
                }
                (s, 0, None)
            }
            "env" | "printenv" => {
                let mut s = String::new();
                for (k, v) in &self.env {
                    s.push_str(&format!("{k}={v}\n"));
                }
                (s, 0, None)
            }
            "export" => {
                for a in args {
                    if let Some((k, v)) = a.split_once('=') {
                        self.env.insert(k.to_string(), v.to_string());
                    }
                }
                (String::new(), 0, None)
            }
            "unset" => {
                for a in args {
                    self.env.remove(a);
                }
                (String::new(), 0, None)
            }
            "alias" => {
                if args.is_empty() {
                    let mut s = String::new();
                    for (k, v) in &self.aliases {
                        s.push_str(&format!("alias {k}='{v}'\n"));
                    }
                    (s, 0, None)
                } else {
                    for a in args {
                        if let Some((k, v)) = a.split_once('=') {
                            self.aliases.insert(k.to_string(), v.to_string());
                        }
                    }
                    (String::new(), 0, None)
                }
            }
            "history" => {
                let mut s = String::new();
                for (i, h) in self.history.iter().enumerate() {
                    s.push_str(&format!("{:>5}  {h}\n", i + 1));
                }
                (s, 0, None)
            }
            "which" => (self.cmd_which(args), 0, None),
            "cd" => {
                let target = args.first().map(String::as_str).unwrap_or("/root");
                let next = self.resolve_guest(target);
                let host = self.guest_to_host(&next);
                if host.is_dir() {
                    self.cwd = next;
                    (String::new(), 0, None)
                } else {
                    (format!("bash: cd: {target}: No such file or directory\n"), 1, None)
                }
            }
            "ls" => self.cmd_ls(args),
            "cat" => self.cmd_cat(args, stdin),
            "head" => self.cmd_head_tail(args, stdin, true),
            "tail" => self.cmd_head_tail(args, stdin, false),
            "wc" => self.cmd_wc(args, stdin),
            "grep" | "egrep" | "fgrep" => self.cmd_grep(args, stdin),
            "find" => self.cmd_find(args),
            "stat" => self.cmd_stat(args),
            "sort" => self.cmd_sort(args, stdin),
            "uniq" => self.cmd_uniq(args, stdin),
            "tr" => self.cmd_tr(args, stdin),
            "cut" => self.cmd_cut(args, stdin),
            "tee" => self.cmd_tee(args, stdin),
            "sha256sum" => self.cmd_sha256sum(args, stdin),
            "base64" => self.cmd_base64(args, stdin),
            "tar" => self.cmd_tar(args),
            "gzip" => self.cmd_gzip(args, false),
            "gunzip" => self.cmd_gzip(args, true),
            "mkdir" => {
                let mut err = String::new();
                let mut code = 0;
                for arg in args.iter().filter(|a| !a.starts_with('-')) {
                    let host = self.guest_to_host(&self.resolve_guest(arg));
                    if let Err(e) = fs::create_dir_all(&host) {
                        err.push_str(&format!("mkdir: {arg}: {e}\n"));
                        code = 1;
                    }
                }
                (err, code, None)
            }
            "touch" => {
                let mut err = String::new();
                let mut code = 0;
                for arg in args.iter().filter(|a| !a.starts_with('-')) {
                    let host = self.guest_to_host(&self.resolve_guest(arg));
                    if !host.exists() {
                        if let Some(p) = host.parent() {
                            let _ = fs::create_dir_all(p);
                        }
                        if let Err(e) = fs::write(&host, b"") {
                            err.push_str(&format!("touch: {arg}: {e}\n"));
                            code = 1;
                        }
                    }
                }
                (err, code, None)
            }
            "rmdir" => {
                let mut err = String::new();
                let mut code = 0;
                for arg in args.iter().filter(|a| !a.starts_with('-')) {
                    let host = self.link_host(arg);
                    if let Err(e) = fs::remove_dir(&host) {
                        err.push_str(&format!("rmdir: failed to remove '{arg}': {e}\n"));
                        code = 1;
                    }
                }
                (err, code, None)
            }
            "rm" => {
                let (out, code) = self.cmd_rm(args);
                (out, code, None)
            }
            "cp" | "mv" => {
                let (out, code) = self.cmd_transfer(cmd, args);
                (out, code, None)
            }
            "ln" => {
                let symbolic = args.iter().any(|a| a.starts_with('-') && a.contains('s'));
                let paths: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
                if paths.len() < 2 {
                    ("ln: missing file operand\n".into(), 1, None)
                } else {
                    let dst = self.link_host(paths[1]);
                    #[cfg(unix)]
                    let res = if symbolic {
                        let _ = fs::remove_file(&dst);
                        std::os::unix::fs::symlink(paths[0], &dst)
                    } else {
                        let src = self.guest_to_host(&self.resolve_guest(paths[0]));
                        fs::hard_link(&src, &dst)
                    };
                    #[cfg(not(unix))]
                    let res: std::io::Result<()> = Ok(());
                    match res {
                        Ok(()) => (String::new(), 0, None),
                        Err(e) => (format!("ln: {e}\n"), 1, None),
                    }
                }
            }
            "chmod" => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if args.len() < 2 {
                        return ("chmod: missing operand\n".into(), 1, None);
                    }
                    let mode_str = &args[0];
                    for target in &args[1..] {
                        let host = self.guest_to_host(&self.resolve_guest(target));
                        if let Ok(mode) = u32::from_str_radix(mode_str, 8) {
                            let _ = fs::set_permissions(&host, fs::Permissions::from_mode(mode));
                        } else if mode_str == "+x" {
                            if let Ok(meta) = fs::metadata(&host) {
                                let m = meta.permissions().mode() | 0o111;
                                let _ = fs::set_permissions(&host, fs::Permissions::from_mode(m));
                            }
                        }
                    }
                }
                (String::new(), 0, None)
            }
            "sleep" => {
                if let Some(secs) = args.first().and_then(|s| s.parse::<f64>().ok()).filter(|s| s.is_finite()) {
                    std::thread::sleep(std::time::Duration::from_secs_f64(secs.clamp(0.0, 30.0)));
                }
                (String::new(), 0, None)
            }
            other => {
                // RISC-V programs and scripts run in the Linux emulator.
                if let Some(bin_host) = self.find_in_path(other) {
                    let mut head = [0u8; 64];
                    let n = fs::File::open(&bin_host).and_then(|mut f| f.read(&mut head)).unwrap_or(0);
                    if is_rv64_elf(&head[..n]) || head[..n].starts_with(b"#!") {
                        let rel = bin_host.strip_prefix(self.rootfs.root()).unwrap_or(&bin_host);
                        let program = format!("/{}", rel.display());
                        let mut argv = vec![other.to_string()];
                        argv.extend(args.iter().cloned());
                        let env: Vec<String> = self.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
                        let cwd = self.cwd.clone();
                        let Some(input) = stdin else {
                            return (String::new(), 0, Some(AsyncJob::Guest { program, argv, cwd, env }));
                        };
                        let config = linux::Config {
                            rootfs: self.rootfs.root().to_path_buf(),
                            cwd: cwd.display().to_string(),
                            program,
                            argv,
                            env,
                        };
                        let limit = std::time::Duration::from_secs(60);
                        return match linux::run_captured(config, input.as_bytes().to_vec(), limit) {
                            Ok((res, out)) => {
                                (String::from_utf8_lossy(&out).into_owned(), res.exit_code, None)
                            }
                            Err(e) => (format!("{other}: {e:#}\n"), 126, None),
                        };
                    }
                }
                (format!("bash: {other}: command not found\n"), 127, None)
            }
        }
    }

    /// Remove `path`, never following a symlink in the last position.
    fn link_host(&self, arg: &str) -> PathBuf {
        let cwd = self.cwd.display().to_string();
        let arg = self.expand_home(arg);
        vfs::link_path(self.rootfs.root(), &cwd, &arg)
    }

    fn expand_home(&self, input: &str) -> String {
        let home = self.env.get("HOME").map(String::as_str).unwrap_or("/root");
        match input.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{home}{rest}"),
            _ => input.to_string(),
        }
    }

    fn cmd_rm(&self, args: &[String]) -> (String, i32) {
        let recursive = flag(args, "rR", "--recursive");
        let empty_dir = flag(args, "d", "--dir");
        let force = flag(args, "f", "--force");
        let mut err = String::new();
        for arg in operands(args) {
            let host = self.link_host(arg);
            let is_dir = fs::symlink_metadata(&host).is_ok_and(|m| m.is_dir());
            let res = if host == self.rootfs.root() || arg.ends_with("/.") || arg.ends_with("/..") || arg == "." || arg == ".." {
                Err(std::io::Error::other("refusing to remove this directory"))
            } else if is_dir && recursive {
                fs::remove_dir_all(&host)
            } else if is_dir && empty_dir {
                fs::remove_dir(&host)
            } else if is_dir {
                Err(std::io::Error::other("Is a directory"))
            } else {
                fs::remove_file(&host)
            };
            if let Err(e) = res {
                if !(force && e.kind() == std::io::ErrorKind::NotFound) {
                    err.push_str(&format!("rm: cannot remove '{arg}': {e}\n"));
                }
            }
        }
        let code = i32::from(!err.is_empty());
        (err, code)
    }

    /// `cp` and `mv`: several sources need a directory as the last operand.
    fn cmd_transfer(&self, cmd: &str, args: &[String]) -> (String, i32) {
        let paths: Vec<&String> = operands(args).collect();
        let Some((last, sources)) = paths.split_last().filter(|(_, s)| !s.is_empty()) else {
            return (format!("{cmd}: missing file operand\n"), 1);
        };
        let dir = self.guest_to_host(&self.resolve_guest(last));
        if sources.len() > 1 && !dir.is_dir() {
            return (format!("{cmd}: target '{last}' is not a directory\n"), 1);
        }
        let recursive = flag(args, "rRa", "--recursive");
        let no_clobber = flag(args, "n", "--no-clobber");
        let mut err = String::new();
        for source in sources {
            let src = self.link_host(source);
            let target = match src.file_name() {
                Some(name) if dir.is_dir() => dir.join(name),
                _ => dir.clone(),
            };
            let res = if no_clobber && fs::symlink_metadata(&target).is_ok() {
                Ok(())
            } else if src == target {
                Err(std::io::Error::other("source and destination are the same file"))
            } else if cmd == "mv" {
                fs::rename(&src, &target)
            } else if fs::symlink_metadata(&src).is_ok_and(|m| m.is_dir()) {
                if !recursive {
                    Err(std::io::Error::other("is a directory (use -r)"))
                } else if target.starts_with(&src) {
                    Err(std::io::Error::other("cannot copy a directory into itself"))
                } else {
                    copy_tree(&src, &target)
                }
            } else {
                copy_file(&self.guest_to_host(&self.resolve_guest(source)), &target)
            };
            if let Err(e) = res {
                err.push_str(&format!("{cmd}: {source}: {e}\n"));
            }
        }
        let code = i32::from(!err.is_empty());
        (err, code)
    }

    fn cmd_help(&self) -> String {
        "MobileTerm built-in shell. Install Alpine in Settings for apk.\n\
         \x1b[1;33mRemote & Net:\x1b[0m      \x1b[36mssh, ssh-keygen, curl, wget\x1b[0m\n\
         \x1b[1;33mSystem & Admin:\x1b[0m    \x1b[36msudo, df, du, free, uptime, ps, date, uname, id, whoami, hostname, rootfs-status\x1b[0m\n\
         \x1b[1;33mFiles & Text:\x1b[0m      \x1b[36mls, cd, pwd, cat, head, tail, wc, grep, find, stat, mkdir, touch, rm, cp, mv, ln, chmod\x1b[0m\n\
         \x1b[1;33mPipes & Archives:\x1b[0m  \x1b[36msort, uniq, tr, cut, tee, sha256sum, base64, tar, gzip, gunzip\x1b[0m\n\
         \x1b[1;33mShell:\x1b[0m             \x1b[36mbash, zsh, env, export, alias, history, which, clear, exit\x1b[0m  (supports |, >, >>, &&, ||, ;)\n"
            .into()
    }

    fn cmd_sudo(&mut self, args: &[String], stdin: Option<&str>) -> (String, i32, Option<AsyncJob>) {
        if args.is_empty() {
            return (
                "usage: sudo [-i | -s | -l | -v | -u user] <command> [args...]\n".into(),
                1,
                None,
            );
        }
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "-l" => {
                    return (
                        "Matching Defaults entries for root on alpine:\n    env_reset, secure_path=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\n\nUser root may run the following commands on debian-trixie:\n    (ALL : ALL) NOPASSWD: ALL\n"
                            .into(),
                        0,
                        None,
                    );
                }
                "-V" | "--version" => return ("Sudo version 1.9.16p2\n".into(), 0, None),
                "-v" | "-k" | "-K" => return (String::new(), 0, None),
                "-i" | "-s" => {
                    self.cwd = PathBuf::from("/root");
                    return (String::new(), 0, None);
                }
                "-u" | "-g" | "-C" | "-p" => i += 2,
                s if s.starts_with('-') => i += 1,
                _ => break,
            }
        }
        let rest = &args[i.min(args.len())..];
        let Some((sub, sub_args)) = rest.split_first() else {
            return (String::new(), 0, None);
        };
        self.dispatch_command(sub, sub_args, stdin)
    }

    fn cmd_subshell(&mut self, flavor: ShellFlavor, args: &[String]) -> (String, i32, Option<AsyncJob>) {
        if let Some(pos) = args.iter().position(|a| a == "-c") {
            if let Some(script) = args.get(pos + 1) {
                let (bytes, job) = self.execute_command_line(script);
                return (String::from_utf8_lossy(&bytes).into_owned(), self.last_status, job);
            }
        }
        self.flavor = flavor;
        match flavor {
            ShellFlavor::Bash => {
                self.env.insert("SHELL".into(), "/bin/bash".into());
                self.source_rc_file("/root/.bashrc");
            }
            ShellFlavor::Zsh => {
                self.env.insert("SHELL".into(), "/usr/bin/zsh".into());
                self.source_rc_file("/root/.zshrc");
            }
        }
        (String::new(), 0, None)
    }

    fn cmd_chsh(&mut self, args: &[String]) -> (String, i32, Option<AsyncJob>) {
        if args.iter().any(|a| a == "-l" || a == "--list-shells") {
            let list = self.rootfs.available_shells().join("\n");
            return (format!("{list}\n"), 0, None);
        }
        let target = args
            .windows(2)
            .find(|w| w[0] == "-s" || w[0] == "--shell")
            .map(|w| w[1].as_str())
            .or_else(|| args.first().filter(|a| !a.starts_with('-')).map(String::as_str));
        let Some(shell_path) = target else {
            return (
                format!(
                    "Current default shell: {}\nUsage: chsh -s <shell> | chsh -l\n",
                    self.rootfs.default_shell()
                ),
                0,
                None,
            );
        };
        match self.rootfs.set_default_shell(shell_path) {
            Ok(()) => {
                self.env.insert("SHELL".into(), shell_path.to_string());
                if shell_path.ends_with("zsh") {
                    self.flavor = ShellFlavor::Zsh;
                    self.source_rc_file("/root/.zshrc");
                } else if shell_path.ends_with("bash") || shell_path.ends_with("sh") {
                    self.flavor = ShellFlavor::Bash;
                    self.source_rc_file("/root/.bashrc");
                }
                (format!("Default shell changed to {shell_path}\n"), 0, None)
            }
            Err(e) => (format!("chsh: {e}\n"), 1, None),
        }
    }

    fn cmd_df(&self, args: &[String]) -> String {
        let human = flag(args, "h", "--human-readable");
        let show_type = args.iter().any(|a| a.starts_with('-') && a.contains('T'));
        let target = args
            .iter()
            .find(|a| !a.starts_with('-'))
            .map(|p| self.guest_to_host(&self.resolve_guest(p)))
            .unwrap_or_else(|| self.rootfs.root().to_path_buf());

        let (total, avail) = statvfs_bytes(&target).unwrap_or((0, 0));
        let used = total.saturating_sub(avail);
        let pct = if total > 0 {
            ((used as f64 / total as f64) * 100.0).round() as u64
        } else {
            0
        };

        let fmt = |bytes: u64| -> String {
            if human {
                human_bytes(bytes)
            } else {
                format!("{}", bytes / 1024)
            }
        };

        if show_type {
            format!(
                "{:<16} {:<8} {:>10} {:>10} {:>10} {:>4} {}\n{:<16} {:<8} {:>10} {:>10} {:>10} {:>3}% {}\n",
                "Filesystem",
                "Type",
                if human { "Size" } else { "1K-blocks" },
                "Used",
                "Avail",
                "Use%",
                "Mounted on",
                "/dev/rootfs",
                "apfs/ext4",
                fmt(total),
                fmt(used),
                fmt(avail),
                pct,
                "/"
            )
        } else {
            format!(
                "{:<16} {:>10} {:>10} {:>10} {:>4} {}\n{:<16} {:>10} {:>10} {:>10} {:>3}% {}\n",
                "Filesystem",
                if human { "Size" } else { "1K-blocks" },
                "Used",
                "Avail",
                "Use%",
                "Mounted on",
                "/dev/rootfs",
                fmt(total),
                fmt(used),
                fmt(avail),
                pct,
                "/"
            )
        }
    }

    fn cmd_du(&self, args: &[String]) -> String {
        let human = args.iter().any(|a| a.starts_with('-') && a.contains('h'));
        let targets: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
        let list: Vec<String> = if targets.is_empty() {
            vec![".".into()]
        } else {
            targets.into_iter().cloned().collect()
        };
        let mut out = String::new();
        for t in list {
            let host = self.guest_to_host(&self.resolve_guest(&t));
            let bytes = path_bytes(&host);
            let sz = if human {
                human_bytes(bytes)
            } else {
                format!("{}", (bytes + 1023) / 1024)
            };
            out.push_str(&format!("{sz}\t{t}\n"));
        }
        out
    }

    fn cmd_free(&self, args: &[String]) -> String {
        let human = args.iter().any(|a| a.starts_with('-') && a.contains('h'));
        let total = system_ram_bytes().unwrap_or(4 * 1024 * 1024 * 1024);
        let used = total / 3;
        let avail = total.saturating_sub(used);
        if human {
            format!(
                "               total        used        free   available\n\
                 Mem:      {:>10}  {:>10}  {:>10}  {:>10}\n\
                 Swap:            0 B         0 B         0 B\n",
                human_bytes(total),
                human_bytes(used),
                human_bytes(avail),
                human_bytes(avail),
            )
        } else {
            format!(
                "               total        used        free   available\n\
                 Mem:      {:>10}  {:>10}  {:>10}  {:>10}\n\
                 Swap:              0           0           0\n",
                total / 1024,
                used / 1024,
                avail / 1024,
                avail / 1024,
            )
        }
    }

    fn cmd_uptime(&self) -> String {
        let secs = self.started_at.elapsed().as_secs();
        let mins = secs / 60;
        let hrs = mins / 60;
        format!(
            " {} up {:02}:{:02},  1 user,  load average: 0.12, 0.08, 0.05\n",
            Local::now().format("%H:%M:%S"),
            hrs,
            mins % 60
        )
    }

    fn cmd_which(&self, args: &[String]) -> String {
        const BUILTINS: &[&str] = &[
            "sudo", "ssh", "ssh-keygen", "df", "du",
            "free", "uptime", "date", "ps", "uname", "id", "whoami", "hostname", "ls", "cd",
            "pwd", "cat", "head", "tail", "wc", "grep", "find", "stat", "mkdir", "touch", "rm",
            "cp", "mv", "ln", "chmod", "sort", "uniq", "tr", "cut", "tee", "sha256sum", "base64",
            "tar", "gzip", "gunzip", "curl", "wget", "bash", "zsh", "sh", "echo", "env",
        ];
        let mut out = String::new();
        for a in args {
            if BUILTINS.contains(&a.as_str()) {
                out.push_str(&format!("/usr/bin/{a}\n"));
            } else if let Some(p) = self.find_in_path(a) {
                let rel = p.strip_prefix(self.rootfs.root()).unwrap_or(&p);
                out.push_str(&format!("/{}\n", rel.display()));
            }
        }
        out
    }

    fn cmd_ls(&self, args: &[String]) -> (String, i32, Option<AsyncJob>) {
        let show_all = flag(args, "aA", "--all");
        let long = flag(args, "l", "--format=long");
        let human = flag(args, "h", "--human-readable");
        let target = args.iter().find(|a| !a.starts_with('-')).map(String::as_str);
        let guest = target
            .map(|t| self.resolve_guest(t))
            .unwrap_or_else(|| self.cwd.clone());
        let host = self.guest_to_host(&guest);

        if host.is_file() {
            let name = guest
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| guest.display().to_string());
            if long {
                let sz = fs::metadata(&host).map(|m| m.len()).unwrap_or(0);
                return (format!("-rw-r--r-- 1 root root {:>8} {name}\n", sz), 0, None);
            }
            return (format!("{name}\n"), 0, None);
        }

        match fs::read_dir(&host) {
            Ok(entries) => {
                let mut items: Vec<(String, fs::Metadata)> = entries
                    .flatten()
                    .filter_map(|e| {
                        let name = e.file_name().into_string().ok()?;
                        if !show_all && name.starts_with('.') {
                            return None;
                        }
                        let meta = fs::symlink_metadata(e.path()).ok()?;
                        Some((name, meta))
                    })
                    .collect();
                items.sort_by(|a, b| a.0.cmp(&b.0));

                let mut text = String::new();
                for (name, meta) in items {
                    let mode = meta.permissions().mode();
                    let (kind, color, suffix) = if meta.is_dir() {
                        ('d', "01;34", "/")
                    } else if meta.is_symlink() {
                        ('l', "01;36", "")
                    } else if mode & 0o111 != 0 {
                        ('-', "01;32", "*")
                    } else {
                        ('-', "", "")
                    };
                    let shown = if color.is_empty() {
                        name
                    } else {
                        format!("\x1b[{color}m{name}\x1b[0m{suffix}")
                    };
                    if long {
                        let bits: String = (0..9)
                            .map(|i| if mode & (0o400 >> i) != 0 { b"rwxrwxrwx"[i] as char } else { '-' })
                            .collect();
                        let size = if human { human_bytes(meta.len()) } else { meta.len().to_string() };
                        text.push_str(&format!("{kind}{bits} 1 root root {size:>8} {shown}\n"));
                    } else {
                        text.push_str(&format!("{shown}  "));
                    }
                }
                if !long && !text.is_empty() {
                    text.push('\n');
                }
                (text, 0, None)
            }
            Err(e) => (format!("ls: cannot access '{}': {e}\n", guest.display()), 2, None),
        }
    }

    fn cmd_cat(&self, args: &[String], stdin: Option<&str>) -> (String, i32, Option<AsyncJob>) {
        let files: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
        if files.is_empty() {
            return (stdin.unwrap_or("").to_string(), 0, None);
        }
        let mut out = String::new();
        let mut code = 0;
        for arg in files {
            let host = self.guest_to_host(&self.resolve_guest(arg));
            match fs::read_to_string(&host) {
                Ok(s) => out.push_str(&s),
                Err(e) => {
                    out.push_str(&format!("cat: {arg}: {e}\n"));
                    code = 1;
                }
            }
        }
        (out, code, None)
    }

    fn cmd_head_tail(
        &self,
        args: &[String],
        stdin: Option<&str>,
        is_head: bool,
    ) -> (String, i32, Option<AsyncJob>) {
        let mut count = 10usize;
        let mut files = Vec::new();
        let mut i = 0;
        while i < args.len() {
            if args[i] == "-n" {
                i += 1;
                if let Some(n) = args.get(i).and_then(|s| s.parse::<usize>().ok()) {
                    count = n;
                }
            } else if let Some(n) = args[i].strip_prefix('-').and_then(|s| s.parse::<usize>().ok()) {
                count = n;
            } else {
                files.push(args[i].clone());
            }
            i += 1;
        }
        let input = if let Some(f) = files.first() {
            let host = self.guest_to_host(&self.resolve_guest(f));
            match fs::read_to_string(&host) {
                Ok(s) => s,
                Err(e) => return (format!("{}: {f}: {e}\n", if is_head { "head" } else { "tail" }), 1, None),
            }
        } else {
            stdin.unwrap_or("").to_string()
        };
        let lines: Vec<&str> = input.lines().collect();
        let slice = if is_head {
            &lines[..count.min(lines.len())]
        } else {
            &lines[lines.len().saturating_sub(count)..]
        };
        let mut out = slice.join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        (out, 0, None)
    }

    fn cmd_wc(&self, args: &[String], stdin: Option<&str>) -> (String, i32, Option<AsyncJob>) {
        let only_l = args.iter().any(|a| a == "-l");
        let only_w = args.iter().any(|a| a == "-w");
        let only_c = args.iter().any(|a| a == "-c");
        let files: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
        let (content, label) = if let Some(f) = files.first() {
            let host = self.guest_to_host(&self.resolve_guest(f));
            match fs::read_to_string(&host) {
                Ok(s) => (s, format!(" {f}")),
                Err(e) => return (format!("wc: {f}: {e}\n"), 1, None),
            }
        } else {
            (stdin.unwrap_or("").to_string(), String::new())
        };
        let l = content.lines().count();
        let w = content.split_whitespace().count();
        let c = content.len();
        let out = if only_l {
            format!("{l}{label}\n")
        } else if only_w {
            format!("{w}{label}\n")
        } else if only_c {
            format!("{c}{label}\n")
        } else {
            format!("{l:>7} {w:>7} {c:>7}{label}\n")
        };
        (out, 0, None)
    }

    fn cmd_grep(&self, args: &[String], stdin: Option<&str>) -> (String, i32, Option<AsyncJob>) {
        let ignore_case = flag(args, "i", "--ignore-case");
        let invert = flag(args, "v", "--invert-match");
        let line_num = flag(args, "n", "--line-number");
        let color = args.iter().any(|a| a == "--color" || a == "--color=auto" || a == "--color=always");
        let pos: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
        let Some((pat, files)) = pos.split_first() else {
            return ("usage: grep [-inv] PATTERN [FILE...]\n".into(), 2, None);
        };
        let needle = if ignore_case {
            pat.to_ascii_lowercase()
        } else {
            (*pat).clone()
        };
        let mut out = String::new();
        let mut matched_any = false;
        let mut scan = |label: Option<&str>, text: &str| {
            for (i, line) in text.lines().enumerate() {
                let hay = if ignore_case {
                    line.to_ascii_lowercase()
                } else {
                    line.to_string()
                };
                let hit = hay.contains(&needle) ^ invert;
                if hit {
                    matched_any = true;
                    if let Some(lbl) = label {
                        out.push_str(&format!("\x1b[35m{lbl}\x1b[0m:"));
                    }
                    if line_num {
                        out.push_str(&format!("\x1b[32m{}\x1b[0m:", i + 1));
                    }
                    // Byte offsets match between `line` and its ASCII-lowercased copy.
                    let mut shown = 0;
                    if color && !invert && !needle.is_empty() {
                        for (at, found) in hay.match_indices(&needle) {
                            let end = at + found.len();
                            out.push_str(&line[shown..at]);
                            out.push_str(&format!("\x1b[01;31m{}\x1b[0m", &line[at..end]));
                            shown = end;
                        }
                    }
                    out.push_str(&line[shown..]);
                    out.push('\n');
                }
            }
        };

        if files.is_empty() {
            scan(None, stdin.unwrap_or(""));
        } else {
            let multi = files.len() > 1;
            for f in files {
                let host = self.guest_to_host(&self.resolve_guest(f));
                if let Ok(s) = fs::read_to_string(&host) {
                    scan(multi.then_some(f.as_str()), &s);
                }
            }
        }
        (out, if matched_any { 0 } else { 1 }, None)
    }

    fn cmd_find(&self, args: &[String]) -> (String, i32, Option<AsyncJob>) {
        let start = args
            .first()
            .filter(|a| !a.starts_with('-'))
            .map(String::as_str)
            .unwrap_or(".");
        let name_pat = args
            .windows(2)
            .find(|w| w[0] == "-name")
            .map(|w| w[1].as_str());
        let guest_start = self.resolve_guest(start);
        let host_start = self.guest_to_host(&guest_start);
        let mut out = String::new();
        walk_find(&host_start, &guest_start, name_pat, &mut out, 0);
        (out, 0, None)
    }

    fn cmd_stat(&self, args: &[String]) -> (String, i32, Option<AsyncJob>) {
        let mut out = String::new();
        let mut code = 0;
        for a in args.iter().filter(|a| !a.starts_with('-')) {
            let host = self.guest_to_host(&self.resolve_guest(a));
            match fs::symlink_metadata(&host) {
                Ok(m) => {
                    let kind = if m.is_dir() {
                        "directory"
                    } else if m.is_symlink() {
                        "symbolic link"
                    } else {
                        "regular file"
                    };
                    out.push_str(&format!("  File: {a}\n  Size: {}\tType: {kind}\n", m.len()));
                }
                Err(e) => {
                    out.push_str(&format!("stat: cannot stat '{a}': {e}\n"));
                    code = 1;
                }
            }
        }
        (out, code, None)
    }

    fn cmd_sort(&self, args: &[String], stdin: Option<&str>) -> (String, i32, Option<AsyncJob>) {
        let reverse = args.iter().any(|a| a == "-r");
        let unique = args.iter().any(|a| a == "-u");
        let input = self.read_file_or_stdin(args, stdin);
        let mut lines: Vec<&str> = input.lines().collect();
        lines.sort();
        if reverse {
            lines.reverse();
        }
        if unique {
            lines.dedup();
        }
        let mut out = lines.join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        (out, 0, None)
    }

    fn cmd_uniq(&self, args: &[String], stdin: Option<&str>) -> (String, i32, Option<AsyncJob>) {
        let input = self.read_file_or_stdin(args, stdin);
        let mut out = String::new();
        let mut prev: Option<&str> = None;
        for line in input.lines() {
            if prev != Some(line) {
                out.push_str(line);
                out.push('\n');
                prev = Some(line);
            }
        }
        (out, 0, None)
    }

    fn cmd_tr(&self, args: &[String], stdin: Option<&str>) -> (String, i32, Option<AsyncJob>) {
        let input = stdin.unwrap_or("");
        if args.len() >= 2 && args[0] == "-d" {
            let del = &args[1];
            let res: String = input.chars().filter(|c| !del.contains(*c)).collect();
            return (res, 0, None);
        }
        if args.len() >= 2 {
            let from: Vec<char> = args[0].chars().collect();
            let to: Vec<char> = args[1].chars().collect();
            let res: String = input
                .chars()
                .map(|c| {
                    from.iter()
                        .position(|&fc| fc == c)
                        .and_then(|i| to.get(i).or_else(|| to.last()).copied())
                        .unwrap_or(c)
                })
                .collect();
            return (res, 0, None);
        }
        (input.to_string(), 0, None)
    }

    fn cmd_cut(&self, args: &[String], stdin: Option<&str>) -> (String, i32, Option<AsyncJob>) {
        let mut delim = '\t';
        let mut field = 1usize;
        for (i, a) in args.iter().enumerate() {
            if a == "-d" {
                if let Some(d) = args.get(i + 1).and_then(|s| s.chars().next()) {
                    delim = d;
                }
            } else if let Some(d) = a.strip_prefix("-d").and_then(|s| s.chars().next()) {
                delim = d;
            } else if a == "-f" {
                if let Some(f) = args.get(i + 1).and_then(|s| s.parse::<usize>().ok()) {
                    field = f.max(1);
                }
            } else if let Some(f) = a.strip_prefix("-f").and_then(|s| s.parse::<usize>().ok()) {
                field = f.max(1);
            }
        }
        let input = stdin.unwrap_or("");
        let mut out = String::new();
        for line in input.lines() {
            if let Some(col) = line.split(delim).nth(field - 1) {
                out.push_str(col);
            }
            out.push('\n');
        }
        (out, 0, None)
    }

    fn cmd_tee(&self, args: &[String], stdin: Option<&str>) -> (String, i32, Option<AsyncJob>) {
        let append = args.iter().any(|a| a == "-a");
        let input = stdin.unwrap_or("");
        for f in args.iter().filter(|a| !a.starts_with('-')) {
            let host = self.guest_to_host(&self.resolve_guest(f));
            if append {
                let _ = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&host)
                    .and_then(|mut file| file.write_all(input.as_bytes()));
            } else {
                let _ = fs::write(&host, input.as_bytes());
            }
        }
        (input.to_string(), 0, None)
    }

    fn cmd_sha256sum(&self, args: &[String], stdin: Option<&str>) -> (String, i32, Option<AsyncJob>) {
        let files: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
        if files.is_empty() {
            let digest = Sha256::digest(stdin.unwrap_or("").as_bytes());
            return (format!("{:x}  -\n", digest), 0, None);
        }
        let mut out = String::new();
        for f in files {
            let host = self.guest_to_host(&self.resolve_guest(f));
            match fs::read(&host) {
                Ok(bytes) => {
                    let digest = Sha256::digest(&bytes);
                    out.push_str(&format!("{:x}  {f}\n", digest));
                }
                Err(e) => out.push_str(&format!("sha256sum: {f}: {e}\n")),
            }
        }
        (out, 0, None)
    }

    fn cmd_base64(&self, args: &[String], stdin: Option<&str>) -> (String, i32, Option<AsyncJob>) {
        let decode = args.iter().any(|a| a == "-d" || a == "--decode");
        let input = self.read_file_or_stdin(args, stdin);
        if decode {
            let clean: String = input.chars().filter(|c| !c.is_whitespace()).collect();
            match base64::engine::general_purpose::STANDARD.decode(&clean) {
                Ok(b) => (String::from_utf8_lossy(&b).into_owned(), 0, None),
                Err(e) => (format!("base64: {e}\n"), 1, None),
            }
        } else {
            let encoded = base64::engine::general_purpose::STANDARD.encode(input.as_bytes());
            (format!("{encoded}\n"), 0, None)
        }
    }

    fn cmd_tar(&self, args: &[String]) -> (String, i32, Option<AsyncJob>) {
        let flags = args.first().map(String::as_str).unwrap_or("");
        let extract = flags.contains('x');
        let list = flags.contains('t');
        let gzip = flags.contains('z');
        let xz = flags.contains('J');
        let file_arg = args.get(1);
        let Some(file_arg) = file_arg else {
            return ("usage: tar -[xt][zJ]f archive.tar[.gz|.xz]\n".into(), 1, None);
        };
        let host = self.guest_to_host(&self.resolve_guest(file_arg));
        let Ok(file) = fs::File::open(&host) else {
            return (format!("tar: {file_arg}: Cannot open\n"), 2, None);
        };
        let reader: Box<dyn Read> = if gzip || file_arg.ends_with(".gz") || file_arg.ends_with(".tgz") {
            Box::new(GzDecoder::new(file))
        } else if xz || file_arg.ends_with(".xz") {
            Box::new(xz2::read::XzDecoder::new(file))
        } else {
            Box::new(file)
        };
        let mut archive = Archive::new(reader);
        let dest = self.cwd.display().to_string();
        let mut out = String::new();
        let Ok(entries) = archive.entries() else {
            return ("tar: invalid archive\n".into(), 2, None);
        };
        for entry in entries.flatten() {
            let mut entry = entry;
            let Ok(path) = entry.path() else { continue };
            let rel = path.into_owned();
            if list {
                out.push_str(&format!("{}\n", rel.display()));
            } else if extract {
                let name = rel.to_string_lossy();
                if let Err(e) = crate::archive::extract_entry(&mut entry, self.rootfs.root(), &format!("{dest}/{name}")) {
                    out.push_str(&format!("tar: {name}: {e}\n"));
                }
            }
        }
        (out, 0, None)
    }

    fn cmd_gzip(&self, args: &[String], decompress: bool) -> (String, i32, Option<AsyncJob>) {
        let Some(f) = args.iter().find(|a| !a.starts_with('-')) else {
            return ("usage: gzip/gunzip <file>\n".into(), 1, None);
        };
        let host = self.guest_to_host(&self.resolve_guest(f));
        let name = if decompress { "gunzip" } else { "gzip" };
        let fail = |e: String| (format!("{name}: {f}: {e}\n"), 1, None);
        let data = match fs::read(&host) {
            Ok(d) => d,
            Err(e) => return fail(e.to_string()),
        };
        let out_path = if decompress {
            match host.to_string_lossy().strip_suffix(".gz") {
                Some(base) => PathBuf::from(base),
                None => return fail("unknown suffix".into()),
            }
        } else {
            PathBuf::from(format!("{}.gz", host.display()))
        };
        let result = if decompress {
            let mut plain = Vec::new();
            GzDecoder::new(&data[..]).read_to_end(&mut plain).map(|_| plain)
        } else {
            let mut enc = GzEncoder::new(Vec::new(), Compression::default());
            enc.write_all(&data).and_then(|()| enc.finish())
        };
        let written = result.and_then(|bytes| {
            let mut out = OpenOptions::new().write(true).create_new(true).open(&out_path)?;
            out.write_all(&bytes).and_then(|()| out.sync_all()).inspect_err(|_| {
                let _ = fs::remove_file(&out_path);
            })
        });
        match written.and_then(|()| fs::remove_file(&host)) {
            Ok(()) => (String::new(), 0, None),
            Err(e) => fail(e.to_string()),
        }
    }

    fn read_file_or_stdin(&self, args: &[String], stdin: Option<&str>) -> String {
        if let Some(f) = args.iter().find(|a| !a.starts_with('-')) {
            let host = self.guest_to_host(&self.resolve_guest(f));
            fs::read_to_string(&host).unwrap_or_default()
        } else {
            stdin.unwrap_or("").to_string()
        }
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

    pub fn resolve_guest(&self, input: &str) -> PathBuf {
        let raw = if input.starts_with('/') {
            PathBuf::from(input)
        } else if input == "~" {
            PathBuf::from(self.env.get("HOME").map(String::as_str).unwrap_or("/root"))
        } else if let Some(rest) = input.strip_prefix("~/") {
            PathBuf::from(self.env.get("HOME").map(String::as_str).unwrap_or("/root")).join(rest)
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

    pub fn guest_to_host(&self, guest: &Path) -> PathBuf {
        vfs::host_path(self.rootfs.root(), "/", &guest.to_string_lossy())
    }
}

/// Async `curl` implementation for downloading URLs to stdout or `-o <file>`.
pub async fn run_curl<F>(rootfs: &RootfsManager, cwd: &Path, args: &[String], mut emit: F) -> i32
where
    F: FnMut(&str) + Send,
{
    let mut url: Option<String> = None;
    let mut out_file: Option<String> = None;
    let mut head_only = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" | "--output" => {
                i += 1;
                out_file = args.get(i).cloned();
            }
            "-I" | "--head" => head_only = true,
            "-s" | "-S" | "-L" | "-f" | "-k" | "-fsSL" | "-sSL" | "-sL" => {}
            s if !s.starts_with('-') && url.is_none() => url = Some(s.to_string()),
            _ => {}
        }
        i += 1;
    }
    let Some(url) = url else {
        emit("usage: curl [-I] [-L] [-o file] <url>\r\n");
        return 2;
    };
    let client = match reqwest::Client::builder()
        .user_agent("curl/8.12.1 MobileTerm")
        .timeout(std::time::Duration::from_secs(45))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            emit(&format!("curl: {e}\r\n"));
            return 1;
        }
    };
    let req = if head_only { client.head(&url) } else { client.get(&url) };
    match req.send().await {
        Ok(resp) => {
            if head_only {
                emit(&format!("HTTP/1.1 {}\r\n", resp.status()));
                for (k, v) in resp.headers() {
                    emit(&format!("{k}: {}\r\n", v.to_str().unwrap_or("")));
                }
                return 0;
            }
            match resp.bytes().await {
                Ok(bytes) => {
                    if let Some(f) = out_file {
                        let guest = if f.starts_with('/') { PathBuf::from(&f) } else { cwd.join(&f) };
                        let host = vfs::host_path(rootfs.root(), "/", &guest.to_string_lossy());
                        match fs::write(&host, &bytes) {
                            Ok(()) => emit(&format!("Saved {} to {f}\r\n", human_bytes(bytes.len() as u64))),
                            Err(e) => {
                                emit(&format!("curl: {f}: {e}\r\n"));
                                return 23;
                            }
                        }
                    } else {
                        emit(&to_crlf(&String::from_utf8_lossy(&bytes)));
                        if !bytes.ends_with(b"\n") {
                            emit("\r\n");
                        }
                    }
                }
                Err(e) => {
                    emit(&format!("curl: {e}\r\n"));
                    return 56;
                }
            }
        }
        Err(e) => {
            emit(&format!("curl: {e}\r\n"));
            return 7;
        }
    }
    0
}

/// Async `wget` implementation for downloading files into the current directory or `-O <file>`.
pub async fn run_wget<F>(rootfs: &RootfsManager, cwd: &Path, args: &[String], mut emit: F) -> i32
where
    F: FnMut(&str) + Send,
{
    let mut url: Option<String> = None;
    let mut out_file: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-O" => {
                i += 1;
                out_file = args.get(i).cloned();
            }
            s if !s.starts_with('-') && url.is_none() => url = Some(s.to_string()),
            _ => {}
        }
        i += 1;
    }
    let Some(url) = url else {
        emit("usage: wget [-O file] <url>\r\n");
        return 2;
    };
    let default_name = url
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("index.html")
        .to_string();
    let target_name = out_file.unwrap_or(default_name);
    emit(&format!("Connecting to {url}...\r\n"));
    let mut curl_args = vec!["-o".into(), target_name, url];
    if curl_args[1] == "-" {
        curl_args.drain(0..2);
    }
    run_curl(rootfs, cwd, &curl_args, emit).await
}

/// Is one of the `short` letters set in a `-abc` cluster, or `long` given?
fn flag(args: &[String], short: &str, long: &str) -> bool {
    args.iter().take_while(|a| *a != "--").any(|a| {
        a == long
            || a.strip_prefix('-')
                .is_some_and(|f| !f.starts_with('-') && f.chars().any(|c| short.contains(c)))
    })
}

/// Arguments that are not options; everything after `--` counts.
fn operands(args: &[String]) -> impl Iterator<Item = &String> {
    let mut all = false;
    args.iter().filter(move |a| {
        if !all && *a == "--" {
            all = true;
            return false;
        }
        all || !a.starts_with('-') || *a == "-"
    })
}

fn copy_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if fs::symlink_metadata(to).is_ok_and(|m| m.is_symlink()) {
        return Err(std::io::Error::other("destination is a symlink"));
    }
    fs::copy(from, to).map(drop)
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&source, &target)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&source)?, &target)?;
        } else {
            copy_file(&source, &target)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ChainOp {
    Seq,
    And,
    Or,
}

/// Split on the given unquoted, unescaped operators.
fn split_chain(line: &str) -> Vec<(ChainOp, String)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut op = ChainOp::Seq;
    let mut quote: Option<char> = None;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        let next = match (quote, ch) {
            (_, '\\') if quote != Some('\'') => {
                cur.push(ch);
                cur.extend(chars.next());
                continue;
            }
            (Some(q), _) => {
                if ch == q {
                    quote = None;
                }
                None
            }
            (None, '\'' | '"') => {
                quote = Some(ch);
                None
            }
            (None, ';') => Some(ChainOp::Seq),
            (None, '&') if chars.next_if_eq(&'&').is_some() => Some(ChainOp::And),
            (None, '|') if chars.next_if_eq(&'|').is_some() => Some(ChainOp::Or),
            _ => None,
        };
        match next {
            Some(next) => {
                out.push((op, std::mem::take(&mut cur)));
                op = next;
            }
            None => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() {
        out.push((op, cur));
    }
    out
}

fn split_pipes(seg: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = seg.chars();
    while let Some(ch) = chars.next() {
        match quote {
            _ if ch == '\\' && quote != Some('\'') => {
                cur.push(ch);
                cur.extend(chars.next());
                continue;
            }
            Some(q) if ch == q => quote = None,
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch == '|' => {
                out.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(ch);
    }
    out.push(cur);
    out
}

fn walk_find(host: &Path, guest: &Path, name_pat: Option<&str>, out: &mut String, depth: usize) {
    if depth > 12 {
        return;
    }
    let matches = match name_pat {
        None => true,
        Some(pat) => guest
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| glob_match(pat, n)),
    };
    if matches {
        out.push_str(&format!("{}\n", guest.display()));
    }
    if let Ok(entries) = fs::read_dir(host) {
        for e in entries.flatten() {
            let Ok(name) = e.file_name().into_string() else { continue };
            walk_find(&e.path(), &guest.join(&name), name_pat, out, depth + 1);
        }
    }
}

fn glob_match(pat: &str, text: &str) -> bool {
    if pat == "*" {
        return true;
    }
    if let Some(sub) = pat.strip_prefix('*').and_then(|s| s.strip_suffix('*')) {
        return text.contains(sub);
    }
    if let Some(suf) = pat.strip_prefix('*') {
        return text.ends_with(suf);
    }
    if let Some(pre) = pat.strip_suffix('*') {
        return text.starts_with(pre);
    }
    pat == text
}

fn path_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else { return 0 };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(path) else { return 0 };
    entries.flatten().map(|e| path_bytes(&e.path())).sum()
}

fn statvfs_bytes(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        let c_path = CString::new(path.to_string_lossy().as_ref()).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut st) };
        if rc == 0 {
            let frsize = if st.f_frsize > 0 { st.f_frsize as u64 } else { st.f_bsize as u64 };
            let total = (st.f_blocks as u64).saturating_mul(frsize);
            let avail = (st.f_bavail as u64).saturating_mul(frsize);
            return Some((total, avail));
        }
    }
    None
}

fn system_ram_bytes() -> Option<u64> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let mut mem: u64 = 0;
        let mut len = std::mem::size_of::<u64>();
        let mut mib = [libc::CTL_HW, libc::HW_MEMSIZE];
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                2,
                &mut mem as *mut u64 as *mut libc::c_void,
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 && mem > 0 {
            return Some(mem);
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(info) = fs::read_to_string("/proc/meminfo") {
            if let Some(line) = info.lines().find(|l| l.starts_with("MemTotal:")) {
                if let Some(kb) = line.split_whitespace().nth(1).and_then(|s| s.parse::<u64>().ok()) {
                    return Some(kb * 1024);
                }
            }
        }
    }
    None
}

fn unquote(s: &str) -> String {
    if (s.starts_with('\'') && s.ends_with('\'')) || (s.starts_with('"') && s.ends_with('"')) {
        if s.len() >= 2 {
            return s[1..s.len() - 1].to_string();
        }
    }
    s.to_string()
}

fn to_crlf(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    let mut prev_cr = false;
    for ch in s.chars() {
        if ch == '\n' && !prev_cr {
            out.push('\r');
        }
        out.push(ch);
        prev_cr = ch == '\r';
    }
    out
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

fn render_bash_ps1(ps1: &str, user: &str, host: &str, cwd_tilde: &str, basename: &str) -> String {
    let cleaned = ps1.replace("${debian_chroot:+($debian_chroot)}", "");
    let mut out = String::with_capacity(cleaned.len() + 16);
    let chars: Vec<char> = cleaned.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            match chars[i + 1] {
                '[' | ']' => {
                    i += 2;
                    continue;
                }
                'e' => {
                    out.push('\x1b');
                    i += 2;
                    continue;
                }
                'a' => {
                    out.push('\x07');
                    i += 2;
                    continue;
                }
                '0' if i + 3 < chars.len() && chars[i + 2] == '3' && chars[i + 3] == '3' => {
                    out.push('\x1b');
                    i += 4;
                    continue;
                }
                '0' if i + 3 < chars.len() && chars[i + 2] == '0' && chars[i + 3] == '7' => {
                    out.push('\x07');
                    i += 4;
                    continue;
                }
                'u' => out.push_str(user),
                'h' => out.push_str(host.split('.').next().unwrap_or(host)),
                'H' => out.push_str(host),
                'w' => out.push_str(cwd_tilde),
                'W' => out.push_str(basename),
                '$' => out.push(if user == "root" { '#' } else { '$' }),
                'n' => out.push_str("\r\n"),
                't' => out.push_str(&Local::now().format("%H:%M:%S").to_string()),
                '\\' => out.push('\\'),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            i += 2;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// `%`-escapes of a zsh prompt. Anything the starter shell cannot evaluate is
/// left out rather than printed literally.
fn render_zsh_prompt(prompt: &str, user: &str, host: &str, cwd_tilde: &str, cwd_full: &str) -> String {
    let chars: Vec<char> = prompt.chars().collect();
    let mut out = String::with_capacity(prompt.len() + 16);
    let mut i = 0;
    // Index just past the `close` that balances an `open` already consumed.
    let matching = |from: usize, open: char, close: char| {
        let mut depth = 1;
        for (j, &c) in chars.iter().enumerate().skip(from) {
            depth += i32::from(c == open) - i32::from(c == close);
            if depth == 0 {
                return j + 1;
            }
        }
        chars.len()
    };
    while i < chars.len() {
        let c = chars[i];
        if c == '$' {
            match chars.get(i + 1) {
                Some('(') => i = matching(i + 2, '(', ')'),
                Some('{') => i = matching(i + 2, '{', '}'),
                Some('\'') => i += 2,
                Some(n) if n.is_ascii_alphabetic() || *n == '_' => {
                    i += 1;
                    while chars.get(i).is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '[' || *c == ']') {
                        i += 1;
                    }
                }
                _ => {
                    out.push('$');
                    i += 1;
                }
            }
            continue;
        }
        if c != '%' || i + 1 >= chars.len() {
            out.push(c);
            i += 1;
            continue;
        }
        i += 1;
        let digits = chars[i..].iter().take_while(|c| c.is_ascii_digit()).count();
        let count: usize = chars[i..i + digits].iter().collect::<String>().parse().unwrap_or(0);
        i += digits;
        let Some(&code) = chars.get(i) else { break };
        i += 1;
        let tail = |path: &str, n: usize| {
            let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
            if n == 0 || parts.len() <= n { path.to_string() } else { parts[parts.len() - n..].join("/") }
        };
        match code {
            'n' => out.push_str(user),
            'm' => out.push_str(host.split('.').next().unwrap_or(host)),
            'M' => out.push_str(host),
            '~' => out.push_str(&tail(cwd_tilde, count)),
            '/' | 'd' => out.push_str(&tail(cwd_full, count)),
            'c' | '.' => out.push_str(&tail(cwd_tilde, count.max(1))),
            'C' => out.push_str(&tail(cwd_full, count.max(1))),
            '#' => out.push(if user == "root" { '#' } else { '%' }),
            '%' => out.push('%'),
            'B' => out.push_str("\x1b[1m"),
            'b' => out.push_str("\x1b[22m"),
            'f' => out.push_str("\x1b[39m"),
            'k' => out.push_str("\x1b[49m"),
            '*' | 'T' => out.push_str(&Local::now().format("%H:%M:%S").to_string()),
            'D' if chars.get(i) == Some(&'{') => i = matching(i + 1, '{', '}'),
            'F' | 'K' if chars.get(i) == Some(&'{') => {
                let end = matching(i + 1, '{', '}');
                let name: String = chars[i + 1..end.saturating_sub(1).max(i + 1)].iter().collect();
                let color = zsh_color_code(&name);
                out.push_str(&if code == 'K' { color.replacen("[3", "[4", 1) } else { color });
                i = end;
            }
            // `%(x.yes.no)`: show the "yes" branch.
            '(' => {
                let end = matching(i, '(', ')');
                let body: String = chars[i..end.saturating_sub(1).max(i)].iter().collect();
                let body = body.trim_start_matches(|c: char| c.is_ascii_digit() || c == '-');
                let mut rest = body.chars();
                rest.next();
                if let Some(sep) = rest.next() {
                    let yes = rest.as_str().split(sep).next().unwrap_or("");
                    out.push_str(&render_zsh_prompt(yes, user, host, cwd_tilde, cwd_full));
                }
                i = end;
            }
            _ => {} // `%{`, `%}` and other markers print nothing
        }
    }
    out
}

fn zsh_color_code(color: &str) -> String {
    match color.to_ascii_lowercase().as_str() {
        "black" => "\x1b[30m".into(),
        "red" => "\x1b[31m".into(),
        "green" => "\x1b[32m".into(),
        "yellow" => "\x1b[33m".into(),
        "blue" => "\x1b[34m".into(),
        "magenta" => "\x1b[35m".into(),
        "cyan" => "\x1b[36m".into(),
        "white" => "\x1b[37m".into(),
        num => {
            if let Ok(n) = num.parse::<u8>() {
                format!("\x1b[38;5;{n}m")
            } else {
                "\x1b[39m".into()
            }
        }
    }
}

fn human_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= KB * KB * KB {
        format!("{:.1} GB", b / (KB * KB * KB))
    } else if b >= KB * KB {
        format!("{:.1} MB", b / (KB * KB))
    } else if b >= KB {
        format!("{:.1} kB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_debian_osc_title_ps1_with_bel() {
        let ps1 = r"\[\e]0;${debian_chroot:+($debian_chroot)}\u@\h: \w\a\]\[\033[01;32m\]\u@\h\[\033[00m\]:\[\033[01;34m\]\w\[\033[00m\]\$ ";
        let rendered = render_bash_ps1(ps1, "root", "alpine", "~", "root");
        assert!(rendered.contains('\x07'), "BEL terminator missing");
        assert!(rendered.ends_with("root@alpine\x1b[00m:\x1b[01;34m~\x1b[00m# "));
    }
}
