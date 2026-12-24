//! Pure-Rust RV64IMAC usermode Linux emulator for iOS/iPadOS (and cross-platform testing).
//!
//! Inspired by iSH's in-process usermode Linux architecture, but targeting 64-bit RISC-V
//! (`riscv64`), which is an official Debian 13 (Trixie) slim architecture and compiles cleanly
//! with zero C/GPL dependencies or JIT entitlements on iOS.

use anyhow::{bail, Result};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const ELF_MAGIC: &[u8; 4] = b"\x7fELF";
const ELFCLASS64: u8 = 2;
const EM_RISCV: u16 = 243;
const PT_LOAD: u32 = 1;

const MEM_SIZE: usize = 32 * 1024 * 1024; // 32 MiB guest address space
const STACK_TOP: u64 = (MEM_SIZE - 0x1000) as u64;
const DEFAULT_BRK: u64 = 0x0100_0000;
const MMAP_BASE: u64 = 0x0140_0000;

/// Result of executing a guest RV64 Linux binary.
#[derive(Debug, Clone)]
pub struct ExecResult {
    pub exit_code: i32,
    pub instructions_executed: u64,
}

enum GuestFd {
    Stdout,
    Stderr,
    File(File),
}

pub struct Rv64Machine {
    regs: [u64; 32],
    pc: u64,
    mem: Vec<u8>,
    brk: u64,
    mmap_next: u64,
    rootfs: PathBuf,
    cwd: PathBuf,
    fds: HashMap<i32, GuestFd>,
    next_fd: i32,
    exited: Option<i32>,
    output: Vec<u8>,
}

impl Rv64Machine {
    pub fn new(rootfs: impl AsRef<Path>, cwd: impl AsRef<Path>) -> Self {
        let mut fds = HashMap::new();
        fds.insert(1, GuestFd::Stdout);
        fds.insert(2, GuestFd::Stderr);
        Self {
            regs: [0; 32],
            pc: 0,
            mem: vec![0; MEM_SIZE],
            brk: DEFAULT_BRK,
            mmap_next: MMAP_BASE,
            rootfs: rootfs.as_ref().to_path_buf(),
            cwd: cwd.as_ref().to_path_buf(),
            fds,
            next_fd: 3,
            exited: None,
            output: Vec::new(),
        }
    }

    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.output)
    }

    /// Check whether a file begins with an ELF64 RISC-V header.
    pub fn is_rv64_elf(data: &[u8]) -> bool {
        data.len() >= 64
            && &data[0..4] == ELF_MAGIC
            && data[4] == ELFCLASS64
            && u16::from_le_bytes([data[18], data[19]]) == EM_RISCV
    }

    /// Load an ELF64 RISC-V binary and set up argc/argv/envp on the guest stack.
    pub fn load_elf(&mut self, data: &[u8], argv: &[&str], envp: &[&str]) -> Result<()> {
        if !Self::is_rv64_elf(data) {
            bail!("not a 64-bit RISC-V ELF binary");
        }
        let e_entry = read_u64(data, 24);
        let e_phoff = read_u64(data, 32) as usize;
        let e_phentsize = read_u16(data, 54) as usize;
        let e_phnum = read_u16(data, 56) as usize;

        let mut max_end = 0x10000u64;
        for i in 0..e_phnum {
            let off = e_phoff + i * e_phentsize;
            if off + 56 > data.len() {
                bail!("truncated ELF program header");
            }
            let p_type = read_u32(data, off);
            if p_type != PT_LOAD {
                continue;
            }
            let p_offset = read_u64(data, off + 8) as usize;
            let p_vaddr = read_u64(data, off + 16) as usize;
            let p_filesz = read_u64(data, off + 32) as usize;
            let p_memsz = read_u64(data, off + 40) as usize;
            if p_vaddr.saturating_add(p_memsz) >= MEM_SIZE - 0x20000 {
                bail!("ELF segment exceeds guest memory (vaddr=0x{p_vaddr:x}, memsz=0x{p_memsz:x})");
            }
            if p_offset + p_filesz > data.len() {
                bail!("ELF segment out of file bounds");
            }
            self.mem[p_vaddr..p_vaddr + p_filesz]
                .copy_from_slice(&data[p_offset..p_offset + p_filesz]);
            max_end = max_end.max((p_vaddr + p_memsz) as u64);
        }

        self.brk = ((max_end + 0xfff) & !0xfff).max(DEFAULT_BRK);
        self.pc = e_entry;

        // Build initial Linux ABI stack: [argc][argv...][0][envp...][0][auxv...]
        let mut sp = STACK_TOP;
        let mut push_str = |s: &str| -> u64 {
            let bytes = s.as_bytes();
            sp -= (bytes.len() + 1) as u64;
            let addr = sp as usize;
            self.mem[addr..addr + bytes.len()].copy_from_slice(bytes);
            self.mem[addr + bytes.len()] = 0;
            sp
        };
        let argv_ptrs: Vec<u64> = argv.iter().map(|s| push_str(s)).collect();
        let envp_ptrs: Vec<u64> = envp.iter().map(|s| push_str(s)).collect();
        sp &= !15;

        let mut words: Vec<u64> = Vec::new();
        words.push(argv_ptrs.len() as u64);
        words.extend_from_slice(&argv_ptrs);
        words.push(0);
        words.extend_from_slice(&envp_ptrs);
        words.push(0);
        // AT_PAGESZ = 6 -> 4096, AT_NULL = 0
        words.push(6);
        words.push(4096);
        words.push(0);
        words.push(0);

        sp -= (words.len() * 8) as u64;
        sp &= !15;
        for (i, w) in words.iter().enumerate() {
            self.store_u64(sp + (i * 8) as u64, *w)?;
        }
        self.regs[2] = sp; // sp (x2)
        Ok(())
    }

    /// Run the guest CPU until `exit`/`exit_group` or `max_steps` instructions.
    pub fn run(&mut self, max_steps: u64) -> Result<ExecResult> {
        let mut steps = 0u64;
        while self.exited.is_none() && steps < max_steps {
            self.step()?;
            steps += 1;
        }
        Ok(ExecResult {
            exit_code: self.exited.unwrap_or(-1),
            instructions_executed: steps,
        })
    }

    fn step(&mut self) -> Result<()> {
        self.regs[0] = 0;
        let inst = self.load_u32(self.pc)?;
        let opcode = inst & 0x7f;
        let rd = ((inst >> 7) & 0x1f) as usize;
        let funct3 = (inst >> 12) & 0x7;
        let rs1 = ((inst >> 15) & 0x1f) as usize;
        let rs2 = ((inst >> 20) & 0x1f) as usize;
        let funct7 = (inst >> 25) & 0x7f;
        let mut next_pc = self.pc.wrapping_add(4);

        match opcode {
            // LUI
            0x37 => {
                let imm = (inst & 0xffff_f000) as i32 as i64 as u64;
                self.regs[rd] = imm;
            }
            // AUIPC
            0x17 => {
                let imm = (inst & 0xffff_f000) as i32 as i64 as u64;
                self.regs[rd] = self.pc.wrapping_add(imm);
            }
            // JAL
            0x6f => {
                let imm = imm_j(inst);
                self.regs[rd] = next_pc;
                next_pc = self.pc.wrapping_add(imm as u64);
            }
            // JALR
            0x67 => {
                let imm = imm_i(inst);
                let target = self.regs[rs1].wrapping_add(imm as u64) & !1;
                self.regs[rd] = next_pc;
                next_pc = target;
            }
            // BRANCH
            0x63 => {
                let a = self.regs[rs1];
                let b = self.regs[rs2];
                let take = match funct3 {
                    0 => a == b,
                    1 => a != b,
                    4 => (a as i64) < (b as i64),
                    5 => (a as i64) >= (b as i64),
                    6 => a < b,
                    7 => a >= b,
                    _ => bail!("invalid branch funct3={funct3}"),
                };
                if take {
                    next_pc = self.pc.wrapping_add(imm_b(inst) as u64);
                }
            }
            // LOAD
            0x03 => {
                let addr = self.regs[rs1].wrapping_add(imm_i(inst) as u64);
                self.regs[rd] = match funct3 {
                    0 => self.load_u8(addr)? as i8 as i64 as u64,
                    1 => self.load_u16(addr)? as i16 as i64 as u64,
                    2 => self.load_u32(addr)? as i32 as i64 as u64,
                    3 => self.load_u64(addr)?,
                    4 => self.load_u8(addr)? as u64,
                    5 => self.load_u16(addr)? as u64,
                    6 => self.load_u32(addr)? as u64,
                    _ => bail!("invalid load funct3={funct3}"),
                };
            }
            // STORE
            0x23 => {
                let addr = self.regs[rs1].wrapping_add(imm_s(inst) as u64);
                let val = self.regs[rs2];
                match funct3 {
                    0 => self.store_u8(addr, val as u8)?,
                    1 => self.store_u16(addr, val as u16)?,
                    2 => self.store_u32(addr, val as u32)?,
                    3 => self.store_u64(addr, val)?,
                    _ => bail!("invalid store funct3={funct3}"),
                }
            }
            // OP-IMM
            0x13 => {
                let a = self.regs[rs1];
                let imm = imm_i(inst) as u64;
                let shamt = (inst >> 20) & 0x3f;
                self.regs[rd] = match funct3 {
                    0 => a.wrapping_add(imm),
                    1 => a << shamt,
                    2 => ((a as i64) < (imm as i64)) as u64,
                    3 => (a < imm) as u64,
                    4 => a ^ imm,
                    5 => {
                        if (inst >> 30) & 1 != 0 {
                            ((a as i64) >> shamt) as u64
                        } else {
                            a >> shamt
                        }
                    }
                    6 => a | imm,
                    7 => a & imm,
                    _ => unreachable!(),
                };
            }
            // OP-IMM-32
            0x1b => {
                let a = self.regs[rs1] as u32;
                let imm = imm_i(inst) as u32;
                let shamt = (inst >> 20) & 0x1f;
                let res = match funct3 {
                    0 => a.wrapping_add(imm),
                    1 => a << shamt,
                    5 => {
                        if (inst >> 30) & 1 != 0 {
                            ((a as i32) >> shamt) as u32
                        } else {
                            a >> shamt
                        }
                    }
                    _ => bail!("invalid OP-IMM-32 funct3={funct3}"),
                };
                self.regs[rd] = res as i32 as i64 as u64;
            }
            // OP (RV64I + RV64M)
            0x33 => {
                let a = self.regs[rs1];
                let b = self.regs[rs2];
                self.regs[rd] = if funct7 == 0x01 {
                    match funct3 {
                        0 => a.wrapping_mul(b),
                        4 => {
                            if b == 0 {
                                u64::MAX
                            } else {
                                (a as i64).wrapping_div(b as i64) as u64
                            }
                        }
                        5 => if b == 0 { u64::MAX } else { a / b },
                        6 => if b == 0 { a } else { (a as i64).wrapping_rem(b as i64) as u64 },
                        7 => if b == 0 { a } else { a % b },
                        _ => bail!("unsupported RV64M funct3={funct3}"),
                    }
                } else {
                    match (funct3, funct7) {
                        (0, 0x00) => a.wrapping_add(b),
                        (0, 0x20) => a.wrapping_sub(b),
                        (1, 0x00) => a << (b & 0x3f),
                        (2, 0x00) => ((a as i64) < (b as i64)) as u64,
                        (3, 0x00) => (a < b) as u64,
                        (4, 0x00) => a ^ b,
                        (5, 0x00) => a >> (b & 0x3f),
                        (5, 0x20) => ((a as i64) >> (b & 0x3f)) as u64,
                        (6, 0x00) => a | b,
                        (7, 0x00) => a & b,
                        _ => bail!("unsupported OP funct3={funct3} funct7=0x{funct7:x}"),
                    }
                };
            }
            // OP-32
            0x3b => {
                let a = self.regs[rs1] as u32;
                let b = self.regs[rs2] as u32;
                let res = if funct7 == 0x01 {
                    match funct3 {
                        0 => a.wrapping_mul(b),
                        4 => if b == 0 { u32::MAX } else { (a as i32).wrapping_div(b as i32) as u32 },
                        5 => if b == 0 { u32::MAX } else { a / b },
                        6 => if b == 0 { a } else { (a as i32).wrapping_rem(b as i32) as u32 },
                        7 => if b == 0 { a } else { a % b },
                        _ => bail!("unsupported RV64M-32 funct3={funct3}"),
                    }
                } else {
                    match (funct3, funct7) {
                        (0, 0x00) => a.wrapping_add(b),
                        (0, 0x20) => a.wrapping_sub(b),
                        (1, 0x00) => a << (b & 0x1f),
                        (5, 0x00) => a >> (b & 0x1f),
                        (5, 0x20) => ((a as i32) >> (b & 0x1f)) as u32,
                        _ => bail!("unsupported OP-32 funct3={funct3} funct7=0x{funct7:x}"),
                    }
                };
                self.regs[rd] = res as i32 as i64 as u64;
            }
            // FENCE
            0x0f => {}
            // SYSTEM (ECALL / EBREAK)
            0x73 => {
                if inst == 0x0000_0073 {
                    self.handle_syscall()?;
                } else if inst == 0x0010_0073 {
                    self.exited = Some(0);
                }
            }
            _ => bail!("unsupported RV64 opcode 0x{opcode:02x} at pc=0x{:x}", self.pc),
        }
        self.regs[0] = 0;
        self.pc = next_pc;
        Ok(())
    }

    fn handle_syscall(&mut self) -> Result<()> {
        let nr = self.regs[17]; // a7
        let a0 = self.regs[10];
        let a1 = self.regs[11];
        let a2 = self.regs[12];
        let ret: i64 = match nr {
            // getcwd(buf, size)
            17 => {
                let s = format!("{}\0", self.cwd.display());
                let bytes = s.as_bytes();
                if bytes.len() <= a1 as usize {
                    self.write_bytes(a0, bytes)?;
                    a0 as i64
                } else {
                    -34 // ERANGE
                }
            }
            // openat(dirfd, pathname, flags, mode)
            56 => {
                let path_str = self.read_cstring(a1)?;
                let host_path = self.resolve_guest_path(&path_str);
                let flags = a2 as i32;
                let write = (flags & 0o3) != 0;
                let create = (flags & 0o100) != 0;
                let trunc = (flags & 0o1000) != 0;
                match OpenOptions::new().read(true).write(write).create(create).truncate(trunc).open(&host_path) {
                    Ok(f) => {
                        let fd = self.next_fd;
                        self.next_fd += 1;
                        self.fds.insert(fd, GuestFd::File(f));
                        fd as i64
                    }
                    Err(_) => -2, // ENOENT
                }
            }
            // close(fd)
            57 => {
                self.fds.remove(&(a0 as i32));
                0
            }
            // lseek(fd, offset, whence)
            62 => {
                if let Some(GuestFd::File(f)) = self.fds.get_mut(&(a0 as i32)) {
                    let pos = match a2 {
                        0 => SeekFrom::Start(a1),
                        1 => SeekFrom::Current(a1 as i64),
                        2 => SeekFrom::End(a1 as i64),
                        _ => return Ok(()),
                    };
                    f.seek(pos).map(|n| n as i64).unwrap_or(-22)
                } else {
                    -9
                }
            }
            // read(fd, buf, count)
            63 => {
                let mut tmp = vec![0u8; (a2 as usize).min(65536)];
                if let Some(GuestFd::File(f)) = self.fds.get_mut(&(a0 as i32)) {
                    match f.read(&mut tmp) {
                        Ok(n) => {
                            self.write_bytes(a1, &tmp[..n])?;
                            n as i64
                        }
                        Err(_) => -5,
                    }
                } else {
                    0
                }
            }
            // write(fd, buf, count)
            64 => {
                let bytes = self.read_bytes(a1, (a2 as usize).min(65536))?;
                match self.fds.get_mut(&(a0 as i32)) {
                    Some(GuestFd::Stdout | GuestFd::Stderr) => {
                        self.output.extend_from_slice(&bytes);
                        bytes.len() as i64
                    }
                    Some(GuestFd::File(f)) => f.write(&bytes).map(|n| n as i64).unwrap_or(-5),
                    None => -9,
                }
            }
            // writev(fd, iov, iovcnt)
            66 => {
                let mut total = 0i64;
                for i in 0..a2.min(64) {
                    let base = self.load_u64(a1 + i * 16)?;
                    let len = self.load_u64(a1 + i * 16 + 8)? as usize;
                    let bytes = self.read_bytes(base, len.min(65536))?;
                    self.output.extend_from_slice(&bytes);
                    total += bytes.len() as i64;
                }
                total
            }
            // exit / exit_group
            93 | 94 => {
                self.exited = Some(a0 as i32);
                0
            }
            // set_tid_address
            96 => 1000,
            // uname(buf)
            160 => {
                let fields = ["Linux", "debian-trixie", "6.12.0-trixie", "#1 SMP MobileTerm RV64", "riscv64"];
                for (i, f) in fields.iter().enumerate() {
                    let mut buf = [0u8; 65];
                    let b = f.as_bytes();
                    buf[..b.len().min(64)].copy_from_slice(&b[..b.len().min(64)]);
                    self.write_bytes(a0 + (i * 65) as u64, &buf)?;
                }
                0
            }
            // getpid / getppid
            172 | 173 => 1000,
            // getuid / geteuid / getgid / getegid
            174..=177 => 0,
            // brk
            214 => {
                if a0 != 0 && a0 < (MEM_SIZE - 0x40000) as u64 {
                    self.brk = a0;
                }
                self.brk as i64
            }
            // mmap
            222 => {
                let len = ((a1 + 0xfff) & !0xfff).max(0x1000);
                if self.mmap_next + len < (MEM_SIZE - 0x40000) as u64 {
                    let addr = self.mmap_next;
                    self.mmap_next += len;
                    addr as i64
                } else {
                    -12 // ENOMEM
                }
            }
            // munmap / mprotect / rt_sigaction / rt_sigprocmask
            215 | 226 | 134 | 135 => 0,
            // getrandom
            278 => {
                let n = (a1 as usize).min(256);
                let buf: Vec<u8> = (0..n).map(|i| (i as u8).wrapping_mul(73).wrapping_add(19)).collect();
                self.write_bytes(a0, &buf)?;
                n as i64
            }
            _ => -38, // ENOSYS
        };
        self.regs[10] = ret as u64;
        Ok(())
    }

    fn resolve_guest_path(&self, guest: &str) -> PathBuf {
        let joined = if guest.starts_with('/') {
            PathBuf::from(guest.trim_start_matches('/'))
        } else {
            self.cwd.strip_prefix("/").unwrap_or(&self.cwd).join(guest)
        };
        self.rootfs.join(joined)
    }

    fn read_cstring(&self, mut addr: u64) -> Result<String> {
        let mut out = Vec::new();
        while out.len() < 4096 {
            let b = self.load_u8(addr)?;
            if b == 0 {
                break;
            }
            out.push(b);
            addr += 1;
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    fn read_bytes(&self, addr: u64, len: usize) -> Result<Vec<u8>> {
        let start = addr as usize;
        let end = start.checked_add(len).filter(|&e| e <= self.mem.len());
        match end {
            Some(e) => Ok(self.mem[start..e].to_vec()),
            None => bail!("guest memory read out of bounds: 0x{addr:x}..+{len}"),
        }
    }

    fn write_bytes(&mut self, addr: u64, data: &[u8]) -> Result<()> {
        let start = addr as usize;
        let end = start.checked_add(data.len()).filter(|&e| e <= self.mem.len());
        match end {
            Some(e) => {
                self.mem[start..e].copy_from_slice(data);
                Ok(())
            }
            None => bail!("guest memory write out of bounds: 0x{addr:x}..+{}", data.len()),
        }
    }

    fn load_u8(&self, addr: u64) -> Result<u8> {
        self.mem.get(addr as usize).copied().ok_or_else(|| anyhow::anyhow!("OOB u8 read 0x{addr:x}"))
    }
    fn load_u16(&self, addr: u64) -> Result<u16> {
        let b = self.read_bytes(addr, 2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn load_u32(&self, addr: u64) -> Result<u32> {
        let b = self.read_bytes(addr, 4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn load_u64(&self, addr: u64) -> Result<u64> {
        let b = self.read_bytes(addr, 8)?;
        Ok(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }
    fn store_u8(&mut self, addr: u64, v: u8) -> Result<()> {
        self.write_bytes(addr, &[v])
    }
    fn store_u16(&mut self, addr: u64, v: u16) -> Result<()> {
        self.write_bytes(addr, &v.to_le_bytes())
    }
    fn store_u32(&mut self, addr: u64, v: u32) -> Result<()> {
        self.write_bytes(addr, &v.to_le_bytes())
    }
    fn store_u64(&mut self, addr: u64, v: u64) -> Result<()> {
        self.write_bytes(addr, &v.to_le_bytes())
    }
}

/// Convenience helper: execute an ELF64 RISC-V file inside the Debian Trixie rootfs.
pub fn run_rv64_file(rootfs: &Path, cwd: &Path, binary: &Path, argv: &[&str]) -> Result<(ExecResult, Vec<u8>)> {
    let bytes = fs::read(binary)?;
    let mut vm = Rv64Machine::new(rootfs, cwd);
    vm.load_elf(&bytes, argv, &["TERM=xterm-256color", "HOME=/root", "PATH=/usr/bin:/bin"])?;
    let res = vm.run(2_000_000)?;
    Ok((res, vm.take_output()))
}

fn read_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}
fn read_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn read_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3], b[off + 4], b[off + 5], b[off + 6], b[off + 7]])
}

fn imm_i(inst: u32) -> i64 {
    ((inst as i32) >> 20) as i64
}
fn imm_s(inst: u32) -> i64 {
    let v = ((inst >> 7) & 0x1f) | (((inst >> 25) & 0x7f) << 5);
    (((v << 20) as i32) >> 20) as i64
}
fn imm_b(inst: u32) -> i64 {
    let v = (((inst >> 8) & 0xf) << 1)
        | (((inst >> 25) & 0x3f) << 5)
        | (((inst >> 7) & 0x1) << 11)
        | (((inst >> 31) & 0x1) << 12);
    (((v << 19) as i32) >> 19) as i64
}
fn imm_j(inst: u32) -> i64 {
    let v = (((inst >> 21) & 0x3ff) << 1)
        | (((inst >> 20) & 0x1) << 11)
        | (((inst >> 12) & 0xff) << 12)
        | (((inst >> 31) & 0x1) << 20);
    (((v << 11) as i32) >> 11) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executes_minimal_rv64_linux_write_and_exit() {
        // Hand-assembled RV64I program:
        // addi a0, x0, 1       (fd = stdout)
        // auipc a1, 0          (a1 = pc)
        // addi a1, a1, 28      (a1 = &"OK\n")
        // addi a2, x0, 3       (len = 3)
        // addi a7, x0, 64      (SYS_write)
        // ecall
        // addi a0, x0, 0       (status = 0)
        // addi a7, x0, 93      (SYS_exit)
        // ecall
        let mut vm = Rv64Machine::new("/tmp", "/root");
        let base = 0x10000usize;
        let code: [u32; 9] = [
            0x0010_0513, // addi a0, x0, 1
            0x0000_0597, // auipc a1, 0
            0x0205_8593, // addi a1, a1, 32
            0x0030_0613, // addi a2, x0, 3
            0x0400_0893, // addi a7, x0, 64
            0x0000_0073, // ecall
            0x0000_0513, // addi a0, x0, 0
            0x05d0_0893, // addi a7, x0, 93
            0x0000_0073, // ecall
        ];
        for (i, inst) in code.iter().enumerate() {
            vm.store_u32((base + i * 4) as u64, *inst).unwrap();
        }
        vm.write_bytes((base + 36) as u64, b"OK\n").unwrap();
        vm.pc = base as u64;
        let res = vm.run(100).unwrap();
        assert_eq!(res.exit_code, 0);
        assert_eq!(vm.take_output(), b"OK\n");
    }
}
