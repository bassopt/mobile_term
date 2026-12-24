//! UniFFI bridge exposing the Debian Trixie slim runtime and GuacaRust-style terminal renderer
//! to Swift (iOS/iPadOS) and Kotlin (Android/Foldables).

use mterm_runtime::apt::run_apt;
use mterm_runtime::shell::{run_curl, run_wget};
use mterm_runtime::ssh::{run_interactive_ssh, SshInput};
use mterm_runtime::{AsyncJob, BuiltinShell, RootfsManager};
use mterm_terminal::keys::{keysym_to_bytes, shortcut_to_bytes, Modifiers};
use mterm_terminal::surface::DisplaySurface;
use mterm_terminal::{TerminalEmulator, TerminalOptions};
#[cfg(all(unix, not(target_os = "ios")))]
use std::path::PathBuf;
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
        default_url: mgr.arch().default_tarball_url().to_string(),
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
pub fn download_debian_trixie(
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
pub fn reset_debian_trixie(data_dir: String) -> Result<(), FfiError> {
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
        width: u32,
        height: u32,
        font_px: f32,
        callback: Box<dyn SessionCallback>,
    ) -> Arc<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let cb: Arc<dyn SessionCallback> = Arc::from(callback);
        runtime().spawn(async move {
            run_session(data_dir, proot_path, width.max(320), height.max(240), font_px, rx, cb)
                .await;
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

async fn run_session(
    data_dir: String,
    proot_path: Option<String>,
    mut width: u32,
    mut height: u32,
    font_px: f32,
    mut rx: mpsc::UnboundedReceiver<ControlEvent>,
    cb: Arc<dyn SessionCallback>,
) {
    let mgr = RootfsManager::new(&data_dir);
    let _ = mgr.ensure_skeleton();

    let options = TerminalOptions { font_px: font_px.clamp(8.0, 96.0), ..TerminalOptions::default() };
    let mut term = TerminalEmulator::new(width, height, options);
    let mut surface = DisplaySurface::new(width, height);
    let mut mods = Modifiers::default();

    cb.on_resize(width, height);

    // Try native proot PTY on Android/Linux if both `proot` and Debian Trixie binaries exist.
    #[cfg(all(unix, not(target_os = "ios")))]
    if let Some(proot) = proot_path.map(PathBuf::from).filter(|p| p.is_file()) {
        if mgr.has_native_binaries() {
            let (cols, rows) = term.size();
            let login_shell = mgr.default_shell();
            if let Ok((pty, mut reader, mut writer)) =
                mterm_runtime::pty_backend::unix_pty::PtySession::spawn_proot(
                    &proot,
                    mgr.root(),
                    &login_shell,
                    cols,
                    rows,
                )
            {
                cb.on_ready("Debian Trixie (proot)".into());
                let (pty_tx, mut pty_rx) = mpsc::unbounded_channel::<Vec<u8>>();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    loop {
                        match mterm_runtime::pty_backend::unix_pty::read_chunk(&mut reader, &mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if pty_tx.send(buf[..n].to_vec()).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
                loop {
                    tokio::select! {
                        chunk = pty_rx.recv() => {
                            let Some(chunk) = chunk else { break };
                            term.feed_bytes(&chunk);
                            let resp = term.drain_responses();
                            if !resp.is_empty() {
                                let _ = mterm_runtime::pty_backend::unix_pty::write_all(&mut writer, &resp);
                            }
                            flush_terminal(&mut term, &mut surface, &*cb);
                        }
                        ev = rx.recv() => {
                            let Some(ev) = ev else { break };
                            match ev {
                                ControlEvent::Disconnect => break,
                                ControlEvent::Resize(w, h) => {
                                    (width, height) = (w, h);
                                    term.resize(w, h);
                                    surface.resize(w, h, term.background());
                                    let (c, r) = term.size();
                                    pty.resize(c, r);
                                    cb.on_resize(w, h);
                                    flush_terminal(&mut term, &mut surface, &*cb);
                                }
                                ControlEvent::FontSize(px) => {
                                    term.set_font_px(px, width, height);
                                    let (c, r) = term.size();
                                    pty.resize(c, r);
                                    flush_terminal(&mut term, &mut surface, &*cb);
                                }
                                other => {
                                    let bytes = process_input(other, &mut term, &mut mods, &*cb);
                                    if !bytes.is_empty() {
                                        term.scroll_to_end();
                                        let _ = mterm_runtime::pty_backend::unix_pty::write_all(&mut writer, &bytes);
                                    }
                                    flush_terminal(&mut term, &mut surface, &*cb);
                                }
                            }
                        }
                    }
                }
                pty.terminate();
                cb.on_closed(None);
                return;
            }
        }
    }
    #[cfg(target_os = "ios")]
    let _ = proot_path;

    // Built-in Debian Trixie shell + apt/dpkg + OpenSSH + RV64 usermode ELF runner.
    let mut shell = BuiltinShell::new(mgr);
    cb.on_ready("Debian Trixie".into());
    term.feed_bytes(&shell.banner());
    flush_terminal(&mut term, &mut surface, &*cb);

    while let Some(ev) = rx.recv().await {
        match ev {
            ControlEvent::Disconnect => break,
            ControlEvent::Resize(w, h) => {
                (width, height) = (w, h);
                term.resize(w, h);
                surface.resize(w, h, term.background());
                cb.on_resize(w, h);
                flush_terminal(&mut term, &mut surface, &*cb);
            }
            ControlEvent::FontSize(px) => {
                term.set_font_px(px, width, height);
                flush_terminal(&mut term, &mut surface, &*cb);
            }
            other => {
                let bytes = process_input(other, &mut term, &mut mods, &*cb);
                if !bytes.is_empty() {
                    term.scroll_to_end();
                    let step = shell.handle_input(&bytes);
                    if !step.output.is_empty() {
                        term.feed_bytes(&step.output);
                        flush_terminal(&mut term, &mut surface, &*cb);
                    }
                    if let Some(job) = step.async_job {
                        let disconnected = run_async_job(
                            job,
                            &shell,
                            &mut term,
                            &mut surface,
                            &mut mods,
                            &mut width,
                            &mut height,
                            &mut rx,
                            &*cb,
                        )
                        .await;
                        if disconnected {
                            break;
                        }
                        if !shell.exited {
                            term.feed_bytes(shell.prompt().as_bytes());
                            flush_terminal(&mut term, &mut surface, &*cb);
                        }
                    }
                }
                flush_terminal(&mut term, &mut surface, &*cb);
                if shell.exited {
                    break;
                }
            }
        }
    }
    cb.on_closed(None);
}

#[allow(clippy::too_many_arguments)]
async fn run_async_job(
    job: AsyncJob,
    shell: &BuiltinShell,
    term: &mut TerminalEmulator,
    surface: &mut DisplaySurface,
    mods: &mut Modifiers,
    width: &mut u32,
    height: &mut u32,
    rx: &mut mpsc::UnboundedReceiver<ControlEvent>,
    cb: &dyn SessionCallback,
) -> bool {
    let rootfs = shell.rootfs().clone();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();

    match job {
        AsyncJob::Ssh { spec } => {
            let (ssh_in_tx, ssh_in_rx) = mpsc::unbounded_channel::<SshInput>();
            let (cols, rows) = term.size();
            let (w, h) = (*width, *height);
            let out_err = out_tx.clone();
            let handle = tokio::spawn(async move {
                if let Err(e) =
                    run_interactive_ssh(rootfs, spec, cols, rows, w, h, ssh_in_rx, out_tx).await
                {
                    let _ = out_err.send(format!("\x1b[31m{e}\x1b[0m\r\n").into_bytes());
                }
            });

            loop {
                tokio::select! {
                    chunk = out_rx.recv() => {
                        let Some(chunk) = chunk else { break };
                        term.feed_bytes(&chunk);
                        flush_terminal(term, surface, cb);
                    }
                    ev = rx.recv() => {
                        let Some(ev) = ev else {
                            let _ = ssh_in_tx.send(SshInput::Close);
                            handle.abort();
                            return true;
                        };
                        match ev {
                            ControlEvent::Disconnect => {
                                let _ = ssh_in_tx.send(SshInput::Close);
                                handle.abort();
                                return true;
                            }
                            ControlEvent::Resize(nw, nh) => {
                                *width = nw;
                                *height = nh;
                                term.resize(nw, nh);
                                surface.resize(nw, nh, term.background());
                                let (c, r) = term.size();
                                let _ = ssh_in_tx.send(SshInput::Resize {
                                    cols: c,
                                    rows: r,
                                    width: nw,
                                    height: nh,
                                });
                                cb.on_resize(nw, nh);
                                flush_terminal(term, surface, cb);
                            }
                            ControlEvent::FontSize(px) => {
                                term.set_font_px(px, *width, *height);
                                let (c, r) = term.size();
                                let _ = ssh_in_tx.send(SshInput::Resize {
                                    cols: c,
                                    rows: r,
                                    width: *width,
                                    height: *height,
                                });
                                flush_terminal(term, surface, cb);
                            }
                            other => {
                                let bytes = process_input(other, term, mods, cb);
                                if !bytes.is_empty() {
                                    term.scroll_to_end();
                                    let _ = ssh_in_tx.send(SshInput::Data(bytes));
                                }
                                flush_terminal(term, surface, cb);
                            }
                        }
                    }
                }
            }
            false
        }
        AsyncJob::Apt { cmd, args } => {
            let out_err = out_tx.clone();
            let handle = tokio::spawn(async move {
                let res = run_apt(&rootfs, &cmd, &args, |s| {
                    let _ = out_tx.send(s.as_bytes().to_vec());
                })
                .await;
                if let Err(e) = res {
                    let _ = out_err.send(format!("\x1b[31mE: {e}\x1b[0m\r\n").into_bytes());
                }
            });
            stream_job_output(handle, &mut out_rx, term, surface, mods, width, height, rx, cb).await
        }
        AsyncJob::Curl { args, cwd } => {
            let handle = tokio::spawn(async move {
                run_curl(&rootfs, &cwd, &args, |s| {
                    let _ = out_tx.send(s.as_bytes().to_vec());
                })
                .await;
            });
            stream_job_output(handle, &mut out_rx, term, surface, mods, width, height, rx, cb).await
        }
        AsyncJob::Wget { args, cwd } => {
            let handle = tokio::spawn(async move {
                run_wget(&rootfs, &cwd, &args, |s| {
                    let _ = out_tx.send(s.as_bytes().to_vec());
                })
                .await;
            });
            stream_job_output(handle, &mut out_rx, term, surface, mods, width, height, rx, cb).await
        }
        AsyncJob::Rv64 { binary, argv, cwd, env } => {
            let (stdin_tx, stdin_rx) = std::sync::mpsc::channel::<Vec<u8>>();
            let (cols, rows) = term.size();
            let out_err = out_tx.clone();
            let handle = tokio::task::spawn_blocking(move || {
                let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
                let env_refs: Vec<&str> = env.iter().map(String::as_str).collect();
                if let Err(e) = mterm_runtime::rv64::run_rv64_interactive(
                    rootfs.root(),
                    &cwd,
                    &binary,
                    &argv_refs,
                    &env_refs,
                    cols,
                    rows,
                    stdin_rx,
                    out_tx,
                ) {
                    let _ = out_err.send(format!("\x1b[31mRV64 execution error: {e}\x1b[0m\r\n").into_bytes());
                }
            });
            loop {
                tokio::select! {
                    chunk = out_rx.recv() => {
                        let Some(chunk) = chunk else { break };
                        term.feed_bytes(&chunk);
                        flush_terminal(term, surface, cb);
                    }
                    ev = rx.recv() => {
                        let Some(ev) = ev else {
                            drop(stdin_tx);
                            handle.abort();
                            return true;
                        };
                        match ev {
                            ControlEvent::Disconnect => {
                                drop(stdin_tx);
                                handle.abort();
                                return true;
                            }
                            ControlEvent::Resize(nw, nh) => {
                                *width = nw;
                                *height = nh;
                                term.resize(nw, nh);
                                surface.resize(nw, nh, term.background());
                                cb.on_resize(nw, nh);
                                flush_terminal(term, surface, cb);
                            }
                            ControlEvent::FontSize(px) => {
                                term.set_font_px(px, *width, *height);
                                flush_terminal(term, surface, cb);
                            }
                            other => {
                                let bytes = process_input(other, term, mods, cb);
                                if !bytes.is_empty() {
                                    term.scroll_to_end();
                                    let _ = stdin_tx.send(bytes);
                                }
                                flush_terminal(term, surface, cb);
                            }
                        }
                    }
                }
            }
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_job_output(
    handle: tokio::task::JoinHandle<()>,
    out_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    term: &mut TerminalEmulator,
    surface: &mut DisplaySurface,
    mods: &mut Modifiers,
    width: &mut u32,
    height: &mut u32,
    rx: &mut mpsc::UnboundedReceiver<ControlEvent>,
    cb: &dyn SessionCallback,
) -> bool {
    loop {
        tokio::select! {
            chunk = out_rx.recv() => {
                let Some(chunk) = chunk else { break };
                term.feed_bytes(&chunk);
                flush_terminal(term, surface, cb);
            }
            ev = rx.recv() => {
                let Some(ev) = ev else {
                    handle.abort();
                    return true;
                };
                match ev {
                    ControlEvent::Disconnect => {
                        handle.abort();
                        return true;
                    }
                    ControlEvent::Resize(nw, nh) => {
                        *width = nw;
                        *height = nh;
                        term.resize(nw, nh);
                        surface.resize(nw, nh, term.background());
                        cb.on_resize(nw, nh);
                        flush_terminal(term, surface, cb);
                    }
                    ControlEvent::FontSize(px) => {
                        term.set_font_px(px, *width, *height);
                        flush_terminal(term, surface, cb);
                    }
                    other => {
                        let bytes = process_input(other, term, mods, cb);
                        if bytes.contains(&0x03) {
                            handle.abort();
                            term.feed_bytes(b"^C\r\n");
                            flush_terminal(term, surface, cb);
                            return false;
                        }
                        flush_terminal(term, surface, cb);
                    }
                }
            }
        }
    }
    false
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
