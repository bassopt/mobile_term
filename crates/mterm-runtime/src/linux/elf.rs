//! ELF64 loading and the initial process stack.

use super::cpu::Cpu;
use super::mem::Mem;
use crate::vfs;
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::Path;

const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
const PT_PHDR: u32 = 6;
const PIE_BASE: u64 = 0x0040_0000;
const INTERP_BASE: u64 = 0x2000_0000;
const STACK_TOP: u64 = 0x7fff_0000;
/// Loadable segments must end below the interpreter and well clear of `mmap`.
const MAX_SEGMENT_END: u64 = 0x1000_0000;
/// Signal handlers return here: `li a7, 139 (rt_sigreturn); ecall`.
pub const SIGRETURN_ADDR: u64 = 0x3000_0000;

pub struct Image {
    pub cpu: Cpu,
    pub brk: u64,
}

pub fn is_rv64_elf(data: &[u8]) -> bool {
    data.len() >= 64
        && &data[0..4] == b"\x7fELF"
        && data[4] == 2
        && u16::from_le_bytes([data[18], data[19]]) == 243
}

fn bytes<const N: usize>(data: &[u8], off: usize) -> Result<[u8; N]> {
    off.checked_add(N)
        .and_then(|end| data.get(off..end))
        .and_then(|s| s.try_into().ok())
        .context("truncated ELF file")
}
fn u16_at(d: &[u8], o: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(bytes(d, o)?))
}
fn u32_at(d: &[u8], o: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(bytes(d, o)?))
}
fn u64_at(d: &[u8], o: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(bytes(d, o)?))
}

struct Loaded {
    entry: u64,
    phdr: u64,
    phent: u64,
    phnum: u64,
    end: u64,
    interp: Option<String>,
}

fn load(mem: &mut Mem, data: &[u8], pie_base: u64) -> Result<Loaded> {
    if !is_rv64_elf(data) {
        bail!("not a 64-bit RISC-V ELF binary");
    }
    let bias = if u16_at(data, 16)? == 3 { pie_base } else { 0 };
    let phoff = u64_at(data, 32)? as usize;
    let phent = u16_at(data, 54)? as usize;
    let phnum = u16_at(data, 56)? as usize;
    let mut out = Loaded {
        entry: u64_at(data, 24)?.wrapping_add(bias),
        phdr: bias + phoff.min(u32::MAX as usize) as u64,
        phent: phent as u64,
        phnum: phnum as u64,
        end: bias + 0x10000,
        interp: None,
    };
    for i in 0..phnum {
        let off = phoff.checked_add(i * phent).context("bad program header offset")?;
        let kind = u32_at(data, off)?;
        let offset = u64_at(data, off.saturating_add(8))? as usize;
        let vaddr = u64_at(data, off.saturating_add(16))?;
        let filesz = u64_at(data, off.saturating_add(32))? as usize;
        let memsz = u64_at(data, off.saturating_add(40))?;
        let file = || offset.checked_add(filesz).and_then(|end| data.get(offset..end));
        match kind {
            PT_PHDR => out.phdr = vaddr.wrapping_add(bias),
            PT_INTERP => {
                let raw = file().context("interpreter path out of bounds")?;
                out.interp = Some(String::from_utf8_lossy(raw).trim_end_matches('\0').to_string());
            }
            PT_LOAD => {
                let seg = file().context("ELF segment out of file bounds")?;
                let dst = vaddr.wrapping_add(bias);
                let end = dst.checked_add(memsz.max(filesz as u64)).context("ELF segment overflow")?;
                let limit = if pie_base == INTERP_BASE { INTERP_BASE + MAX_SEGMENT_END } else { MAX_SEGMENT_END };
                if end > limit {
                    bail!("ELF segment outside the supported address range");
                }
                // BSS needs no work: unwritten memory reads as zero.
                mem.write_bytes(dst, seg);
                out.end = out.end.max(end);
                if offset == 0 && phoff < filesz {
                    out.phdr = dst + phoff as u64;
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Build a fresh address space for `data` with `argv`/`envp` on the stack.
pub fn exec(root: &Path, data: &[u8], argv: &[String], envp: &[String]) -> Result<Image> {
    let mut mem = Mem::new();
    let main = load(&mut mem, data, PIE_BASE)?;
    let mut pc = main.entry;
    let mut at_base = 0;
    if let Some(interp) = &main.interp {
        let host = vfs::host_path(root, "/", interp);
        let data = fs::read(&host)
            .with_context(|| format!("dynamic linker '{interp}' not found in rootfs"))?;
        let loaded = load(&mut mem, &data, INTERP_BASE)?;
        pc = loaded.entry;
        at_base = INTERP_BASE;
    }
    mem.store_u32(SIGRETURN_ADDR, 0x08b0_0893);
    mem.store_u32(SIGRETURN_ADDR + 4, 0x0000_0073);

    let total: usize = argv.iter().chain(envp).map(|s| s.len() + 9).sum();
    if total > 1 << 20 {
        bail!("argument list too long");
    }
    let mut sp = STACK_TOP;
    let mut push = |mem: &mut Mem, b: &[u8]| {
        sp -= b.len() as u64;
        mem.write_bytes(sp, b);
        sp
    };
    let mut random = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut random);
    let random_ptr = push(&mut mem, &random);
    let platform_ptr = push(&mut mem, b"riscv64\0");
    let mut strings = |mem: &mut Mem, list: &[String]| -> Vec<u64> {
        list.iter()
            .map(|s| {
                push(mem, &[0]);
                push(mem, s.as_bytes())
            })
            .collect()
    };
    let argv_ptrs = strings(&mut mem, argv);
    let envp_ptrs = strings(&mut mem, envp);
    let hwcap: u64 = b"IMAFDC".iter().map(|c| 1u64 << (c - b'A')).sum();
    let mut words = vec![argv_ptrs.len() as u64];
    words.extend(&argv_ptrs);
    words.push(0);
    words.extend(&envp_ptrs);
    words.push(0);
    for (k, v) in [
        (3, main.phdr),
        (4, main.phent),
        (5, main.phnum),
        (6, 4096),
        (7, at_base),
        (8, 0),
        (9, main.entry),
        (11, 0),
        (12, 0),
        (13, 0),
        (14, 0),
        (15, platform_ptr),
        (16, hwcap),
        (17, 100),
        (23, 0),
        (25, random_ptr),
        (0, 0),
    ] {
        words.push(k);
        words.push(v);
    }
    sp = (sp - (words.len() * 8) as u64) & !15;
    for (i, w) in words.iter().enumerate() {
        mem.store_u64(sp + i as u64 * 8, *w);
    }
    let mut cpu = Cpu::new(mem);
    cpu.pc = pc;
    cpu.regs[2] = sp;
    Ok(Image { cpu, brk: (main.end + 0xfff) & !0xfff })
}
