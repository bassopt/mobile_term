//! UniFFI bridge exposing the Alpine runtime and GuacaRust-style terminal renderer
//! to Swift (iOS/iPadOS) and Kotlin (Android/Foldables).

use mterm_runtime::linux::{self, TtyInput};
#[cfg(all(unix, not(target_os = "ios")))]
use mterm_runtime::pty_backend::unix_pty::PtySession;
use mterm_runtime::rootfs::DEFAULT_SOURCE;
use mterm_runtime::shell::{run_curl, run_wget};
use mterm_runtime::ssh::{run_interactive_ssh, SshInput};
use mterm_runtime::{AsyncJob, BuiltinShell, RootfsArch, RootfsManager};
use mterm_terminal::keys::{keysym_to_bytes, shortcut_to_bytes, Modifiers};
use mterm_terminal::surface::DisplaySurface;
use mterm_terminal::{TerminalEmulator, TerminalOptions};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

uniffi::setup_scaffolding!();

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum FfiError {
    #[error("{reason}")]
    Failure { reason: String },
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct RootfsInfo {
    pub installed: bool,
    pub has_native_binaries: bool,
    pub arch: String,
    pub os_release: String,
    pub disk_mb: f64,
    pub default_url: String,
    pub default_shell: String,
    pub available_shells: Vec<String>,
}

#[uniffi::export(callback_interface)]
pub trait ProgressCallback: Send + Sync {
    fn on_progress(&self, downloaded: u64, total: u64, stage: String);
}

#[uniffi::export(callback_interface)]
pub trait SessionCallback: Send + Sync {
    fn on_ready(&self, backend: String);
    fn on_resize(&self, width: u32, height: u32);
    fn on_rect(&self, x: u32, y: u32, width: u32, height: u32, rgba: Vec<u8>);
    fn on_clipboard(&self, text: String);
    fn on_closed(&self, error: Option<String>);
}

fn runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .expect("tokio runtime")
    })
}

#[uniffi::export]
pub fn rootfs_info(data_dir: String) -> RootfsInfo {
    let mgr = RootfsManager::new(&data_dir);
    let _ = mgr.ensure_skeleton();
    let st = mgr.status();
    RootfsInfo {
        installed: st.installed,
        has_native_binaries: st.has_native_binaries,
        arch: st.arch,
        os_release: st.os_release,
        disk_mb: st.disk_bytes as f64 / (1024.0 * 1024.0),
        default_url: DEFAULT_SOURCE.to_string(),
        default_shell: mgr.default_shell(),
        available_shells: mgr.available_shells(),
    }
}

#[uniffi::export]
pub fn set_default_shell(data_dir: String, shell: String) -> Result<(), FfiError> {
    let mgr = RootfsManager::new(&data_dir);
    mgr.set_default_shell(&shell)
        .map_err(|e| FfiError::Failure { reason: e.to_string() })
}

#[uniffi::export]
pub fn download_rootfs(
    data_dir: String,
    custom_url: Option<String>,
    callback: Box<dyn ProgressCallback>,
) -> Result<(), FfiError> {
    let mgr = RootfsManager::new(&data_dir);
    runtime()
        .block_on(mgr.download_and_install(custom_url.as_deref(), |dl, total, stage| {
            callback.on_progress(dl, total, stage.to_string());
        }))
        .map_err(|e| FfiError::Failure { reason: e.to_string() })
}

#[uniffi::export]
pub fn reset_rootfs(data_dir: String) -> Result<(), FfiError> {
    let mgr = RootfsManager::new(&data_dir);
    mgr.reset().map_err(|e| FfiError::Failure { reason: e.to_string() })
}

enum ControlEvent {
    Resize(u32, u32),
    FontSize(f32),
    Key { keysym: u32, pressed: bool },
    Shortcut(Vec<u32>),
    Text(String),
    Mouse { x: u32, y: u32, buttons: u8 },
    Clipboard(String),
    Tmux(String),
    Disconnect,
}

#[derive(uniffi::Object)]
pub struct TerminalSession {
    tx: Mutex<Option<mpsc::UnboundedSender<ControlEvent>>>,
}

#[uniffi::export]
impl TerminalSession {
    #[uniffi::constructor]
    pub fn open(
        data_dir: String,
        proot_path: Option<String>,
        image_path: Option<String>,
        shared_dir: Option<String>,
        width: u32,
        height: u32,
        font_px: f32,
        callback: Box<dyn SessionCallback>,
    ) -> Arc<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let cb: Arc<dyn SessionCallback> = Arc::from(callback);
        runtime().spawn(async move {
            let (width, height) = (width.max(320), height.max(240));
            run_session(data_dir, proot_path, image_path, shared_dir, width, height, font_px, rx, cb).await;
        });
        Arc::new(Self { tx: Mutex::new(Some(tx)) })
    }

    pub fn resize(&self, width: u32, height: u32) {
        self.send(ControlEvent::Resize(width.max(320), height.max(240)));
    }

    pub fn set_font_size(&self, px: f32) {
        self.send(ControlEvent::FontSize(px));
    }

    pub fn send_key(&self, keysym: u32, pressed: bool) {
        self.send(ControlEvent::Key { keysym, pressed });
    }

    pub fn send_shortcut(&self, keysyms: Vec<u32>) {
        self.send(ControlEvent::Shortcut(keysyms));
    }

    pub fn type_text(&self, text: String) {
        self.send(ControlEvent::Text(text));
    }

    pub fn send_mouse(&self, x: u32, y: u32, buttons: u32) {
        self.send(ControlEvent::Mouse { x, y, buttons: buttons as u8 });
    }

    pub fn send_clipboard(&self, text: String) {
        self.send(ControlEvent::Clipboard(text));
    }

    pub fn send_tmux(&self, command: String) {
        self.send(ControlEvent::Tmux(command));
    }

    pub fn disconnect(&self) {
        if let Some(tx) = self.tx.lock().ok().and_then(|mut g| g.take()) {
            let _ = tx.send(ControlEvent::Disconnect);
        }
    }
}

impl TerminalSession {
    fn send(&self, event: ControlEvent) {
        if let Ok(guard) = self.tx.lock() {
            if let Some(tx) = guard.as_ref() {
                let _ = tx.send(event);
            }
        }
    }
}

/// Whatever is connected to the terminal in place of the built-in shell.
enum Remote {
    Ssh(mpsc::UnboundedSender<SshInput>),
    Emulator(std::sync::mpsc::Sender<TtyInput>),
    #[cfg(all(unix, not(target_os = "ios")))]
    Proot(PtySession, std::fs::File),
}

impl Remote {
    fn input(&mut self, data: Vec<u8>) {
        match self {
            Self::Ssh(tx) => drop(tx.send(SshInput::Data(data))),
            Self::Emulator(tx) => drop(tx.send(TtyInput::Data(data))),
            #[cfg(all(unix, not(target_os = "ios")))]
            Self::Proot(_, writer) => drop(std::io::Write::write_all(writer, &data)),
        }
    }

    fn resize(&mut self, (cols, rows): (u16, u16), width: u32, height: u32) {
        match self {
            Self::Ssh(tx) => drop(tx.send(SshInput::Resize { cols, rows, width, height })),
            Self::Emulator(tx) => drop(tx.send(TtyInput::Resize(cols, rows))),
            #[cfg(all(unix, not(target_os = "ios")))]
            Self::Proot(pty, _) => pty.resize(cols, rows),
        }
    }
}

struct Screen {
    term: TerminalEmulator,
    surface: DisplaySurface,
    mods: Modifiers,
    width: u32,
    height: u32,
    rx: mpsc::UnboundedReceiver<ControlEvent>,
    cb: Arc<dyn SessionCallback>,
}

impl Screen {
    fn show(&mut self, data: &[u8]) {
        self.term.feed_bytes(data);
        self.flush();
    }

    fn flush(&mut self) {
        flush_terminal(&mut self.term, &mut self.surface, &*self.cb);
    }

    /// Apply a size change, or turn any other event into terminal input.
    /// `None` means the session was closed.
    fn event(&mut self, event: Option<ControlEvent>, remote: Option<&mut Remote>) -> Option<Vec<u8>> {
        match event? {
            ControlEvent::Disconnect => return None,
            ControlEvent::Resize(width, height) => {
                (self.width, self.height) = (width, height);
                self.term.resize(width, height);
                self.surface.resize(width, height, self.term.background());
                self.cb.on_resize(width, height);
            }
            ControlEvent::FontSize(px) => self.term.set_font_px(px, self.width, self.height),
            other => {
                let bytes = process_input(other, &mut self.term, &mut self.mods, &*self.cb);
                if !bytes.is_empty() {
                    self.term.scroll_to_end();
                }
                self.flush();
                return Some(bytes);
            }
        }
        if let Some(remote) = remote {
            remote.resize(self.term.size(), self.width, self.height);
        }
        self.flush();
        Some(Vec::new())
    }

    /// Connect the terminal to `remote` until its output ends. `false` if the
    /// session was closed first.
    async fn attach(&mut self, mut remote: Remote, output: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> bool {
        remote.resize(self.term.size(), self.width, self.height);
        loop {
            tokio::select! {
                chunk = output.recv() => {
                    let Some(chunk) = chunk else { return true };
                    self.show(&chunk);
                    // Replies to the program's terminal queries.
                    let replies = self.term.drain_responses();
                    if !replies.is_empty() {
                        remote.input(replies);
                    }
                }
                event = self.rx.recv() => {
                    let Some(bytes) = self.event(event, Some(&mut remote)) else { return false };
                    if !bytes.is_empty() {
                        remote.input(bytes);
                    }
                }
            }
        }
    }

    /// Show a command's output until it finishes or Ctrl+C. `None` if the
    /// session was closed first.
    async fn wait(
        &mut self,
        task: tokio::task::JoinHandle<i32>,
        output: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    ) -> Option<i32> {
        loop {
            tokio::select! {
                chunk = output.recv() => {
                    let Some(chunk) = chunk else { break };
                    self.show(&chunk);
                }
                event = self.rx.recv() => {
                    let Some(bytes) = self.event(event, None) else {
                        task.abort();
                        return None;
                    };
                    if bytes.contains(&0x03) {
                        task.abort();
                        self.show(b"^C\r\n");
                        return Some(130);
                    }
                }
            }
        }
        Some(task.await.unwrap_or(1))
    }

    /// Run a command the built-in shell started. `None` if the session was closed.
    async fn run(&mut self, job: AsyncJob, rootfs: RootfsManager) -> Option<i32> {
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let send = move |s: &str| drop(out_tx.send(s.as_bytes().to_vec()));
        let task = match job {
            AsyncJob::Ssh { spec } => {
                let (in_tx, in_rx) = mpsc::unbounded_channel();
                let (tx, mut output) = mpsc::unbounded_channel();
                let (cols, rows) = self.term.size();
                let (width, height) = (self.width, self.height);
                let task = tokio::spawn(async move {
                    let errors = tx.clone();
                    match run_interactive_ssh(rootfs, spec, cols, rows, width, height, in_rx, tx).await {
                        Ok(()) => 0,
                        Err(e) => {
                            drop(errors.send(format!("\x1b[31m{e}\x1b[0m\r\n").into_bytes()));
                            255
                        }
                    }
                });
                if !self.attach(Remote::Ssh(in_tx), &mut output).await {
                    task.abort();
                    return None;
                }
                return Some(task.await.unwrap_or(255));
            }
            AsyncJob::Guest { program, argv, cwd, env } => {
                if rootfs.arch() != RootfsArch::Riscv64 {
                    self.show(
                        b"This shell can't run Linux programs. Download Alpine in Settings, \
                          then open a new shell.\r\n",
                    );
                    return Some(126);
                }
                let config = linux::Config {
                    rootfs: rootfs.root().to_path_buf(),
                    cwd: cwd.to_string_lossy().into_owned(),
                    program,
                    argv,
                    env,
                };
                return self.emulate(config).await;
            }
            AsyncJob::Curl { args, cwd } => {
                tokio::spawn(async move { run_curl(&rootfs, &cwd, &args, send).await })
            }
            AsyncJob::Wget { args, cwd } => {
                tokio::spawn(async move { run_wget(&rootfs, &cwd, &args, send).await })
            }
        };
        self.wait(task, &mut out_rx).await
    }

    /// Run a program in the RV64 emulator. `None` if the session was closed.
    async fn emulate(&mut self, config: linux::Config) -> Option<i32> {
        let (in_tx, in_rx) = std::sync::mpsc::channel();
        let (out_tx, mut output) = mpsc::unbounded_channel();
        let (cols, rows) = self.term.size();
        let task = tokio::task::spawn_blocking(move || linux::run_interactive(config, cols, rows, in_rx, out_tx));
        // Dropping the input sender, as a closed session does, stops the emulator.
        if !self.attach(Remote::Emulator(in_tx), &mut output).await {
            return None;
        }
        match task.await {
            Ok(Ok(result)) => Some(result.exit_code),
            Ok(Err(e)) => {
                self.show(format!("\x1b[31m{e}\x1b[0m\r\n").as_bytes());
                Some(126)
            }
            Err(_) => {
                self.show(b"\x1b[31mThe emulator stopped unexpectedly.\x1b[0m\r\n");
                Some(139)
            }
        }
    }
}

async fn run_session(
    data_dir: String,
    proot_path: Option<String>,
    image_path: Option<String>,
    shared_dir: Option<String>,
    width: u32,
    height: u32,
    font_px: f32,
    rx: mpsc::UnboundedReceiver<ControlEvent>,
    cb: Arc<dyn SessionCallback>,
) {
    let mgr = RootfsManager::new(&data_dir);
    let _ = mgr.ensure_skeleton();

    let options = TerminalOptions { font_px: font_px.clamp(8.0, 96.0), ..TerminalOptions::default() };
    let mut screen = Screen {
        term: TerminalEmulator::new(width, height, options),
        surface: DisplaySurface::new(width, height),
        mods: Modifiers::default(),
        width,
        height,
        rx,
        cb,
    };
    screen.cb.on_resize(width, height);

    // First launch: unpack the Alpine that ships with the app.
    let image = image_path.map(std::path::PathBuf::from).filter(|p| p.is_file());
    if let Some(image) = image.filter(|_| !mgr.has_native_binaries()) {
        screen.show(b"Setting up Alpine for the first time...\r\n");
        let installer = mgr.clone();
        match tokio::task::spawn_blocking(move || installer.install_bundled(&image)).await {
            Ok(Ok(())) => screen.show(b"\x1b[2J\x1b[H"),
            Ok(Err(e)) => screen.show(format!("\x1b[31mSetup failed: {e:#}\x1b[0m\r\n").as_bytes()),
            Err(_) => screen.show(b"\x1b[31mSetup failed.\x1b[0m\r\n"),
        }
    }

    let shared = shared_dir.map(std::path::PathBuf::from);
    if let Some(Err(e)) = shared.as_deref().map(|dir| mgr.share(dir)) {
        screen.show(format!("\x1b[31mShared folder unavailable: {e:#}\x1b[0m\r\n").as_bytes());
    }

    // Android runs the installed Alpine natively under proot.
    #[cfg(all(unix, not(target_os = "ios")))]
    if let Some(proot) = proot_path.map(std::path::PathBuf::from).filter(|p| p.is_file()) {
        if mgr.has_native_binaries() {
            let (cols, rows) = screen.term.size();
            match PtySession::spawn_proot(&proot, mgr.root(), shared.as_deref(), &mgr.default_shell(), cols, rows) {
                Ok((pty, mut reader, writer)) => {
                    screen.cb.on_ready("Alpine".into());
                    let (tx, mut output) = mpsc::unbounded_channel();
                    std::thread::spawn(move || {
                        let mut buf = [0u8; 16 * 1024];
                        while let Ok(n @ 1..) = std::io::Read::read(&mut reader, &mut buf) {
                            if tx.send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                    });
                    screen.attach(Remote::Proot(pty, writer), &mut output).await;
                    screen.cb.on_closed(None);
                    return;
                }
                Err(e) => screen.show(format!("\x1b[31mCould not start proot: {e:#}\x1b[0m\r\n").as_bytes()),
            }
        }
    }
    #[cfg(target_os = "ios")]
    let _ = proot_path;

    // iOS can't run downloaded code, so the installed Alpine runs in the emulator.
    if let Some(shell) = mgr.guest_shell() {
        screen.cb.on_ready("Alpine".into());
        let name = shell.rsplit('/').next().unwrap_or("sh");
        let env = [
            "HOME=/root",
            "USER=root",
            "LOGNAME=root",
            "TERM=xterm-256color",
            "COLORTERM=truecolor",
            "LANG=C.UTF-8",
            "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        ];
        let config = linux::Config {
            rootfs: mgr.root().to_path_buf(),
            cwd: "/root".into(),
            argv: vec![format!("-{name}")],
            env: env.map(String::from).into_iter().chain([format!("SHELL={shell}")]).collect(),
            program: shell,
        };
        screen.emulate(config).await;
        screen.cb.on_closed(None);
        return;
    }

    // No Alpine installed yet: a small built-in shell.
    let mut shell = BuiltinShell::new(mgr);
    screen.cb.on_ready("Built-in shell".into());
    screen.show(&shell.banner());

    'session: while !shell.exited {
        let event = screen.rx.recv().await;
        let Some(bytes) = screen.event(event, None) else { break };
        if bytes.is_empty() {
            continue;
        }
        let mut step = shell.handle_input(&bytes);
        loop {
            screen.show(&step.output);
            let Some(job) = step.async_job else { break };
            let Some(status) = screen.run(job, shell.rootfs().clone()).await else { break 'session };
            step = shell.resume(status);
        }
    }
    screen.cb.on_closed(None);
}

fn process_input(
    ev: ControlEvent,
    term: &mut TerminalEmulator,
    mods: &mut Modifiers,
    cb: &dyn SessionCallback,
) -> Vec<u8> {
    match ev {
        ControlEvent::Key { keysym, pressed } => {
            if mods.update(keysym, pressed) || !pressed {
                Vec::new()
            } else {
                keysym_to_bytes(keysym, *mods, term.application_cursor())
            }
        }
        ControlEvent::Shortcut(keysyms) => shortcut_to_bytes(&keysyms, term.application_cursor()),
        ControlEvent::Text(text) => text.replace('\n', "\r").into_bytes(),
        ControlEvent::Clipboard(text) => term.format_paste_bytes(&text),
        ControlEvent::Tmux(command) => {
            let mut out = vec![0x02]; // Ctrl+B prefix
            out.extend_from_slice(command.as_bytes());
            out
        }
        ControlEvent::Mouse { x, y, buttons } => {
            let res = term.mouse(x, y, buttons, mods.shift);
            if let Some(copied) = res.copied {
                cb.on_clipboard(copied);
            }
            res.report
        }
        ControlEvent::Resize(..) | ControlEvent::FontSize(_) | ControlEvent::Disconnect => {
            Vec::new()
        }
    }
}

fn flush_terminal(
    term: &mut TerminalEmulator,
    surface: &mut DisplaySurface,
    cb: &dyn SessionCallback,
) {
    for clip in term.drain_clipboard_updates() {
        cb.on_clipboard(clip);
    }
    term.render_to_surface(surface);
    if let Some(dirty) = surface.take_dirty() {
        cb.on_rect(dirty.x, dirty.y, dirty.w, dirty.h, dirty.rgba);
    }
}
