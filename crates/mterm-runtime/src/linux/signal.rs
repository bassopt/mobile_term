//! Signal dispositions and the riscv64 `rt_sigframe`.

use super::cpu::Cpu;
use super::elf::SIGRETURN_ADDR;

pub const SIGKILL: u32 = 9;
pub const SIGSEGV: u32 = 11;
pub const SIGPIPE: u32 = 13;
pub const SIGCHLD: u32 = 17;
pub const SIGCONT: u32 = 18;
pub const SIGSTOP: u32 = 19;
pub const SIGTTIN: u32 = 21;
pub const SIGTTOU: u32 = 22;
pub const SIGURG: u32 = 23;
pub const SIGWINCH: u32 = 28;

pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;
pub const SA_NODEFER: u64 = 0x4000_0000;
pub const SA_RESTART: u64 = 0x1000_0000;
pub const SA_RESETHAND: u64 = 0x8000_0000;

#[derive(Debug, Clone, Copy, Default)]
pub struct Action {
    pub handler: u64,
    pub flags: u64,
    pub mask: u64,
}

pub fn bit(sig: u32) -> u64 {
    1u64 << (sig - 1)
}

pub const UNMASKABLE: u64 = (1 << (SIGKILL - 1)) | (1 << (SIGSTOP - 1));

#[derive(Debug, PartialEq, Eq)]
pub enum Default_ {
    Ignore,
    Stop,
    Terminate,
}

pub fn default_action(sig: u32) -> Default_ {
    match sig {
        SIGCHLD | SIGURG | SIGWINCH | SIGCONT => Default_::Ignore,
        SIGSTOP | 20 | SIGTTIN | SIGTTOU => Default_::Stop,
        _ => Default_::Terminate,
    }
}

const SIGINFO: u64 = 128;
/// `ucontext` up to the 16-byte aligned `sigcontext`.
const MCONTEXT: u64 = SIGINFO + 176;
const FPREGS: u64 = MCONTEXT + 32 * 8;
const FRAME: u64 = FPREGS + 528;

/// Redirect the CPU into a handler, saving its state on the guest stack.
pub fn push_frame(cpu: &mut Cpu, sig: u32, action: Action, old_mask: u64) {
    let sp = (cpu.regs[2] - FRAME) & !15;
    cpu.mem.zero_range(sp, FRAME);
    cpu.mem.store_u32(sp, sig);
    cpu.mem.store_u64(sp + SIGINFO + 40, old_mask);
    cpu.mem.store_u64(sp + MCONTEXT, cpu.pc);
    for i in 1..32 {
        cpu.mem.store_u64(sp + MCONTEXT + i as u64 * 8, cpu.regs[i]);
    }
    for i in 0..32 {
        cpu.mem.store_u64(sp + FPREGS + i as u64 * 8, cpu.fregs[i]);
    }
    cpu.mem.store_u32(sp + FPREGS + 256, cpu.fcsr);
    cpu.regs[1] = SIGRETURN_ADDR;
    cpu.regs[2] = sp;
    cpu.regs[10] = sig as u64;
    cpu.regs[11] = sp;
    cpu.regs[12] = sp + SIGINFO;
    cpu.pc = action.handler;
}

/// Undo [`push_frame`]; returns the signal mask to restore.
pub fn pop_frame(cpu: &mut Cpu) -> u64 {
    let sp = cpu.regs[2];
    let mask = cpu.mem.load_u64(sp + SIGINFO + 40);
    cpu.pc = cpu.mem.load_u64(sp + MCONTEXT);
    for i in 1..32 {
        cpu.regs[i] = cpu.mem.load_u64(sp + MCONTEXT + i as u64 * 8);
    }
    for i in 0..32 {
        cpu.fregs[i] = cpu.mem.load_u64(sp + FPREGS + i as u64 * 8);
    }
    cpu.fcsr = cpu.mem.load_u32(sp + FPREGS + 256);
    mask
}
