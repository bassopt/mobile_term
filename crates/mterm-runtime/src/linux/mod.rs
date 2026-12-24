//! A small Linux user-space personality on top of the RV64GC interpreter:
//! processes (`clone`/`execve`/`wait4`), pipes, signals, job control and a
//! terminal. It is what lets Debian's own `bash`, `zsh`, `nano` and `mc` run
//! inside an app sandbox that cannot spawn processes.
//!
//! Threads are scheduled cooperatively like processes. TCP and UDP sockets map
//! to host sockets. Not provided: pseudo-terminals, `epoll` and Unix-domain
//! servers.

mod cpu;
pub mod elf;
mod fast;
mod fd;
mod mem;
mod net;
mod procfs;
mod signal;
mod sys;
#[cfg(test)]
mod tests;
mod tty;

use anyhow::Result;
use cpu::{Cpu, Trap};
use fd::{Fd, Kind, OpenFile};
use signal::*;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

/// Instructions a process runs before the scheduler looks around again.
const QUANTUM: u32 = 50_000;
const MAX_PROCESSES: usize = 256;
const INIT_PID: i32 = 1000;

/// Result of running a guest program.
#[derive(Debug, Clone)]
pub struct ExecResult {
    pub exit_code: i32,
    pub instructions_executed: u64,
}

/// Events for an interactive session.
pub enum TtyInput {
    Data(Vec<u8>),
    Resize(u16, u16),
}

pub struct Config {
    pub rootfs: PathBuf,
    /// Guest working directory.
    pub cwd: String,
    /// Guest path of the program.
    pub program: String,
    pub argv: Vec<String>,
    pub env: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Ready,
    /// The current `ecall` could not complete and will be retried.
    Blocked,
    Stopped,
    /// Exited with this `wait` status, not yet reaped.
    Zombie(i32),
}

/// State that the threads of one process share. While a thread runs it holds
/// these itself; otherwise they are parked in its `group`.
#[derive(Default)]
struct Shared {
    mem: mem::Mem,
    fds: BTreeMap<i32, Fd>,
    brk: u64,
    mmap_next: u64,
    cwd: String,
    umask: u32,
    actions: Vec<Action>,
}

struct Proc {
    pid: i32,
    /// Thread group (the pid that `getpid` reports).
    tgid: i32,
    group: Option<Rc<RefCell<Shared>>>,
    /// Address to zero and futex-wake when this thread exits.
    clear_tid: u64,
    /// Futex this thread sleeps on, and whether it has been woken.
    futex: Option<(u64, bool)>,
    ppid: i32,
    pgid: i32,
    sid: i32,
    cpu: Cpu,
    state: State,
    fds: BTreeMap<i32, Fd>,
    cwd: String,
    exe: String,
    argv: Vec<String>,
    brk: u64,
    mmap_next: u64,
    umask: u32,
    actions: Vec<Action>,
    mask: u64,
    pending: u64,
    /// Mask to restore after `pselect`/`ppoll`/`sigsuspend`.
    saved_mask: Option<u64>,
    /// Deadline of the blocked system call.
    deadline: Option<Instant>,
    /// `vfork` parent waiting for this process to `execve` or exit.
    vfork_parent: Option<i32>,
    waiting_vfork: bool,
    /// Stop/continue changes not yet reported through `wait4`.
    stop_report: Option<i32>,
    alarm: Option<Instant>,
    ticks: u64,
    started: u64,
}

impl Proc {
    /// Move the shared state in from (or back out to) the thread group.
    fn swap_shared(&mut self) {
        let Some(group) = self.group.clone() else { return };
        let s = &mut *group.borrow_mut();
        std::mem::swap(&mut s.mem, &mut self.cpu.mem);
        std::mem::swap(&mut s.fds, &mut self.fds);
        std::mem::swap(&mut s.brk, &mut self.brk);
        std::mem::swap(&mut s.mmap_next, &mut self.mmap_next);
        std::mem::swap(&mut s.cwd, &mut self.cwd);
        std::mem::swap(&mut s.umask, &mut self.umask);
        std::mem::swap(&mut s.actions, &mut self.actions);
    }

    fn post(&mut self, sig: u32) {
        if sig == 0 || sig > 64 {
            return;
        }
        if sig == SIGCONT {
            self.pending &= !(bit(SIGSTOP) | bit(20) | bit(SIGTTIN) | bit(SIGTTOU));
            if self.state == State::Stopped {
                self.state = State::Ready;
                self.stop_report = Some(0xffff);
            }
        }
        self.pending |= bit(sig);
    }

    /// Lowest free descriptor at or above `min`.
    fn free_fd(&self, min: i32) -> i32 {
        let mut n = min;
        for &k in self.fds.range(min..).map(|(k, _)| k) {
            if k != n {
                break;
            }
            n += 1;
        }
        n
    }

    fn add_fd(&mut self, file: Rc<OpenFile>, cloexec: bool) -> i64 {
        let n = self.free_fd(0);
        if n >= 1024 {
            return -(sys::EMFILE);
        }
        self.fds.insert(n, Fd { file, cloexec });
        n as i64
    }
}

enum Output {
    Terminal(UnboundedSender<Vec<u8>>),
    Captured,
}

struct Kernel {
    root: PathBuf,
    procs: BTreeMap<i32, Proc>,
    next_pid: i32,
    tty: tty::Tty,
    output: Output,
    boot: Instant,
    instructions: u64,
    exit_code: i32,
}

/// Run a program attached to the app's terminal until it exits or the input
/// channel closes.
pub fn run_interactive(
    config: Config,
    cols: u16,
    rows: u16,
    input: Receiver<TtyInput>,
    output: UnboundedSender<Vec<u8>>,
) -> Result<ExecResult> {
    let mut k = Kernel::new(&config, cols, rows, Output::Terminal(output));
    let tty = OpenFile::new(Kind::Tty, 2, "/dev/tty");
    k.start(config, [tty.clone(), tty.clone(), tty])?;
    k.run(Some(input), None);
    Ok(k.result())
}

/// Run a program without a terminal, returning its combined output.
pub fn run_captured(config: Config, stdin: Vec<u8>, timeout: Duration) -> Result<(ExecResult, Vec<u8>)> {
    let mut k = Kernel::new(&config, 80, 24, Output::Captured);
    let out = Rc::new(RefCell::new(Vec::new()));
    let sink = OpenFile::new(Kind::Capture(out.clone()), 1, "");
    let stdin = OpenFile::new(Kind::Buffer { data: stdin, pos: 0.into() }, 0, "");
    k.start(config, [stdin, sink.clone(), sink])?;
    k.run(None, Some(Instant::now() + timeout));
    let res = k.result();
    k.procs.clear();
    let bytes = out.borrow().clone();
    Ok((res, bytes))
}

impl Kernel {
    fn new(config: &Config, cols: u16, rows: u16, output: Output) -> Self {
        Self {
            root: config.rootfs.clone(),
            procs: BTreeMap::new(),
            next_pid: INIT_PID + 1,
            tty: tty::Tty::new(cols, rows),
            output,
            boot: Instant::now(),
            instructions: 0,
            exit_code: -1,
        }
    }

    fn result(&self) -> ExecResult {
        ExecResult { exit_code: self.exit_code, instructions_executed: self.instructions }
    }

    fn start(&mut self, config: Config, stdio: [Rc<OpenFile>; 3]) -> Result<()> {
        let mut p = Proc {
            pid: INIT_PID,
            tgid: INIT_PID,
            group: None,
            clear_tid: 0,
            futex: None,
            ppid: 1,
            pgid: INIT_PID,
            sid: INIT_PID,
            cpu: Cpu::new(mem::Mem::new()),
            state: State::Ready,
            fds: stdio
                .into_iter()
                .enumerate()
                .map(|(i, file)| (i as i32, Fd { file, cloexec: false }))
                .collect(),
            cwd: config.cwd,
            exe: String::new(),
            argv: Vec::new(),
            brk: 0,
            mmap_next: sys::MMAP_BASE,
            umask: 0o022,
            actions: vec![Action::default(); 65],
            mask: 0,
            pending: 0,
            saved_mask: None,
            deadline: None,
            vfork_parent: None,
            waiting_vfork: false,
            stop_report: None,
            alarm: None,
            ticks: 0,
            started: 0,
        };
        self.tty.fg_pgrp = INIT_PID;
        let err = self.execve(&mut p, &config.program, config.argv, config.env);
        if err < 0 {
            anyhow::bail!(
                "cannot execute {}: {}",
                config.program,
                std::io::Error::from_raw_os_error(sys::host_errno(-err))
            );
        }
        self.procs.insert(INIT_PID, p);
        Ok(())
    }

    fn flush(&mut self) {
        if self.tty.output.is_empty() {
            return;
        }
        if let Output::Terminal(tx) = &self.output {
            let _ = tx.send(std::mem::take(&mut self.tty.output));
        }
    }

    /// Send `sig` to every process in group `pgrp` except `skip`.
    fn signal_group(&mut self, pgrp: i32, sig: u32) -> bool {
        let mut hit = false;
        for p in self.procs.values_mut().filter(|p| p.pgid == pgrp) {
            hit = true;
            p.post(sig);
        }
        hit
    }

    fn handle_input(&mut self, ev: TtyInput) {
        let fg = self.tty.fg_pgrp;
        match ev {
            TtyInput::Data(data) => {
                for sig in self.tty.input(&data) {
                    self.signal_group(fg, sig);
                }
            }
            TtyInput::Resize(cols, rows) => {
                self.tty.cols = cols.max(20);
                self.tty.rows = rows.max(5);
                self.signal_group(fg, SIGWINCH);
            }
        }
    }

    fn run(&mut self, input: Option<Receiver<TtyInput>>, limit: Option<Instant>) {
        // Times in a row that waking up found nothing to do.
        let mut idle = 0u32;
        loop {
            if let Some(rx) = &input {
                loop {
                    match rx.try_recv() {
                        Ok(ev) => self.handle_input(ev),
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => return,
                    }
                }
            }
            if limit.is_some_and(|t| Instant::now() >= t) {
                self.exit_code = 124;
                return;
            }
            let progressed = self.schedule(limit);
            self.flush();
            if !self.procs.contains_key(&INIT_PID) {
                return;
            }
            if progressed {
                idle = 0;
                continue;
            }
            // Everything is waiting: sleep until input, a timer or a host job.
            let now = Instant::now();
            let mut wait = Duration::from_millis(200);
            for p in self.procs.values() {
                for t in [p.deadline, p.alarm].into_iter().flatten() {
                    wait = wait.min(t.saturating_duration_since(now));
                }
                // Sockets have no wake-up channel, so poll them: often at first,
                // then less so, to let the device sleep at an idle prompt.
                if p.state == State::Blocked && matches!(p.cpu.regs[17], 63..=73 | 200..=269) {
                    wait = wait.min(Duration::from_millis((4 << idle.min(5)).min(100)));
                }
            }
            match &input {
                Some(rx) => match rx.recv_timeout(wait) {
                    Ok(ev) => {
                        idle = 0;
                        self.handle_input(ev);
                    }
                    Err(RecvTimeoutError::Timeout) => idle = idle.saturating_add(1),
                    Err(RecvTimeoutError::Disconnected) => return,
                },
                None => std::thread::sleep(wait.min(Duration::from_millis(5))),
            }
        }
    }

    /// Give every process one turn. Returns false if none could do anything.
    fn schedule(&mut self, limit: Option<Instant>) -> bool {
        let mut progressed = false;
        let pids: Vec<i32> = self.procs.keys().copied().collect();
        for pid in pids {
            let Some(mut p) = self.procs.remove(&pid) else { continue };
            if p.alarm.is_some_and(|t| Instant::now() >= t) {
                p.alarm = None;
                p.post(14);
            }
            p.swap_shared();
            progressed |= self.turn(&mut p);
            p.swap_shared();
            // `exit_group` and `execve` in a worker thread give it the leader's pid.
            let pid = p.pid;
            self.procs.insert(pid, p);
            self.reap_orphan(pid);
            if !self.procs.contains_key(&INIT_PID)
                || matches!(self.procs[&INIT_PID].state, State::Zombie(_))
            {
                self.procs.clear();
                break;
            }
            if limit.is_some_and(|t| Instant::now() >= t) {
                break;
            }
        }
        progressed
    }

    fn reap_orphan(&mut self, pid: i32) {
        if let Some(p) = self.procs.get(&pid) {
            let detached = p.ppid == 1 || p.pid != p.tgid;
            if matches!(p.state, State::Zombie(_)) && detached && pid != INIT_PID {
                self.procs.remove(&pid);
            }
        }
    }

    fn turn(&mut self, p: &mut Proc) -> bool {
        if matches!(p.state, State::Zombie(_)) {
            return false;
        }
        if self.deliver_signals(p) {
            return true;
        }
        if p.state == State::Stopped || p.waiting_vfork {
            // `vfork` parents are released by the child.
            return false;
        }
        let mut progressed = false;
        if p.state == State::Blocked {
            // The pc was rewound, so the next step re-executes the `ecall`.
            p.state = State::Ready;
            p.cpu.step().ok();
            if !self.syscall(p) {
                return false;
            }
            progressed = true;
        }
        let mut budget = QUANTUM;
        while budget > 0 {
            // A signal raised by the last call is delivered before going on.
            if p.state != State::Ready || p.waiting_vfork || p.pending & !p.mask != 0 {
                break;
            }
            let (ran, trap) = p.cpu.run(budget);
            budget = budget.saturating_sub(ran.max(1));
            self.instructions += ran as u64;
            p.ticks += ran as u64;
            progressed = true;
            if p.cpu.mem.fault.get() {
                self.fatal(p, SIGSEGV, "segmentation fault");
                break;
            }
            match trap {
                Ok(Trap::None) => {}
                Ok(Trap::Ecall) => {
                    if !self.syscall(p) {
                        break;
                    }
                }
                Ok(Trap::Break) => self.fatal(p, 5, "trap"),
                Err(e) => self.fatal(p, 4, &e.to_string()),
            }
        }
        progressed
    }

    /// Kill a process for a CPU fault, telling the user what happened.
    fn fatal(&mut self, p: &mut Proc, sig: u32, why: &str) {
        let name = p.argv.first().cloned().unwrap_or_default();
        let msg = format!("{name}: {why} (pc=0x{:x})\n", p.cpu.pc);
        match p.fds.get(&2).map(|f| &f.file.kind) {
            Some(Kind::Capture(out)) => out.borrow_mut().extend(msg.bytes()),
            _ => self.tty.write(msg.as_bytes()),
        }
        self.exit(p, sig as i32);
    }

    /// Act on pending unblocked signals. Returns true if something happened.
    fn deliver_signals(&mut self, p: &mut Proc) -> bool {
        loop {
            let mut ready = p.pending & !(p.mask & !UNMASKABLE);
            if p.state == State::Stopped {
                ready &= bit(SIGKILL);
            }
            if ready == 0 {
                return false;
            }
            let sig = ready.trailing_zeros() + 1;
            p.pending &= !bit(sig);
            let action = p.actions[sig as usize];
            if sig != SIGKILL && sig != SIGSTOP {
                if action.handler == SIG_IGN {
                    continue;
                }
                if action.handler != SIG_DFL {
                    self.enter_handler(p, sig, action);
                    return true;
                }
            }
            match default_action(sig) {
                Default_::Ignore => continue,
                Default_::Stop => {
                    p.state = State::Stopped;
                    p.deadline = None;
                    p.stop_report = Some(((sig as i32) << 8) | 0x7f);
                    if let Some(parent) = self.procs.get_mut(&p.ppid) {
                        parent.post(SIGCHLD);
                    }
                    return true;
                }
                Default_::Terminate => {
                    self.exit(p, sig as i32);
                    return true;
                }
            }
        }
    }

    fn enter_handler(&mut self, p: &mut Proc, sig: u32, action: Action) {
        if p.state == State::Blocked {
            // A blocked call either restarts after the handler or fails with EINTR.
            let nr = p.cpu.regs[17];
            let restartable = !matches!(nr, 72 | 73 | 101 | 115 | 133 | 137);
            if !(restartable && action.flags & SA_RESTART != 0) {
                p.cpu.regs[10] = (-(sys::EINTR)) as u64;
                p.cpu.pc += 4;
            }
            p.state = State::Ready;
            p.deadline = None;
            p.waiting_vfork = false;
        }
        let old = p.saved_mask.take().unwrap_or(p.mask);
        p.mask |= action.mask;
        if action.flags & SA_NODEFER == 0 {
            p.mask |= bit(sig);
        }
        if action.flags & SA_RESETHAND != 0 {
            p.actions[sig as usize] = Action::default();
        }
        push_frame(&mut p.cpu, sig, action, old);
    }

    fn release_vfork(&mut self, p: &mut Proc) {
        if let Some(parent) = p.vfork_parent.take() {
            if let Some(parent) = self.procs.get_mut(&parent) {
                parent.waiting_vfork = false;
            }
        }
    }

    fn wake_futex(&mut self, tgid: i32, addr: u64, mut count: u64) -> i64 {
        let mut woken = 0;
        for t in self.procs.values_mut().filter(|t| t.tgid == tgid) {
            if count == 0 {
                break;
            }
            if let Some((a, w @ false)) = t.futex.as_mut().map(|f| (f.0, &mut f.1)) {
                if a == addr {
                    *w = true;
                    count -= 1;
                    woken += 1;
                }
            }
        }
        woken
    }

    /// End every other thread of `p`'s process; `p` becomes its sole leader.
    fn end_other_threads(&mut self, p: &mut Proc) {
        if p.group.is_none() && p.pid == p.tgid {
            return;
        }
        if let Some(leader) = self.procs.remove(&p.tgid) {
            p.ppid = leader.ppid;
            p.vfork_parent = leader.vfork_parent;
        }
        let tgid = p.tgid;
        self.procs.retain(|_, t| t.tgid != tgid);
        p.pid = tgid;
        p.group = None;
        p.clear_tid = 0;
    }

    /// End only the calling thread.
    fn exit_thread(&mut self, p: &mut Proc, status: i32) {
        if p.pid == p.tgid {
            return self.exit(p, status);
        }
        if p.clear_tid != 0 {
            p.cpu.mem.store_u32(p.clear_tid, 0);
            self.wake_futex(p.tgid, p.clear_tid, 1);
        }
        p.state = State::Zombie(0);
    }

    /// Turn the whole process into a zombie with the given `wait` status.
    fn exit(&mut self, p: &mut Proc, status: i32) {
        self.end_other_threads(p);
        self.release_vfork(p);
        p.state = State::Zombie(status);
        p.fds.clear();
        p.cpu.mem = mem::Mem::new();
        if p.pid == INIT_PID {
            self.exit_code = if status & 0x7f == 0 { status >> 8 } else { 128 + (status & 0x7f) };
        }
        let pid = p.pid;
        let mut dead = Vec::new();
        for child in self.procs.values_mut().filter(|c| c.ppid == pid) {
            child.ppid = 1;
            if matches!(child.state, State::Zombie(_)) {
                dead.push(child.pid);
            }
        }
        for d in dead {
            self.procs.remove(&d);
        }
        if let Some(parent) = self.procs.get_mut(&p.ppid) {
            // An explicitly ignored SIGCHLD means children are never waited for.
            let ignored = match &parent.group {
                Some(g) => g.borrow().actions.get(SIGCHLD as usize).is_some_and(|a| a.handler == SIG_IGN),
                None => parent.actions[SIGCHLD as usize].handler == SIG_IGN,
            };
            if ignored {
                p.ppid = 1;
            }
            parent.post(SIGCHLD);
        }
    }

    fn write_file(&mut self, file: &OpenFile, data: &[u8]) {
        match &file.kind {
            Kind::Tty => self.tty.write(data),
            Kind::Pipe(end) if end.write => end.pipe.borrow_mut().buf.extend(data),
            Kind::Duplex(_, end) => end.pipe.borrow_mut().buf.extend(data),
            Kind::Capture(out) => {
                let mut out = out.borrow_mut();
                let room = (16usize << 20).saturating_sub(out.len());
                out.extend_from_slice(&data[..data.len().min(room)]);
            }
            Kind::File(f) => {
                use std::io::{Seek, Write};
                let mut f = f;
                if file.flags.get() & sys::O_APPEND != 0 {
                    let _ = f.seek(std::io::SeekFrom::End(0));
                }
                let _ = f.write_all(data);
            }
            _ => {}
        }
    }
}
