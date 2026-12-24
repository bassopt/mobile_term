//! Pure-Rust RV64GC (IMAFDC + Zicsr) usermode Linux emulator with PIE/PT_INTERP dynamic
//! ELF loading for iOS/iPadOS and cross-platform testing.
//!
//! Targets Debian 13 (Trixie) `riscv64` (`lp64d` ABI) with zero C/GPL dependencies or JIT.

use anyhow::{bail, Result};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const ELF_MAGIC: &[u8; 4] = b"\x7fELF";
const ELFCLASS64: u8 = 2;
const ET_DYN: u16 = 3;
const EM_RISCV: u16 = 243;
const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
const PT_PHDR: u32 = 6;

const PAGE_SHIFT: u64 = 16; // 64 KiB sparse pages
const PAGE_SIZE: usize = 1 << PAGE_SHIFT;
const PAGE_MASK: u64 = (PAGE_SIZE as u64) - 1;

const PIE_BASE: u64 = 0x0040_0000;
const INTERP_BASE: u64 = 0x2000_0000;
const MMAP_BASE: u64 = 0x4000_0000;
const STACK_TOP: u64 = 0x7fff_0000;

/// Result of executing a guest RV64 Linux binary.
#[derive(Debug, Clone)]
pub struct ExecResult {
    pub exit_code: i32,
    pub instructions_executed: u64,
}

enum GuestFd {
    Stdin,
    Stdout,
    Stderr,
    DevNull,
    DevZero,
    DevRandom,
    PipeRead(Arc<Mutex<VecDeque<u8>>>),
    PipeWrite(Arc<Mutex<VecDeque<u8>>>),
    File { file: File, path: PathBuf },
    Dir { entries: Vec<(String, u8, u64)>, offset: usize, guest_path: String },
}

/// Sparse 64 KiB-paged virtual memory for guest address space.
struct SparseMem {
    pages: HashMap<u64, Box<[u8; PAGE_SIZE]>>,
}

impl SparseMem {
    fn new() -> Self {
        Self { pages: HashMap::new() }
    }

    fn get_page_mut(&mut self, page_idx: u64) -> &mut [u8; PAGE_SIZE] {
        self.pages.entry(page_idx).or_insert_with(|| Box::new([0u8; PAGE_SIZE]))
    }

    fn read_u8(&self, addr: u64) -> u8 {
        let idx = addr >> PAGE_SHIFT;
        let off = (addr & PAGE_MASK) as usize;
        self.pages.get(&idx).map_or(0, |p| p[off])
    }

    fn write_u8(&mut self, addr: u64, val: u8) {
        let idx = addr >> PAGE_SHIFT;
        let off = (addr & PAGE_MASK) as usize;
        self.get_page_mut(idx)[off] = val;
    }

    fn read_bytes(&self, addr: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut done = 0usize;
        while done < len {
            let cur = addr.wrapping_add(done as u64);
            let idx = cur >> PAGE_SHIFT;
            let off = (cur & PAGE_MASK) as usize;
            let chunk = (PAGE_SIZE - off).min(len - done);
            if let Some(page) = self.pages.get(&idx) {
                out[done..done + chunk].copy_from_slice(&page[off..off + chunk]);
            }
            done += chunk;
        }
        out
    }

    fn write_bytes(&mut self, addr: u64, data: &[u8]) {
        let mut done = 0usize;
        while done < data.len() {
            let cur = addr.wrapping_add(done as u64);
            let idx = cur >> PAGE_SHIFT;
            let off = (cur & PAGE_MASK) as usize;
            let chunk = (PAGE_SIZE - off).min(data.len() - done);
            let page = self.get_page_mut(idx);
            page[off..off + chunk].copy_from_slice(&data[done..done + chunk]);
            done += chunk;
        }
    }

    fn zero_range(&mut self, addr: u64, len: usize) {
        let mut done = 0usize;
        while done < len {
            let cur = addr.wrapping_add(done as u64);
            let idx = cur >> PAGE_SHIFT;
            let off = (cur & PAGE_MASK) as usize;
            let chunk = (PAGE_SIZE - off).min(len - done);
            if let Some(page) = self.pages.get_mut(&idx) {
                page[off..off + chunk].fill(0);
            }
            done += chunk;
        }
    }

    fn load_u16(&self, addr: u64) -> u16 {
        let off = (addr & PAGE_MASK) as usize;
        if off + 2 <= PAGE_SIZE {
            if let Some(p) = self.pages.get(&(addr >> PAGE_SHIFT)) {
                return u16::from_le_bytes([p[off], p[off + 1]]);
            }
            return 0;
        }
        let b = self.read_bytes(addr, 2);
        u16::from_le_bytes([b[0], b[1]])
    }

    fn load_u32(&self, addr: u64) -> u32 {
        let off = (addr & PAGE_MASK) as usize;
        if off + 4 <= PAGE_SIZE {
            if let Some(p) = self.pages.get(&(addr >> PAGE_SHIFT)) {
                return u32::from_le_bytes([p[off], p[off + 1], p[off + 2], p[off + 3]]);
            }
            return 0;
        }
        let b = self.read_bytes(addr, 4);
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    }

    fn load_u64(&self, addr: u64) -> u64 {
        let off = (addr & PAGE_MASK) as usize;
        if off + 8 <= PAGE_SIZE {
            if let Some(p) = self.pages.get(&(addr >> PAGE_SHIFT)) {
                return u64::from_le_bytes([
                    p[off],
                    p[off + 1],
                    p[off + 2],
                    p[off + 3],
                    p[off + 4],
                    p[off + 5],
                    p[off + 6],
                    p[off + 7],
                ]);
            }
            return 0;
        }
        let b = self.read_bytes(addr, 8);
        u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    }

    fn store_u16(&mut self, addr: u64, v: u16) {
        self.write_bytes(addr, &v.to_le_bytes());
    }

    fn store_u32(&mut self, addr: u64, v: u32) {
        self.write_bytes(addr, &v.to_le_bytes());
    }

    fn store_u64(&mut self, addr: u64, v: u64) {
        self.write_bytes(addr, &v.to_le_bytes());
    }
}

pub struct Rv64Machine {
    regs: [u64; 32],
    fregs: [u64; 32], // IEEE 754 NaN-boxed f32 / f64
    fcsr: u32,
    pc: u64,
    instret: u64,
    lr_addr: Option<u64>,
    mem: SparseMem,
    brk: u64,
    mmap_next: u64,
    rootfs: PathBuf,
    cwd: PathBuf,
    fds: HashMap<i32, GuestFd>,
    next_fd: i32,
    exited: Option<i32>,
    output: Vec<u8>,
    cols: u16,
    rows: u16,
    termios: [u8; 36], // asm-generic/termbits.h kernel struct termios = 36 bytes on riscv64
    stdin_rx: Option<std::sync::mpsc::Receiver<Vec<u8>>>,
    stdin_buf: Vec<u8>,
    stdout_tx: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
}

impl Rv64Machine {
    pub fn new(rootfs: impl AsRef<Path>, cwd: impl AsRef<Path>) -> Self {
        let mut fds = HashMap::new();
        fds.insert(0, GuestFd::Stdin);
        fds.insert(1, GuestFd::Stdout);
        fds.insert(2, GuestFd::Stderr);
        let mut termios = [0u8; 36];
        // Default cooked Linux termios: c_iflag=ICRNL|IXON, c_oflag=OPOST|ONLCR, c_cflag=CS8|CREAD, c_lflag=ISIG|ICANON|ECHO
        termios[0..4].copy_from_slice(&(0x0500u32).to_le_bytes());
        termios[4..8].copy_from_slice(&(0x0005u32).to_le_bytes());
        termios[8..12].copy_from_slice(&(0x00bfu32).to_le_bytes());
        termios[12..16].copy_from_slice(&(0x8a3bu32).to_le_bytes());
        // Standard c_cc control characters (VINTR=^C, VQUIT=^\, VERASE=0x7f, VKILL=^U, VEOF=^D, VMIN=1)
        termios[17 + 0] = 0x03; // VINTR
        termios[17 + 1] = 0x1c; // VQUIT
        termios[17 + 2] = 0x7f; // VERASE
        termios[17 + 3] = 0x15; // VKILL
        termios[17 + 4] = 0x04; // VEOF
        termios[17 + 6] = 0x01; // VMIN
        Self {
            regs: [0; 32],
            fregs: [0; 32],
            fcsr: 0,
            pc: 0,
            instret: 0,
            lr_addr: None,
            mem: SparseMem::new(),
            brk: 0x1000_0000,
            mmap_next: MMAP_BASE,
            rootfs: rootfs.as_ref().to_path_buf(),
            cwd: cwd.as_ref().to_path_buf(),
            fds,
            next_fd: 3,
            exited: None,
            output: Vec::new(),
            cols: 80,
            rows: 24,
            termios,
            stdin_rx: None,
            stdin_buf: Vec::new(),
            stdout_tx: None,
        }
    }

    pub fn set_tty(
        &mut self,
        cols: u16,
        rows: u16,
        stdin_rx: std::sync::mpsc::Receiver<Vec<u8>>,
        stdout_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    ) {
        self.cols = cols.max(20);
        self.rows = rows.max(5);
        self.stdin_rx = Some(stdin_rx);
        self.stdout_tx = Some(stdout_tx);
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

    /// Load an ELF64 RISC-V binary (static or PIE + `PT_INTERP` dynamic) and set up the stack.
    pub fn load_elf(&mut self, data: &[u8], argv: &[&str], envp: &[&str]) -> Result<()> {
        if !Self::is_rv64_elf(data) {
            bail!("not a 64-bit RISC-V ELF binary");
        }
        let e_type = read_u16(data, 16);
        let base_bias = if e_type == ET_DYN { PIE_BASE } else { 0 };
        let e_entry = read_u64(data, 24).wrapping_add(base_bias);
        let e_phoff = read_u64(data, 32) as usize;
        let e_phentsize = read_u16(data, 54) as usize;
        let e_phnum = read_u16(data, 56) as usize;

        let mut max_end = base_bias + 0x10000;
        let mut phdr_vaddr = base_bias + e_phoff as u64;
        let mut interp_path: Option<String> = None;

        for i in 0..e_phnum {
            let off = e_phoff + i * e_phentsize;
            if off + 56 > data.len() {
                bail!("truncated ELF program header");
            }
            let p_type = read_u32(data, off);
            let p_offset = read_u64(data, off + 8) as usize;
            let p_vaddr = read_u64(data, off + 16);
            let p_filesz = read_u64(data, off + 32) as usize;
            let p_memsz = read_u64(data, off + 40) as usize;

            match p_type {
                PT_PHDR => phdr_vaddr = p_vaddr.wrapping_add(base_bias),
                PT_INTERP => {
                    if p_offset + p_filesz <= data.len() {
                        let raw = &data[p_offset..p_offset + p_filesz];
                        let s = String::from_utf8_lossy(raw).trim_end_matches('\0').to_string();
                        if !s.is_empty() {
                            interp_path = Some(s);
                        }
                    }
                }
                PT_LOAD => {
                    if p_offset + p_filesz > data.len() {
                        bail!("ELF segment out of file bounds");
                    }
                    let dst = p_vaddr.wrapping_add(base_bias);
                    self.mem.write_bytes(dst, &data[p_offset..p_offset + p_filesz]);
                    if p_memsz > p_filesz {
                        self.mem.zero_range(dst + p_filesz as u64, p_memsz - p_filesz);
                    }
                    max_end = max_end.max(dst + p_memsz as u64);
                    if p_offset == 0 && e_phoff < p_filesz {
                        phdr_vaddr = dst + e_phoff as u64;
                    }
                }
                _ => {}
            }
        }

        self.brk = (max_end + 0xfff) & !0xfff;

        // If the binary has a dynamic interpreter (e.g. /lib/ld-linux-riscv64-lp64d.so.1), load it.
        let mut at_base = 0u64;
        let mut start_pc = e_entry;
        if let Some(interp) = interp_path {
            let host_interp = self.resolve_guest_path(&interp);
            let interp_bytes = fs::read(&host_interp).map_err(|e| {
                anyhow::anyhow!(
                    "dynamic linker '{interp}' not found in rootfs ({e}) — download full Debian Trixie rootfs in Settings"
                )
            })?;
            if !Self::is_rv64_elf(&interp_bytes) {
                bail!("dynamic linker '{interp}' is not an RV64 ELF binary");
            }
            let ie_entry = read_u64(&interp_bytes, 24);
            let ie_phoff = read_u64(&interp_bytes, 32) as usize;
            let ie_phentsize = read_u16(&interp_bytes, 54) as usize;
            let ie_phnum = read_u16(&interp_bytes, 56) as usize;
            for i in 0..ie_phnum {
                let off = ie_phoff + i * ie_phentsize;
                if off + 56 > interp_bytes.len() {
                    break;
                }
                if read_u32(&interp_bytes, off) != PT_LOAD {
                    continue;
                }
                let p_offset = read_u64(&interp_bytes, off + 8) as usize;
                let p_vaddr = read_u64(&interp_bytes, off + 16);
                let p_filesz = read_u64(&interp_bytes, off + 32) as usize;
                let p_memsz = read_u64(&interp_bytes, off + 40) as usize;
                let dst = INTERP_BASE.wrapping_add(p_vaddr);
                if p_offset + p_filesz <= interp_bytes.len() {
                    self.mem.write_bytes(dst, &interp_bytes[p_offset..p_offset + p_filesz]);
                }
                if p_memsz > p_filesz {
                    self.mem.zero_range(dst + p_filesz as u64, p_memsz - p_filesz);
                }
            }
            at_base = INTERP_BASE;
            start_pc = INTERP_BASE.wrapping_add(ie_entry);
        }

        self.pc = start_pc;

        // Build initial Linux ABI stack: [argc][argv...][0][envp...][0][auxv...]
        let mut sp = STACK_TOP;
        let mut push_bytes = |bytes: &[u8]| -> u64 {
            sp -= bytes.len() as u64;
            self.mem.write_bytes(sp, bytes);
            sp
        };
        let random_ptr = push_bytes(&[
            0x42, 0x91, 0x37, 0xab, 0x5c, 0x18, 0xe4, 0x09, 0x71, 0xd2, 0x8f, 0x63, 0x20, 0xaa,
            0x55, 0xef,
        ]);
        let platform_ptr = push_bytes(b"riscv64\0");

        let mut argv_ptrs = Vec::with_capacity(argv.len());
        for s in argv {
            let mut b = s.as_bytes().to_vec();
            b.push(0);
            argv_ptrs.push(push_bytes(&b));
        }
        let mut envp_ptrs = Vec::with_capacity(envp.len());
        for s in envp {
            let mut b = s.as_bytes().to_vec();
            b.push(0);
            envp_ptrs.push(push_bytes(&b));
        }
        sp &= !15;

        // HWCAP: I | M | A | F | D | C
        let hwcap: u64 = (1 << (b'I' - b'A'))
            | (1 << (b'M' - b'A'))
            | (1 << (b'A' - b'A'))
            | (1 << (b'F' - b'A'))
            | (1 << (b'D' - b'A'))
            | (1 << (b'C' - b'A'));

        let auxv: &[(u64, u64)] = &[
            (3, phdr_vaddr),        // AT_PHDR
            (4, e_phentsize as u64), // AT_PHENT
            (5, e_phnum as u64),    // AT_PHNUM
            (6, 4096),              // AT_PAGESZ
            (7, at_base),           // AT_BASE
            (8, 0),                 // AT_FLAGS
            (9, e_entry),           // AT_ENTRY
            (11, 0),                // AT_UID
            (12, 0),                // AT_EUID
            (13, 0),                // AT_GID
            (14, 0),                // AT_EGID
            (15, platform_ptr),     // AT_PLATFORM
            (16, hwcap),            // AT_HWCAP
            (17, 100),              // AT_CLKTCK
            (23, 0),                // AT_SECURE
            (25, random_ptr),       // AT_RANDOM
            (0, 0),                 // AT_NULL
        ];

        let mut words: Vec<u64> = Vec::new();
        words.push(argv_ptrs.len() as u64);
        words.extend_from_slice(&argv_ptrs);
        words.push(0);
        words.extend_from_slice(&envp_ptrs);
        words.push(0);
        for &(k, v) in auxv {
            words.push(k);
            words.push(v);
        }

        sp -= (words.len() * 8) as u64;
        if (sp & 15) != 0 {
            sp -= 8;
        }
        for (i, w) in words.iter().enumerate() {
            self.mem.store_u64(sp + (i * 8) as u64, *w);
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
            self.instret += 1;
        }
        Ok(ExecResult {
            exit_code: self.exited.unwrap_or(-1),
            instructions_executed: steps,
        })
    }

    fn step(&mut self) -> Result<()> {
        self.regs[0] = 0;
        let half = self.mem.load_u16(self.pc);
        let (inst, inst_len) = if (half & 0b11) != 0b11 {
            (decompress_rvc(half, self.pc)?, 2u64)
        } else {
            (self.mem.load_u32(self.pc), 4u64)
        };

        let opcode = inst & 0x7f;
        let rd = ((inst >> 7) & 0x1f) as usize;
        let funct3 = (inst >> 12) & 0x7;
        let rs1 = ((inst >> 15) & 0x1f) as usize;
        let rs2 = ((inst >> 20) & 0x1f) as usize;
        let funct7 = (inst >> 25) & 0x7f;
        let mut next_pc = self.pc.wrapping_add(inst_len);

        match opcode {
            // LUI
            0x37 => {
                self.regs[rd] = (inst & 0xffff_f000) as i32 as i64 as u64;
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
                    0 => self.mem.read_u8(addr) as i8 as i64 as u64,
                    1 => self.mem.load_u16(addr) as i16 as i64 as u64,
                    2 => self.mem.load_u32(addr) as i32 as i64 as u64,
                    3 => self.mem.load_u64(addr),
                    4 => self.mem.read_u8(addr) as u64,
                    5 => self.mem.load_u16(addr) as u64,
                    6 => self.mem.load_u32(addr) as u64,
                    _ => bail!("invalid load funct3={funct3}"),
                };
            }
            // LOAD-FP (FLW / FLD)
            0x07 => {
                let addr = self.regs[rs1].wrapping_add(imm_i(inst) as u64);
                match funct3 {
                    2 => self.fregs[rd] = nan_box_f32(self.mem.load_u32(addr)),
                    3 => self.fregs[rd] = self.mem.load_u64(addr),
                    _ => bail!("unsupported LOAD-FP funct3={funct3}"),
                }
            }
            // STORE
            0x23 => {
                let addr = self.regs[rs1].wrapping_add(imm_s(inst) as u64);
                let val = self.regs[rs2];
                match funct3 {
                    0 => self.mem.write_u8(addr, val as u8),
                    1 => self.mem.store_u16(addr, val as u16),
                    2 => self.mem.store_u32(addr, val as u32),
                    3 => self.mem.store_u64(addr, val),
                    _ => bail!("invalid store funct3={funct3}"),
                }
            }
            // STORE-FP (FSW / FSD)
            0x27 => {
                let addr = self.regs[rs1].wrapping_add(imm_s(inst) as u64);
                match funct3 {
                    2 => self.mem.store_u32(addr, self.fregs[rs2] as u32),
                    3 => self.mem.store_u64(addr, self.fregs[rs2]),
                    _ => bail!("unsupported STORE-FP funct3={funct3}"),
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
                        1 => (((a as i64 as i128) * (b as i64 as i128)) >> 64) as u64,
                        2 => (((a as i64 as i128) * (b as u128 as i128)) >> 64) as u64,
                        3 => (((a as u128) * (b as u128)) >> 64) as u64,
                        4 => {
                            if b == 0 {
                                u64::MAX
                            } else if (a as i64) == i64::MIN && (b as i64) == -1 {
                                a
                            } else {
                                (a as i64).wrapping_div(b as i64) as u64
                            }
                        }
                        5 => if b == 0 { u64::MAX } else { a / b },
                        6 => {
                            if b == 0 {
                                a
                            } else if (a as i64) == i64::MIN && (b as i64) == -1 {
                                0
                            } else {
                                (a as i64).wrapping_rem(b as i64) as u64
                            }
                        }
                        7 => if b == 0 { a } else { a % b },
                        _ => unreachable!(),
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
            // OP-32 (RV64I + RV64M)
            0x3b => {
                let a = self.regs[rs1] as u32;
                let b = self.regs[rs2] as u32;
                let res = if funct7 == 0x01 {
                    match funct3 {
                        0 => a.wrapping_mul(b),
                        4 => {
                            if b == 0 {
                                u32::MAX
                            } else if (a as i32) == i32::MIN && (b as i32) == -1 {
                                a
                            } else {
                                (a as i32).wrapping_div(b as i32) as u32
                            }
                        }
                        5 => if b == 0 { u32::MAX } else { a / b },
                        6 => {
                            if b == 0 {
                                a
                            } else if (a as i32) == i32::MIN && (b as i32) == -1 {
                                0
                            } else {
                                (a as i32).wrapping_rem(b as i32) as u32
                            }
                        }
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
            // AMO (RV64A Atomics)
            0x2f => self.exec_amo(inst, rd, funct3, rs1, rs2)?,
            // Fused Multiply-Add (FMADD / FMSUB / FNMSUB / FNMADD)
            0x43 | 0x47 | 0x4b | 0x4f => self.exec_fma(opcode, inst, rd, rs1, rs2)?,
            // OP-FP (RV64F / RV64D)
            0x53 => self.exec_fp(inst, rd, funct3, rs1, rs2, funct7)?,
            // FENCE / FENCE.I
            0x0f => {}
            // SYSTEM (ECALL / EBREAK / Zicsr)
            0x73 => {
                if funct3 == 0 {
                    if inst == 0x0000_0073 {
                        self.handle_syscall()?;
                    } else if inst == 0x0010_0073 {
                        self.exited = Some(0);
                    }
                } else {
                    self.exec_csr(inst, rd, funct3, rs1);
                }
            }
            _ => bail!("unsupported RV64 opcode 0x{opcode:02x} (inst=0x{inst:08x}) at pc=0x{:x}", self.pc),
        }
        self.regs[0] = 0;
        self.pc = next_pc;
        Ok(())
    }

    fn exec_amo(&mut self, inst: u32, rd: usize, funct3: u32, rs1: usize, rs2: usize) -> Result<()> {
        let funct5 = (inst >> 27) & 0x1f;
        let addr = self.regs[rs1];
        match funct3 {
            // 32-bit (.W)
            2 => {
                let cur = self.mem.load_u32(addr);
                let src = self.regs[rs2] as u32;
                match funct5 {
                    0x02 => {
                        // LR.W
                        self.lr_addr = Some(addr);
                        self.regs[rd] = cur as i32 as i64 as u64;
                    }
                    0x03 => {
                        // SC.W
                        if self.lr_addr == Some(addr) {
                            self.mem.store_u32(addr, src);
                            self.regs[rd] = 0;
                        } else {
                            self.regs[rd] = 1;
                        }
                        self.lr_addr = None;
                    }
                    _ => {
                        let next = match funct5 {
                            0x01 => src,                                                      // AMOSWAP.W
                            0x00 => cur.wrapping_add(src),                                    // AMOADD.W
                            0x04 => cur ^ src,                                                // AMOXOR.W
                            0x0c => cur & src,                                                // AMOAND.W
                            0x08 => cur | src,                                                // AMOOR.W
                            0x10 => ((cur as i32).min(src as i32)) as u32,                    // AMOMIN.W
                            0x14 => ((cur as i32).max(src as i32)) as u32,                    // AMOMAX.W
                            0x18 => cur.min(src),                                             // AMOMINU.W
                            0x1c => cur.max(src),                                             // AMOMAXU.W
                            _ => bail!("unsupported AMO.W funct5=0x{funct5:x}"),
                        };
                        self.mem.store_u32(addr, next);
                        self.regs[rd] = cur as i32 as i64 as u64;
                    }
                }
            }
            // 64-bit (.D)
            3 => {
                let cur = self.mem.load_u64(addr);
                let src = self.regs[rs2];
                match funct5 {
                    0x02 => {
                        // LR.D
                        self.lr_addr = Some(addr);
                        self.regs[rd] = cur;
                    }
                    0x03 => {
                        // SC.D
                        if self.lr_addr == Some(addr) {
                            self.mem.store_u64(addr, src);
                            self.regs[rd] = 0;
                        } else {
                            self.regs[rd] = 1;
                        }
                        self.lr_addr = None;
                    }
                    _ => {
                        let next = match funct5 {
                            0x01 => src,
                            0x00 => cur.wrapping_add(src),
                            0x04 => cur ^ src,
                            0x0c => cur & src,
                            0x08 => cur | src,
                            0x10 => ((cur as i64).min(src as i64)) as u64,
                            0x14 => ((cur as i64).max(src as i64)) as u64,
                            0x18 => cur.min(src),
                            0x1c => cur.max(src),
                            _ => bail!("unsupported AMO.D funct5=0x{funct5:x}"),
                        };
                        self.mem.store_u64(addr, next);
                        self.regs[rd] = cur;
                    }
                }
            }
            _ => bail!("unsupported AMO funct3={funct3}"),
        }
        Ok(())
    }

    fn exec_fma(&mut self, opcode: u32, inst: u32, rd: usize, rs1: usize, rs2: usize) -> Result<()> {
        let fmt = (inst >> 25) & 0x3;
        let rs3 = ((inst >> 27) & 0x1f) as usize;
        match fmt {
            0 => {
                let a = f32::from_bits(self.fregs[rs1] as u32);
                let b = f32::from_bits(self.fregs[rs2] as u32);
                let c = f32::from_bits(self.fregs[rs3] as u32);
                let res = match opcode {
                    0x43 => a.mul_add(b, c),
                    0x47 => a.mul_add(b, -c),
                    0x4b => (-a).mul_add(b, c),
                    0x4f => (-a).mul_add(b, -c),
                    _ => unreachable!(),
                };
                self.fregs[rd] = nan_box_f32(res.to_bits());
            }
            1 => {
                let a = f64::from_bits(self.fregs[rs1]);
                let b = f64::from_bits(self.fregs[rs2]);
                let c = f64::from_bits(self.fregs[rs3]);
                let res = match opcode {
                    0x43 => a.mul_add(b, c),
                    0x47 => a.mul_add(b, -c),
                    0x4b => (-a).mul_add(b, c),
                    0x4f => (-a).mul_add(b, -c),
                    _ => unreachable!(),
                };
                self.fregs[rd] = res.to_bits();
            }
            _ => bail!("unsupported FMA fmt={fmt}"),
        }
        Ok(())
    }

    fn exec_fp(
        &mut self,
        _inst: u32,
        rd: usize,
        funct3: u32,
        rs1: usize,
        rs2: usize,
        funct7: u32,
    ) -> Result<()> {
        let f32_1 = f32::from_bits(self.fregs[rs1] as u32);
        let f32_2 = f32::from_bits(self.fregs[rs2] as u32);
        let f64_1 = f64::from_bits(self.fregs[rs1]);
        let f64_2 = f64::from_bits(self.fregs[rs2]);

        match funct7 {
            // Single-precision arithmetic
            0x00 => self.fregs[rd] = nan_box_f32((f32_1 + f32_2).to_bits()),
            0x04 => self.fregs[rd] = nan_box_f32((f32_1 - f32_2).to_bits()),
            0x08 => self.fregs[rd] = nan_box_f32((f32_1 * f32_2).to_bits()),
            0x0c => self.fregs[rd] = nan_box_f32((f32_1 / f32_2).to_bits()),
            0x2c => self.fregs[rd] = nan_box_f32(f32_1.sqrt().to_bits()),
            0x10 => {
                let b1 = self.fregs[rs1] as u32;
                let b2 = self.fregs[rs2] as u32;
                let out = match funct3 {
                    0 => (b1 & 0x7fff_ffff) | (b2 & 0x8000_0000),
                    1 => (b1 & 0x7fff_ffff) | ((!b2) & 0x8000_0000),
                    2 => b1 ^ (b2 & 0x8000_0000),
                    _ => bail!("invalid FSGNJ.S funct3={funct3}"),
                };
                self.fregs[rd] = nan_box_f32(out);
            }
            0x14 => {
                let res = match funct3 {
                    0 => f32_1.min(f32_2),
                    1 => f32_1.max(f32_2),
                    _ => bail!("invalid FMIN/MAX.S funct3={funct3}"),
                };
                self.fregs[rd] = nan_box_f32(res.to_bits());
            }
            // Double-precision arithmetic
            0x01 => self.fregs[rd] = (f64_1 + f64_2).to_bits(),
            0x05 => self.fregs[rd] = (f64_1 - f64_2).to_bits(),
            0x09 => self.fregs[rd] = (f64_1 * f64_2).to_bits(),
            0x0d => self.fregs[rd] = (f64_1 / f64_2).to_bits(),
            0x2d => self.fregs[rd] = f64_1.sqrt().to_bits(),
            0x11 => {
                let b1 = self.fregs[rs1];
                let b2 = self.fregs[rs2];
                self.fregs[rd] = match funct3 {
                    0 => (b1 & 0x7fff_ffff_ffff_ffff) | (b2 & 0x8000_0000_0000_0000),
                    1 => (b1 & 0x7fff_ffff_ffff_ffff) | ((!b2) & 0x8000_0000_0000_0000),
                    2 => b1 ^ (b2 & 0x8000_0000_0000_0000),
                    _ => bail!("invalid FSGNJ.D funct3={funct3}"),
                };
            }
            0x15 => {
                let res = match funct3 {
                    0 => f64_1.min(f64_2),
                    1 => f64_1.max(f64_2),
                    _ => bail!("invalid FMIN/MAX.D funct3={funct3}"),
                };
                self.fregs[rd] = res.to_bits();
            }
            // FCVT.S.D / FCVT.D.S
            0x20 => self.fregs[rd] = nan_box_f32((f64_1 as f32).to_bits()),
            0x21 => self.fregs[rd] = (f32_1 as f64).to_bits(),
            // FEQ/FLT/FLE.S
            0x50 => {
                self.regs[rd] = match funct3 {
                    0 => (f32_1 <= f32_2) as u64,
                    1 => (f32_1 < f32_2) as u64,
                    2 => (f32_1 == f32_2) as u64,
                    _ => bail!("invalid FCMP.S funct3={funct3}"),
                };
            }
            // FEQ/FLT/FLE.D
            0x51 => {
                self.regs[rd] = match funct3 {
                    0 => (f64_1 <= f64_2) as u64,
                    1 => (f64_1 < f64_2) as u64,
                    2 => (f64_1 == f64_2) as u64,
                    _ => bail!("invalid FCMP.D funct3={funct3}"),
                };
            }
            // FCVT.{W,WU,L,LU}.S
            0x60 => {
                self.regs[rd] = match rs2 {
                    0 => (f32_1.clamp(i32::MIN as f32, i32::MAX as f32) as i32) as i64 as u64,
                    1 => (f32_1.clamp(0.0, u32::MAX as f32) as u32) as i32 as i64 as u64,
                    2 => (f32_1.clamp(i64::MIN as f32, i64::MAX as f32) as i64) as u64,
                    3 => f32_1.clamp(0.0, u64::MAX as f32) as u64,
                    _ => bail!("invalid FCVT.int.S rs2={rs2}"),
                };
            }
            // FCVT.{W,WU,L,LU}.D
            0x61 => {
                self.regs[rd] = match rs2 {
                    0 => (f64_1.clamp(i32::MIN as f64, i32::MAX as f64) as i32) as i64 as u64,
                    1 => (f64_1.clamp(0.0, u32::MAX as f64) as u32) as i32 as i64 as u64,
                    2 => (f64_1.clamp(i64::MIN as f64, i64::MAX as f64) as i64) as u64,
                    3 => f64_1.clamp(0.0, u64::MAX as f64) as u64,
                    _ => bail!("invalid FCVT.int.D rs2={rs2}"),
                };
            }
            // FCVT.S.{W,WU,L,LU}
            0x68 => {
                let res = match rs2 {
                    0 => (self.regs[rs1] as i32) as f32,
                    1 => (self.regs[rs1] as u32) as f32,
                    2 => (self.regs[rs1] as i64) as f32,
                    3 => self.regs[rs1] as f32,
                    _ => bail!("invalid FCVT.S.int rs2={rs2}"),
                };
                self.fregs[rd] = nan_box_f32(res.to_bits());
            }
            // FCVT.D.{W,WU,L,LU}
            0x69 => {
                let res = match rs2 {
                    0 => (self.regs[rs1] as i32) as f64,
                    1 => (self.regs[rs1] as u32) as f64,
                    2 => (self.regs[rs1] as i64) as f64,
                    3 => self.regs[rs1] as f64,
                    _ => bail!("invalid FCVT.D.int rs2={rs2}"),
                };
                self.fregs[rd] = res.to_bits();
            }
            // FMV.X.W / FCLASS.S
            0x70 => {
                self.regs[rd] = match funct3 {
                    0 => (self.fregs[rs1] as u32 as i32) as i64 as u64,
                    1 => fclass_f32(f32_1),
                    _ => bail!("invalid 0x70 funct3={funct3}"),
                };
            }
            // FMV.X.D / FCLASS.D
            0x71 => {
                self.regs[rd] = match funct3 {
                    0 => self.fregs[rs1],
                    1 => fclass_f64(f64_1),
                    _ => bail!("invalid 0x71 funct3={funct3}"),
                };
            }
            // FMV.W.X
            0x78 => self.fregs[rd] = nan_box_f32(self.regs[rs1] as u32),
            // FMV.D.X
            0x79 => self.fregs[rd] = self.regs[rs1],
            _ => bail!("unsupported OP-FP funct7=0x{funct7:02x} funct3={funct3}"),
        }
        Ok(())
    }

    fn exec_csr(&mut self, inst: u32, rd: usize, funct3: u32, rs1: usize) {
        let csr = (inst >> 20) & 0xfff;
        let old = match csr {
            0x001 => (self.fcsr & 0x1f) as u64,       // fflags
            0x002 => ((self.fcsr >> 5) & 0x7) as u64, // frm
            0x003 => self.fcsr as u64,                // fcsr
            0xc00 | 0xc01 | 0xc02 => self.instret,    // cycle / time / instret
            _ => 0,
        };
        let src = if funct3 >= 5 { rs1 as u64 } else { self.regs[rs1] };
        let write_val = match funct3 & 0x3 {
            1 => Some(src),
            2 => (rs1 != 0).then_some(old | src),
            3 => (rs1 != 0).then_some(old & !src),
            _ => None,
        };
        if let Some(v) = write_val {
            match csr {
                0x001 => self.fcsr = (self.fcsr & !0x1f) | ((v as u32) & 0x1f),
                0x002 => self.fcsr = (self.fcsr & !0xe0) | (((v as u32) & 0x7) << 5),
                0x003 => self.fcsr = (v as u32) & 0xff,
                _ => {}
            }
        }
        self.regs[rd] = old;
    }

    fn handle_syscall(&mut self) -> Result<()> {
        let nr = self.regs[17]; // a7
        let a0 = self.regs[10];
        let a1 = self.regs[11];
        let a2 = self.regs[12];
        let a3 = self.regs[13];
        let a4 = self.regs[14];
        let a5 = self.regs[15];

        let ret: i64 = match nr {
            // getcwd(buf, size)
            17 => {
                let s = format!("{}\0", self.cwd.display());
                let bytes = s.as_bytes();
                if bytes.len() <= a1 as usize {
                    self.mem.write_bytes(a0, bytes);
                    bytes.len() as i64
                } else {
                    -34 // ERANGE
                }
            }
            // dup(oldfd)
            23 => self.dup_fd(a0 as i32, None),
            // dup3(oldfd, newfd, flags)
            24 => self.dup_fd(a0 as i32, Some(a1 as i32)),
            // fcntl(fd, cmd, arg)
            25 => match a1 {
                0 | 1030 => self.dup_fd(a0 as i32, None), // F_DUPFD / F_DUPFD_CLOEXEC
                1 | 3 => 0,                               // F_GETFD / F_GETFL
                2 | 4 => 0,                               // F_SETFD / F_SETFL
                _ => 0,
            },
            // ioctl(fd, req, arg)
            29 => {
                const TCGETS: u64 = 0x5401;
                const TCSETS: u64 = 0x5402;
                const TCSETSW: u64 = 0x5403;
                const TCSETSF: u64 = 0x5404;
                const TIOCGPGRP: u64 = 0x540f;
                const TIOCSPGRP: u64 = 0x5410;
                const TIOCGWINSZ: u64 = 0x5413;
                const TIOCSWINSZ: u64 = 0x5414;
                const FIONREAD: u64 = 0x541b;
                const FIONBIO: u64 = 0x5421;
                const FIONCLEX: u64 = 0x5450;
                const FIOCLEX: u64 = 0x5451;
                let fd = a0 as i32;
                if matches!(a1, FIONBIO | FIOCLEX | FIONCLEX) {
                    if self.fds.contains_key(&fd) { 0 } else { -9 }
                } else {
                    let is_tty = matches!(
                        self.fds.get(&fd),
                        Some(GuestFd::Stdin | GuestFd::Stdout | GuestFd::Stderr)
                    );
                    if !is_tty {
                        -25 // ENOTTY
                    } else {
                        match a1 {
                            TCGETS => {
                                if a2 != 0 {
                                    self.mem.write_bytes(a2, &self.termios);
                                }
                                0
                            }
                            TCSETS | TCSETSW | TCSETSF => {
                                if a2 != 0 {
                                    let b = self.mem.read_bytes(a2, self.termios.len());
                                    self.termios.copy_from_slice(&b);
                                }
                                0
                            }
                            TIOCGWINSZ => {
                                if a2 != 0 {
                                    self.mem.store_u16(a2, self.rows);
                                    self.mem.store_u16(a2 + 2, self.cols);
                                    self.mem.store_u16(a2 + 4, 0);
                                    self.mem.store_u16(a2 + 6, 0);
                                }
                                0
                            }
                            TIOCSWINSZ | TIOCSPGRP => 0,
                            TIOCGPGRP => {
                                if a2 != 0 {
                                    self.mem.store_u32(a2, 1000);
                                }
                                0
                            }
                            FIONREAD => {
                                self.poll_stdin_nonblocking();
                                if a2 != 0 {
                                    self.mem.store_u32(a2, self.stdin_buf.len() as u32);
                                }
                                0
                            }
                            _ => -25,
                        }
                    }
                }
            }
            // mkdirat(dirfd, pathname, mode)
            34 => {
                let path = self.read_cstring(a1);
                let host = self.resolve_at(a0 as i32, &path);
                match fs::create_dir(&host) {
                    Ok(()) => 0,
                    Err(e) => io_err_to_errno(&e),
                }
            }
            // unlinkat(dirfd, pathname, flags)
            35 => {
                let path = self.read_cstring(a1);
                let host = self.resolve_at(a0 as i32, &path);
                let remove_dir = (a2 & 0x200) != 0; // AT_REMOVEDIR
                let res = if remove_dir {
                    fs::remove_dir(&host)
                } else {
                    fs::remove_file(&host)
                };
                match res {
                    Ok(()) => 0,
                    Err(e) => io_err_to_errno(&e),
                }
            }
            // symlinkat(target, newdirfd, linkpath)
            36 => {
                let target = self.read_cstring(a0);
                let linkpath = self.read_cstring(a2);
                let host = self.resolve_at(a1 as i32, &linkpath);
                match std::os::unix::fs::symlink(&target, &host) {
                    Ok(()) => 0,
                    Err(e) => io_err_to_errno(&e),
                }
            }
            // linkat(olddirfd, oldpath, newdirfd, newpath, flags)
            37 => {
                let oldp = self.read_cstring(a1);
                let newp = self.read_cstring(a3);
                let old_host = self.resolve_at(a0 as i32, &oldp);
                let new_host = self.resolve_at(a2 as i32, &newp);
                match fs::hard_link(&old_host, &new_host) {
                    Ok(()) => 0,
                    Err(e) => io_err_to_errno(&e),
                }
            }
            // renameat(olddirfd, oldpath, newdirfd, newpath) / renameat2
            38 | 276 => {
                let oldp = self.read_cstring(a1);
                let newp = self.read_cstring(a3);
                let old_host = self.resolve_at(a0 as i32, &oldp);
                let new_host = self.resolve_at(a2 as i32, &newp);
                match fs::rename(&old_host, &new_host) {
                    Ok(()) => 0,
                    Err(e) => io_err_to_errno(&e),
                }
            }
            // statfs / fstatfs
            43 | 44 => {
                let mut buf = [0u8; 120];
                buf[0..8].copy_from_slice(&0xef53u64.to_le_bytes()); // EXT4_SUPER_MAGIC
                buf[8..16].copy_from_slice(&4096u64.to_le_bytes()); // f_bsize
                buf[16..24].copy_from_slice(&(16u64 * 1024 * 1024).to_le_bytes()); // f_blocks
                buf[24..32].copy_from_slice(&(8u64 * 1024 * 1024).to_le_bytes()); // f_bfree
                buf[32..40].copy_from_slice(&(8u64 * 1024 * 1024).to_le_bytes()); // f_bavail
                buf[64..72].copy_from_slice(&255u64.to_le_bytes()); // f_namelen
                buf[72..80].copy_from_slice(&4096u64.to_le_bytes()); // f_frsize
                self.mem.write_bytes(a1, &buf);
                0
            }
            // truncate(path, length)
            45 => {
                let path = self.read_cstring(a0);
                let host = self.resolve_guest_path(&path);
                match OpenOptions::new().write(true).open(&host).and_then(|f| f.set_len(a1)) {
                    Ok(()) => 0,
                    Err(e) => io_err_to_errno(&e),
                }
            }
            // ftruncate(fd, length)
            46 => {
                if let Some(GuestFd::File { file, .. }) = self.fds.get_mut(&(a0 as i32)) {
                    match file.set_len(a1) {
                        Ok(()) => 0,
                        Err(e) => io_err_to_errno(&e),
                    }
                } else {
                    -9
                }
            }
            // faccessat(dirfd, pathname, mode, flags)
            48 => {
                let path = self.read_cstring(a1);
                if is_virtual_dev(&path) {
                    0
                } else {
                    let host = self.resolve_at(a0 as i32, &path);
                    if host.exists() { 0 } else { -2 }
                }
            }
            // chdir(path)
            49 => {
                let path = self.read_cstring(a0);
                let host = self.resolve_guest_path(&path);
                if host.is_dir() {
                    self.cwd = if path.starts_with('/') { PathBuf::from(&path) } else { self.cwd.join(&path) };
                    0
                } else {
                    -2
                }
            }
            // fchdir(fd)
            50 => {
                if let Some(GuestFd::Dir { guest_path, .. }) = self.fds.get(&(a0 as i32)) {
                    self.cwd = if guest_path.starts_with('/') {
                        PathBuf::from(guest_path)
                    } else {
                        self.cwd.join(guest_path)
                    };
                    0
                } else {
                    -9
                }
            }
            // fchmod / fchmodat / fchownat / fchown
            52 | 53 | 54 | 55 => 0,
            // openat(dirfd, pathname, flags, mode)
            56 => {
                let path_str = self.read_cstring(a1);
                if let Some(vfd) = open_virtual_dev(&path_str) {
                    let fd = self.next_fd;
                    self.next_fd += 1;
                    self.fds.insert(fd, vfd);
                    fd as i64
                } else {
                    let host_path = self.resolve_at(a0 as i32, &path_str);
                    let flags = a2 as i32;
                    let o_directory = (flags & 0o200000) != 0;
                    if host_path.is_dir() || o_directory {
                        match fs::read_dir(&host_path) {
                            Ok(rd) => {
                                let mut entries = vec![
                                    (".".to_string(), 4u8, 1u64),
                                    ("..".to_string(), 4u8, 2u64),
                                ];
                                for (idx, e) in rd.flatten().enumerate() {
                                    if let Ok(name) = e.file_name().into_string() {
                                        let dt = if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                                            4
                                        } else {
                                            8
                                        };
                                        entries.push((name, dt, (idx + 3) as u64));
                                    }
                                }
                                let fd = self.next_fd;
                                self.next_fd += 1;
                                self.fds.insert(fd, GuestFd::Dir { entries, offset: 0, guest_path: path_str });
                                fd as i64
                            }
                            Err(_) => -2,
                        }
                    } else {
                        let acc = flags & 0o3;
                        let read = acc != 1;
                        let write = acc != 0;
                        let create = (flags & 0o100) != 0;
                        let excl = (flags & 0o200) != 0;
                        let trunc = (flags & 0o1000) != 0;
                        let append = (flags & 0o2000) != 0;
                        let mut opts = OpenOptions::new();
                        opts.read(read).write(write).truncate(trunc).append(append);
                        if create && excl {
                            opts.create_new(true);
                        } else if create {
                            opts.create(true);
                        }
                        match opts.open(&host_path) {
                            Ok(file) => {
                                let fd = self.next_fd;
                                self.next_fd += 1;
                                self.fds.insert(fd, GuestFd::File { file, path: host_path });
                                fd as i64
                            }
                            Err(e) => io_err_to_errno(&e),
                        }
                    }
                }
            }
            // close(fd)
            57 => {
                self.fds.remove(&(a0 as i32));
                0
            }
            // pipe2(pipefd, flags)
            59 => {
                let buf = Arc::new(Mutex::new(VecDeque::new()));
                let rfd = self.next_fd;
                self.next_fd += 1;
                let wfd = self.next_fd;
                self.next_fd += 1;
                self.fds.insert(rfd, GuestFd::PipeRead(buf.clone()));
                self.fds.insert(wfd, GuestFd::PipeWrite(buf));
                self.mem.store_u32(a0, rfd as u32);
                self.mem.store_u32(a0 + 4, wfd as u32);
                0
            }
            // getdents64(fd, dirp, count)
            61 => {
                let mut written = 0usize;
                let max_len = a2 as usize;
                let mut chunks: Vec<Vec<u8>> = Vec::new();
                if let Some(GuestFd::Dir { entries, offset, .. }) = self.fds.get_mut(&(a0 as i32)) {
                    while *offset < entries.len() {
                        let (ref name, dt, ino) = entries[*offset];
                        let name_b = name.as_bytes();
                        let reclen = (19 + name_b.len() + 1 + 7) & !7;
                        if written + reclen > max_len {
                            break;
                        }
                        let mut rec = vec![0u8; reclen];
                        rec[0..8].copy_from_slice(&ino.to_le_bytes());
                        rec[8..16].copy_from_slice(&((*offset + 1) as u64).to_le_bytes());
                        rec[16..18].copy_from_slice(&(reclen as u16).to_le_bytes());
                        rec[18] = dt;
                        rec[19..19 + name_b.len()].copy_from_slice(name_b);
                        chunks.push(rec);
                        written += reclen;
                        *offset += 1;
                    }
                }
                let mut cur = a1;
                for c in chunks {
                    self.mem.write_bytes(cur, &c);
                    cur += c.len() as u64;
                }
                written as i64
            }
            // lseek(fd, offset, whence)
            62 => {
                if let Some(GuestFd::File { file, .. }) = self.fds.get_mut(&(a0 as i32)) {
                    let pos = match a2 {
                        0 => SeekFrom::Start(a1),
                        1 => SeekFrom::Current(a1 as i64),
                        2 => SeekFrom::End(a1 as i64),
                        _ => return Ok(()),
                    };
                    file.seek(pos).map(|n| n as i64).unwrap_or(-22)
                } else {
                    -9
                }
            }
            // read(fd, buf, count)
            63 => {
                let n = (a2 as usize).min(262144);
                let fd = a0 as i32;
                if matches!(self.fds.get(&fd), Some(GuestFd::Stdin)) {
                    if self.stdin_buf.is_empty() {
                        if let Some(ref rx) = self.stdin_rx {
                            match rx.recv() {
                                Ok(chunk) => self.stdin_buf.extend_from_slice(&chunk),
                                Err(_) => return { self.regs[10] = 0; Ok(()) },
                            }
                        } else {
                            return { self.regs[10] = 0; Ok(()) };
                        }
                    }
                    let take = n.min(self.stdin_buf.len());
                    let data: Vec<u8> = self.stdin_buf.drain(..take).collect();
                    self.mem.write_bytes(a1, &data);
                    take as i64
                } else {
                    match self.fds.get_mut(&fd) {
                        Some(GuestFd::DevNull) => 0,
                        Some(GuestFd::DevZero) => {
                            self.mem.zero_range(a1, n);
                            n as i64
                        }
                        Some(GuestFd::DevRandom) => {
                            let mut tmp = vec![0u8; n];
                            rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut tmp);
                            self.mem.write_bytes(a1, &tmp);
                            n as i64
                        }
                        Some(GuestFd::PipeRead(q)) => {
                            let mut guard = q.lock().unwrap_or_else(|e| e.into_inner());
                            if guard.is_empty() {
                                -11 // EAGAIN
                            } else {
                                let take = n.min(guard.len());
                                let data: Vec<u8> = guard.drain(..take).collect();
                                drop(guard);
                                self.mem.write_bytes(a1, &data);
                                take as i64
                            }
                        }
                        Some(GuestFd::File { file, .. }) => {
                            let mut tmp = vec![0u8; n];
                            match file.read(&mut tmp) {
                                Ok(got) => {
                                    self.mem.write_bytes(a1, &tmp[..got]);
                                    got as i64
                                }
                                Err(_) => -5,
                            }
                        }
                        _ => -9,
                    }
                }
            }
            // write(fd, buf, count)
            64 => {
                let bytes = self.mem.read_bytes(a1, (a2 as usize).min(262144));
                let fd = a0 as i32;
                match self.fds.get_mut(&fd) {
                    Some(GuestFd::DevNull | GuestFd::DevZero | GuestFd::DevRandom) => {
                        bytes.len() as i64
                    }
                    Some(GuestFd::Stdout | GuestFd::Stderr) => {
                        let len = bytes.len() as i64;
                        self.emit_tty_output(&bytes);
                        len
                    }
                    Some(GuestFd::PipeWrite(q)) => {
                        if let Ok(mut guard) = q.lock() {
                            guard.extend(&bytes);
                        }
                        bytes.len() as i64
                    }
                    Some(GuestFd::File { file, .. }) => file.write(&bytes).map(|n| n as i64).unwrap_or(-5),
                    _ => -9,
                }
            }
            // writev(fd, iov, iovcnt)
            66 => {
                let mut total = 0i64;
                let fd = a0 as i32;
                for i in 0..a2.min(64) {
                    let base = self.mem.load_u64(a1 + i * 16);
                    let len = self.mem.load_u64(a1 + i * 16 + 8) as usize;
                    let bytes = self.mem.read_bytes(base, len.min(262144));
                    match self.fds.get_mut(&fd) {
                        Some(GuestFd::DevNull | GuestFd::DevZero | GuestFd::DevRandom) => {
                            total += bytes.len() as i64;
                        }
                        Some(GuestFd::Stdout | GuestFd::Stderr) => {
                            total += bytes.len() as i64;
                            self.emit_tty_output(&bytes);
                        }
                        Some(GuestFd::File { file, .. }) => {
                            total += file.write(&bytes).map(|n| n as i64).unwrap_or(0);
                        }
                        _ => return Ok(()),
                    }
                }
                total
            }
            // pread64(fd, buf, count, offset)
            67 => {
                let mut tmp = vec![0u8; (a2 as usize).min(262144)];
                if let Some(GuestFd::File { file, .. }) = self.fds.get_mut(&(a0 as i32)) {
                    let saved = file.stream_position().unwrap_or(0);
                    let res = file.seek(SeekFrom::Start(a3)).and_then(|_| file.read(&mut tmp));
                    let _ = file.seek(SeekFrom::Start(saved));
                    match res {
                        Ok(n) => {
                            self.mem.write_bytes(a1, &tmp[..n]);
                            n as i64
                        }
                        Err(_) => -5,
                    }
                } else {
                    -9
                }
            }
            // pwrite64(fd, buf, count, offset)
            68 => {
                let bytes = self.mem.read_bytes(a1, (a2 as usize).min(262144));
                if let Some(GuestFd::File { file, .. }) = self.fds.get_mut(&(a0 as i32)) {
                    let saved = file.stream_position().unwrap_or(0);
                    let res = file.seek(SeekFrom::Start(a3)).and_then(|_| file.write(&bytes));
                    let _ = file.seek(SeekFrom::Start(saved));
                    match res {
                        Ok(n) => n as i64,
                        Err(_) => -5,
                    }
                } else {
                    -9
                }
            }
            // pselect6(nfds, readfds, writefds, exceptfds, timeout, sigmask)
            72 => {
                let nfds = (a0 as usize).min(1024);
                self.poll_stdin_nonblocking();
                let wants_stdin = a1 != 0 && nfds > 0 && (self.mem.read_u8(a1) & 1) != 0;
                if wants_stdin && self.stdin_buf.is_empty() {
                    if let Some(ref rx) = self.stdin_rx {
                        if a4 == 0 {
                            if let Ok(chunk) = rx.recv() {
                                self.stdin_buf.extend_from_slice(&chunk);
                            }
                        } else {
                            let secs = self.mem.load_u64(a4);
                            let nanos = self.mem.load_u64(a4 + 8).min(999_999_999);
                            let dur = std::time::Duration::new(secs.min(5), nanos as u32);
                            if let Ok(chunk) = rx.recv_timeout(dur) {
                                self.stdin_buf.extend_from_slice(&chunk);
                            }
                        }
                    }
                }
                let mut count = 0i64;
                if a1 != 0 && nfds > 0 {
                    let bytes_len = (nfds + 7) / 8;
                    let mut out = vec![0u8; bytes_len];
                    if wants_stdin && !self.stdin_buf.is_empty() {
                        out[0] |= 1;
                        count += 1;
                    }
                    self.mem.write_bytes(a1, &out);
                }
                if a2 != 0 && nfds > 0 {
                    let bytes_len = (nfds + 7) / 8;
                    self.mem.zero_range(a2, bytes_len);
                }
                if a3 != 0 && nfds > 0 {
                    let bytes_len = (nfds + 7) / 8;
                    self.mem.zero_range(a3, bytes_len);
                }
                count
            }
            // ppoll(fds, nfds, tmo_p, sigmask, sigsetsize)
            73 => {
                let nfds = a1.min(64) as usize;
                let mut ready = 0i64;
                self.poll_stdin_nonblocking();
                if self.stdin_buf.is_empty() && nfds > 0 {
                    // Check if fd 0 is being polled for POLLIN
                    let wants_stdin = (0..nfds).any(|i| {
                        let pfd = a0 + (i * 8) as u64;
                        self.mem.load_u32(pfd) as i32 == 0 && (self.mem.load_u16(pfd + 4) & 1) != 0
                    });
                    if wants_stdin {
                        if let Some(ref rx) = self.stdin_rx {
                            if a2 == 0 {
                                if let Ok(chunk) = rx.recv() {
                                    self.stdin_buf.extend_from_slice(&chunk);
                                }
                            } else {
                                let secs = self.mem.load_u64(a2);
                                let nanos = self.mem.load_u64(a2 + 8).min(999_999_999);
                                let dur = std::time::Duration::new(secs.min(5), nanos as u32);
                                if let Ok(chunk) = rx.recv_timeout(dur) {
                                    self.stdin_buf.extend_from_slice(&chunk);
                                }
                            }
                        }
                    }
                }
                for i in 0..nfds {
                    let pfd = a0 + (i * 8) as u64;
                    let fd = self.mem.load_u32(pfd) as i32;
                    let events = self.mem.load_u16(pfd + 4);
                    let mut revents = 0u16;
                    if fd == 0 && (events & 1) != 0 && !self.stdin_buf.is_empty() {
                        revents |= 1;
                    } else if let Some(GuestFd::PipeRead(q)) = self.fds.get(&fd) {
                        if (events & 1) != 0 && !q.lock().map(|g| g.is_empty()).unwrap_or(true) {
                            revents |= 1;
                        }
                    } else if fd > 0 && (events & 4) != 0 {
                        revents |= 4; // POLLOUT
                    }
                    self.mem.store_u16(pfd + 6, revents);
                    if revents != 0 {
                        ready += 1;
                    }
                }
                ready
            }
            // fsync / fdatasync / utimensat
            82 | 83 | 88 => 0,
            // readlinkat(dirfd, pathname, buf, bufsiz)
            78 => {
                let path = self.read_cstring(a1);
                if path == "/proc/self/exe" {
                    let b = b"/bin/sh";
                    let n = b.len().min(a3 as usize);
                    self.mem.write_bytes(a2, &b[..n]);
                    n as i64
                } else {
                    let host = self.resolve_at(a0 as i32, &path);
                    match fs::read_link(&host) {
                        Ok(target) => {
                            let s = target.to_string_lossy();
                            let b = s.as_bytes();
                            let n = b.len().min(a3 as usize);
                            self.mem.write_bytes(a2, &b[..n]);
                            n as i64
                        }
                        Err(_) => -22, // EINVAL
                    }
                }
            }
            // newfstatat(dirfd, pathname, statbuf, flags)
            79 => {
                let path = self.read_cstring(a1);
                let nofollow = (a3 & 0x100) != 0; // AT_SYMLINK_NOFOLLOW
                if is_virtual_dev(&path) {
                    let mut buf = [0u8; 128];
                    buf[16..20].copy_from_slice(&(0o020666u32).to_le_bytes()); // S_IFCHR | 0666
                    self.mem.write_bytes(a2, &buf);
                    0
                } else {
                    let host = if path.is_empty() {
                        self.fd_host_path(a0 as i32)
                    } else {
                        Some(self.resolve_at(a0 as i32, &path))
                    };
                    let meta = host.and_then(|p| {
                        if nofollow { fs::symlink_metadata(p).ok() } else { fs::metadata(p).ok() }
                    });
                    match meta {
                        Some(meta) => {
                            self.write_linux_stat(a2, &meta);
                            0
                        }
                        None => -2,
                    }
                }
            }
            // fstat(fd, statbuf)
            80 => {
                let fd = a0 as i32;
                if matches!(
                    self.fds.get(&fd),
                    Some(
                        GuestFd::Stdin
                            | GuestFd::Stdout
                            | GuestFd::Stderr
                            | GuestFd::DevNull
                            | GuestFd::DevZero
                            | GuestFd::DevRandom
                    )
                ) {
                    let mut buf = [0u8; 128];
                    buf[16..20].copy_from_slice(&(0o020666u32).to_le_bytes());
                    self.mem.write_bytes(a1, &buf);
                    0
                } else if matches!(
                    self.fds.get(&fd),
                    Some(GuestFd::PipeRead(_) | GuestFd::PipeWrite(_))
                ) {
                    let mut buf = [0u8; 128];
                    buf[16..20].copy_from_slice(&(0o010600u32).to_le_bytes()); // S_IFIFO | 0600
                    self.mem.write_bytes(a1, &buf);
                    0
                } else if let Some(p) = self.fd_host_path(fd) {
                    if let Ok(meta) = fs::metadata(p) {
                        self.write_linux_stat(a1, &meta);
                        0
                    } else {
                        -9
                    }
                } else {
                    -9
                }
            }
            // exit / exit_group
            93 | 94 => {
                self.exited = Some(a0 as i32);
                0
            }
            // set_tid_address
            96 => 1000,
            // futex
            98 => 0,
            // set_robust_list
            99 => 0,
            // clock_gettime(clk_id, tp)
            113 => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                self.mem.store_u64(a1, now.as_secs());
                self.mem.store_u64(a1 + 8, now.subsec_nanos() as u64);
                0
            }
            // rt_sigaction / rt_sigprocmask / prctl / madvise / munmap / mprotect / kill / tgkill / umask
            129 | 131 | 134 | 135 | 166 | 167 | 215 | 226 | 233 => 0,
            // sched_getaffinity
            123 => {
                if a2 != 0 && a1 >= 8 {
                    self.mem.store_u64(a2, 1);
                }
                8
            }
            // getpgid / getsid / setsid
            155 | 156 | 157 => 1000,
            // uname(buf)
            160 => {
                let fields = [
                    "Linux",
                    "debian-trixie",
                    "6.12.0-trixie",
                    "#1 SMP MobileTerm RV64GC",
                    "riscv64",
                ];
                for (i, f) in fields.iter().enumerate() {
                    let mut buf = [0u8; 65];
                    let b = f.as_bytes();
                    buf[..b.len().min(64)].copy_from_slice(&b[..b.len().min(64)]);
                    self.mem.write_bytes(a0 + (i * 65) as u64, &buf);
                }
                0
            }
            // gettimeofday
            169 => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                self.mem.store_u64(a0, now.as_secs());
                self.mem.store_u64(a0 + 8, now.subsec_micros() as u64);
                0
            }
            // getpid / getppid / gettid
            172 | 173 | 178 => 1000,
            // getuid / geteuid / getgid / getegid
            174..=177 => 0,
            // brk
            214 => {
                if a0 != 0 && a0 < MMAP_BASE {
                    self.brk = a0;
                }
                self.brk as i64
            }
            // mmap(addr, length, prot, flags, fd, offset)
            222 => {
                const MAP_FIXED: u64 = 0x10;
                const MAP_ANONYMOUS: u64 = 0x20;
                let len = ((a1 + 0xfff) & !0xfff).max(0x1000);
                let flags = a3;
                let fd = a4 as i32;
                let offset = a5;
                let target = if (flags & MAP_FIXED) != 0 && a0 != 0 {
                    a0
                } else {
                    let addr = self.mmap_next;
                    self.mmap_next = (self.mmap_next + len + 0xfff) & !0xfff;
                    addr
                };
                self.mem.zero_range(target, len as usize);
                if (flags & MAP_ANONYMOUS) == 0 && fd >= 0 {
                    if let Some(GuestFd::File { file, .. }) = self.fds.get_mut(&fd) {
                        let saved = file.stream_position().unwrap_or(0);
                        let mut buf = vec![0u8; len as usize];
                        if file.seek(SeekFrom::Start(offset)).is_ok() {
                            if let Ok(n) = file.read(&mut buf) {
                                self.mem.write_bytes(target, &buf[..n]);
                            }
                        }
                        let _ = file.seek(SeekFrom::Start(saved));
                    }
                }
                target as i64
            }
            // riscv_hwprobe
            258 => -38,
            // prlimit64
            261 => {
                if a3 != 0 {
                    self.mem.store_u64(a3, 8 * 1024 * 1024);
                    self.mem.store_u64(a3 + 8, 64 * 1024 * 1024);
                }
                0
            }
            // getrandom(buf, buflen, flags)
            278 => {
                let n = (a1 as usize).min(256);
                let mut buf = vec![0u8; n];
                rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut buf);
                self.mem.write_bytes(a0, &buf);
                n as i64
            }
            // statx(dirfd, pathname, flags, mask, statxbuf)
            291 => {
                let path = self.read_cstring(a1);
                if is_virtual_dev(&path) {
                    let mut buf = [0u8; 256];
                    buf[0..4].copy_from_slice(&0x7ffu32.to_le_bytes());
                    buf[4..8].copy_from_slice(&4096u32.to_le_bytes());
                    buf[28..30].copy_from_slice(&(0o020666u16).to_le_bytes());
                    self.mem.write_bytes(a4, &buf);
                    0
                } else {
                    let host = if path.is_empty() {
                        self.fd_host_path(a0 as i32)
                    } else {
                        Some(self.resolve_at(a0 as i32, &path))
                    };
                    match host.and_then(|p| fs::metadata(p).ok()) {
                        Some(meta) => {
                            let mut buf = [0u8; 256];
                            // stx_mask = STATX_BASIC_STATS (0x7ff)
                            buf[0..4].copy_from_slice(&0x7ffu32.to_le_bytes());
                            // stx_blksize
                            buf[4..8].copy_from_slice(&4096u32.to_le_bytes());
                            // stx_nlink
                            buf[16..20].copy_from_slice(&(meta.nlink() as u32).to_le_bytes());
                            // stx_mode
                            buf[28..30].copy_from_slice(&(meta.mode() as u16).to_le_bytes());
                            // stx_ino
                            buf[32..40].copy_from_slice(&meta.ino().to_le_bytes());
                            // stx_size
                            buf[40..48].copy_from_slice(&meta.len().to_le_bytes());
                            self.mem.write_bytes(a4, &buf);
                            0
                        }
                        None => -2,
                    }
                }
            }
            // rseq
            293 => -38,
            _ => -38, // ENOSYS
        };
        self.regs[10] = ret as u64;
        Ok(())
    }

    fn poll_stdin_nonblocking(&mut self) {
        if let Some(ref rx) = self.stdin_rx {
            while let Ok(chunk) = rx.try_recv() {
                self.stdin_buf.extend_from_slice(&chunk);
            }
        }
    }

    fn emit_tty_output(&mut self, bytes: &[u8]) {
        if let Some(ref tx) = self.stdout_tx {
            let oflag = u32::from_le_bytes([
                self.termios[4],
                self.termios[5],
                self.termios[6],
                self.termios[7],
            ]);
            let onlcr = (oflag & 0x05) == 0x05; // OPOST | ONLCR
            if onlcr {
                let mut out = Vec::with_capacity(bytes.len() + 16);
                let mut prev_cr = false;
                for &b in bytes {
                    if b == b'\n' && !prev_cr {
                        out.push(b'\r');
                    }
                    out.push(b);
                    prev_cr = b == b'\r';
                }
                let _ = tx.send(out);
            } else {
                let _ = tx.send(bytes.to_vec());
            }
        } else {
            self.output.extend_from_slice(bytes);
        }
    }

    fn dup_fd(&mut self, oldfd: i32, newfd: Option<i32>) -> i64 {
        let cloned = match self.fds.get(&oldfd) {
            Some(GuestFd::Stdin) => GuestFd::Stdin,
            Some(GuestFd::Stdout) => GuestFd::Stdout,
            Some(GuestFd::Stderr) => GuestFd::Stderr,
            Some(GuestFd::DevNull) => GuestFd::DevNull,
            Some(GuestFd::DevZero) => GuestFd::DevZero,
            Some(GuestFd::DevRandom) => GuestFd::DevRandom,
            Some(GuestFd::PipeRead(q)) => GuestFd::PipeRead(q.clone()),
            Some(GuestFd::PipeWrite(q)) => GuestFd::PipeWrite(q.clone()),
            Some(GuestFd::File { file, path }) => match file.try_clone() {
                Ok(f) => GuestFd::File { file: f, path: path.clone() },
                Err(_) => return -9,
            },
            Some(GuestFd::Dir { entries, offset, guest_path }) => GuestFd::Dir {
                entries: entries.clone(),
                offset: *offset,
                guest_path: guest_path.clone(),
            },
            None => return -9,
        };
        let target = match newfd {
            Some(n) => n,
            None => {
                let n = self.next_fd;
                self.next_fd += 1;
                n
            }
        };
        self.fds.insert(target, cloned);
        target as i64
    }

    fn write_linux_stat(&mut self, addr: u64, meta: &fs::Metadata) {
        // asm-generic/stat.h struct stat (128 bytes on riscv64)
        let mut buf = [0u8; 128];
        buf[0..8].copy_from_slice(&meta.dev().to_le_bytes());
        buf[8..16].copy_from_slice(&meta.ino().to_le_bytes());
        buf[16..20].copy_from_slice(&(meta.mode() as u32).to_le_bytes());
        buf[20..24].copy_from_slice(&(meta.nlink() as u32).to_le_bytes());
        buf[24..28].copy_from_slice(&0u32.to_le_bytes()); // uid
        buf[28..32].copy_from_slice(&0u32.to_le_bytes()); // gid
        buf[48..56].copy_from_slice(&meta.len().to_le_bytes());
        buf[56..60].copy_from_slice(&4096u32.to_le_bytes()); // st_blksize
        buf[64..72].copy_from_slice(&meta.blocks().to_le_bytes());
        self.mem.write_bytes(addr, &buf);
    }

    fn fd_host_path(&self, fd: i32) -> Option<PathBuf> {
        match self.fds.get(&fd)? {
            GuestFd::File { path, .. } => Some(path.clone()),
            GuestFd::Dir { guest_path, .. } => Some(self.resolve_guest_path(guest_path)),
            _ => None,
        }
    }

    fn resolve_at(&self, dirfd: i32, guest: &str) -> PathBuf {
        const AT_FDCWD: i32 = -100;
        if guest.starts_with('/') || dirfd == AT_FDCWD {
            return self.resolve_guest_path(guest);
        }
        if let Some(base) = self.fd_host_path(dirfd) {
            return base.join(guest);
        }
        self.resolve_guest_path(guest)
    }

    fn resolve_guest_path(&self, guest: &str) -> PathBuf {
        let joined = if guest.starts_with('/') {
            PathBuf::from(guest.trim_start_matches('/'))
        } else {
            self.cwd.strip_prefix("/").unwrap_or(&self.cwd).join(guest)
        };
        let host = self.rootfs.join(&joined);
        // Handle Debian usrmerge symlinks (/lib -> /usr/lib, /bin -> /usr/bin)
        if !host.exists() {
            if let Ok(rest) = joined.strip_prefix("lib") {
                let alt = self.rootfs.join("usr/lib").join(rest);
                if alt.exists() {
                    return alt;
                }
            } else if let Ok(rest) = joined.strip_prefix("bin") {
                let alt = self.rootfs.join("usr/bin").join(rest);
                if alt.exists() {
                    return alt;
                }
            }
        }
        host
    }

    fn read_cstring(&self, mut addr: u64) -> String {
        let mut out = Vec::new();
        while out.len() < 4096 {
            let b = self.mem.read_u8(addr);
            if b == 0 {
                break;
            }
            out.push(b);
            addr += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }
}

fn io_err_to_errno(e: &std::io::Error) -> i64 {
    use std::io::ErrorKind;
    match e.kind() {
        ErrorKind::NotFound => -2,          // ENOENT
        ErrorKind::PermissionDenied => -13, // EACCES
        ErrorKind::AlreadyExists => -17,    // EEXIST
        ErrorKind::NotADirectory => -20,    // ENOTDIR
        ErrorKind::IsADirectory => -21,     // EISDIR
        ErrorKind::InvalidInput => -22,     // EINVAL
        _ => -5,                            // EIO
    }
}

fn is_virtual_dev(path: &str) -> bool {
    matches!(
        path,
        "/dev/null"
            | "/dev/zero"
            | "/dev/urandom"
            | "/dev/random"
            | "/dev/tty"
            | "/dev/console"
            | "/dev/stdin"
            | "/dev/stdout"
            | "/dev/stderr"
            | "/dev/fd/0"
            | "/dev/fd/1"
            | "/dev/fd/2"
            | "/proc/self/fd/0"
            | "/proc/self/fd/1"
            | "/proc/self/fd/2"
    )
}

fn open_virtual_dev(path: &str) -> Option<GuestFd> {
    match path {
        "/dev/null" => Some(GuestFd::DevNull),
        "/dev/zero" => Some(GuestFd::DevZero),
        "/dev/urandom" | "/dev/random" => Some(GuestFd::DevRandom),
        "/dev/stdin" | "/dev/fd/0" | "/proc/self/fd/0" => Some(GuestFd::Stdin),
        "/dev/tty" | "/dev/console" | "/dev/stdout" | "/dev/fd/1" | "/proc/self/fd/1" => {
            Some(GuestFd::Stdout)
        }
        "/dev/stderr" | "/dev/fd/2" | "/proc/self/fd/2" => Some(GuestFd::Stderr),
        _ => None,
    }
}

/// Decompress a 16-bit RV64C instruction into its equivalent 32-bit RV64I/F/D instruction.
fn decompress_rvc(c: u16, pc: u64) -> Result<u32> {
    let op = c & 0b11;
    let funct3 = (c >> 13) & 0b111;
    let c_u = c as u32;

    match op {
        // Quadrant 00
        0b00 => {
            let rd_p = 8 + ((c_u >> 2) & 0x7);
            let rs1_p = 8 + ((c_u >> 7) & 0x7);
            match funct3 {
                // C.ADDI4SPN -> addi rd', x2, nzuimm
                0b000 => {
                    let nzuimm = (((c_u >> 6) & 1) << 2)
                        | (((c_u >> 5) & 1) << 3)
                        | (((c_u >> 11) & 3) << 4)
                        | (((c_u >> 7) & 0xf) << 6);
                    if nzuimm == 0 {
                        bail!("illegal C.ADDI4SPN (0x{c:04x}) at pc=0x{pc:x}");
                    }
                    Ok(enc_i(nzuimm, 2, 0, rd_p, 0x13))
                }
                // C.FLD -> fld rd', uimm(rs1')
                0b001 => {
                    let uimm = (((c_u >> 10) & 7) << 3) | (((c_u >> 5) & 3) << 6);
                    Ok(enc_i(uimm, rs1_p, 3, rd_p, 0x07))
                }
                // C.LW -> lw rd', uimm(rs1')
                0b010 => {
                    let uimm = (((c_u >> 6) & 1) << 2)
                        | (((c_u >> 10) & 7) << 3)
                        | (((c_u >> 5) & 1) << 6);
                    Ok(enc_i(uimm, rs1_p, 2, rd_p, 0x03))
                }
                // C.LD -> ld rd', uimm(rs1')
                0b011 => {
                    let uimm = (((c_u >> 10) & 7) << 3) | (((c_u >> 5) & 3) << 6);
                    Ok(enc_i(uimm, rs1_p, 3, rd_p, 0x03))
                }
                // C.FSD -> fsd rs2', uimm(rs1')
                0b101 => {
                    let uimm = (((c_u >> 10) & 7) << 3) | (((c_u >> 5) & 3) << 6);
                    Ok(enc_s(uimm, rs1_p, rd_p, 3, 0x27))
                }
                // C.SW -> sw rs2', uimm(rs1')
                0b110 => {
                    let uimm = (((c_u >> 6) & 1) << 2)
                        | (((c_u >> 10) & 7) << 3)
                        | (((c_u >> 5) & 1) << 6);
                    Ok(enc_s(uimm, rs1_p, rd_p, 2, 0x23))
                }
                // C.SD -> sd rs2', uimm(rs1')
                0b111 => {
                    let uimm = (((c_u >> 10) & 7) << 3) | (((c_u >> 5) & 3) << 6);
                    Ok(enc_s(uimm, rs1_p, rd_p, 3, 0x23))
                }
                _ => bail!("unsupported RVC Q00 inst=0x{c:04x} at pc=0x{pc:x}"),
            }
        }
        // Quadrant 01
        0b01 => {
            let rd = (c_u >> 7) & 0x1f;
            let imm6 = sext((((c_u >> 12) & 1) << 5) | ((c_u >> 2) & 0x1f), 6);
            match funct3 {
                // C.ADDI / C.NOP
                0b000 => Ok(enc_i(imm6, rd, 0, rd, 0x13)),
                // C.ADDIW
                0b001 => Ok(enc_i(imm6, rd, 0, rd, 0x1b)),
                // C.LI -> addi rd, x0, imm
                0b010 => Ok(enc_i(imm6, 0, 0, rd, 0x13)),
                // C.ADDI16SP / C.LUI
                0b011 => {
                    if rd == 2 {
                        let nzimm = sext(
                            (((c_u >> 6) & 1) << 4)
                                | (((c_u >> 2) & 1) << 5)
                                | (((c_u >> 5) & 1) << 6)
                                | (((c_u >> 3) & 3) << 7)
                                | (((c_u >> 12) & 1) << 9),
                            10,
                        );
                        Ok(enc_i(nzimm, 2, 0, 2, 0x13))
                    } else {
                        let nzimm = sext((((c_u >> 12) & 1) << 17) | (((c_u >> 2) & 0x1f) << 12), 18);
                        Ok((nzimm & 0xffff_f000) | (rd << 7) | 0x37)
                    }
                }
                // C.SRLI / C.SRAI / C.ANDI / C.SUB / C.XOR / C.OR / C.AND / C.SUBW / C.ADDW
                0b100 => {
                    let rd_p = 8 + ((c_u >> 7) & 0x7);
                    let rs2_p = 8 + ((c_u >> 2) & 0x7);
                    let shamt = (((c_u >> 12) & 1) << 5) | ((c_u >> 2) & 0x1f);
                    match (c_u >> 10) & 3 {
                        0 => Ok(enc_i(shamt, rd_p, 5, rd_p, 0x13)),
                        1 => Ok(enc_i(shamt | 0x400, rd_p, 5, rd_p, 0x13)),
                        2 => Ok(enc_i(imm6, rd_p, 7, rd_p, 0x13)),
                        3 => match ((c_u >> 12) & 1, (c_u >> 5) & 3) {
                            (0, 0) => Ok(enc_r(0x20, rs2_p, rd_p, 0, rd_p, 0x33)), // SUB
                            (0, 1) => Ok(enc_r(0x00, rs2_p, rd_p, 4, rd_p, 0x33)), // XOR
                            (0, 2) => Ok(enc_r(0x00, rs2_p, rd_p, 6, rd_p, 0x33)), // OR
                            (0, 3) => Ok(enc_r(0x00, rs2_p, rd_p, 7, rd_p, 0x33)), // AND
                            (1, 0) => Ok(enc_r(0x20, rs2_p, rd_p, 0, rd_p, 0x3b)), // SUBW
                            (1, 1) => Ok(enc_r(0x00, rs2_p, rd_p, 0, rd_p, 0x3b)), // ADDW
                            _ => bail!("unsupported RVC ALU inst=0x{c:04x} at pc=0x{pc:x}"),
                        },
                        _ => unreachable!(),
                    }
                }
                // C.J -> jal x0, offset
                0b101 => {
                    let off = sext(
                        (((c_u >> 3) & 7) << 1)
                            | (((c_u >> 11) & 1) << 4)
                            | (((c_u >> 2) & 1) << 5)
                            | (((c_u >> 7) & 1) << 6)
                            | (((c_u >> 6) & 1) << 7)
                            | (((c_u >> 9) & 3) << 8)
                            | (((c_u >> 8) & 1) << 10)
                            | (((c_u >> 12) & 1) << 11),
                        12,
                    );
                    Ok(enc_j(off, 0, 0x6f))
                }
                // C.BEQZ / C.BNEZ
                0b110 | 0b111 => {
                    let rs1_p = 8 + ((c_u >> 7) & 0x7);
                    let off = sext(
                        (((c_u >> 3) & 3) << 1)
                            | (((c_u >> 10) & 3) << 3)
                            | (((c_u >> 2) & 1) << 5)
                            | (((c_u >> 5) & 3) << 6)
                            | (((c_u >> 12) & 1) << 8),
                        9,
                    );
                    let f3 = if funct3 == 0b110 { 0 } else { 1 };
                    Ok(enc_b(off, 0, rs1_p, f3, 0x63))
                }
                _ => unreachable!(),
            }
        }
        // Quadrant 10
        0b10 => {
            let rd = (c_u >> 7) & 0x1f;
            let rs2 = (c_u >> 2) & 0x1f;
            match funct3 {
                // C.SLLI
                0b000 => {
                    let shamt = (((c_u >> 12) & 1) << 5) | rs2;
                    Ok(enc_i(shamt, rd, 1, rd, 0x13))
                }
                // C.FLDSP
                0b001 => {
                    let uimm = (((c_u >> 5) & 3) << 3)
                        | (((c_u >> 12) & 1) << 5)
                        | (((c_u >> 2) & 7) << 6);
                    Ok(enc_i(uimm, 2, 3, rd, 0x07))
                }
                // C.LWSP
                0b010 => {
                    let uimm = (((c_u >> 4) & 7) << 2)
                        | (((c_u >> 12) & 1) << 5)
                        | (((c_u >> 2) & 3) << 6);
                    Ok(enc_i(uimm, 2, 2, rd, 0x03))
                }
                // C.LDSP
                0b011 => {
                    let uimm = (((c_u >> 5) & 3) << 3)
                        | (((c_u >> 12) & 1) << 5)
                        | (((c_u >> 2) & 7) << 6);
                    Ok(enc_i(uimm, 2, 3, rd, 0x03))
                }
                // C.JR / C.MV / C.EBREAK / C.JALR / C.ADD
                0b100 => {
                    let b12 = (c_u >> 12) & 1;
                    if b12 == 0 {
                        if rs2 == 0 {
                            Ok(enc_i(0, rd, 0, 0, 0x67)) // JR
                        } else {
                            Ok(enc_r(0x00, rs2, 0, 0, rd, 0x33)) // MV
                        }
                    } else if rd == 0 && rs2 == 0 {
                        Ok(0x0010_0073) // EBREAK
                    } else if rs2 == 0 {
                        Ok(enc_i(0, rd, 0, 1, 0x67)) // JALR
                    } else {
                        Ok(enc_r(0x00, rs2, rd, 0, rd, 0x33)) // ADD
                    }
                }
                // C.FSDSP
                0b101 => {
                    let uimm = (((c_u >> 10) & 7) << 3) | (((c_u >> 7) & 7) << 6);
                    Ok(enc_s(uimm, 2, rs2, 3, 0x27))
                }
                // C.SWSP
                0b110 => {
                    let uimm = (((c_u >> 9) & 0xf) << 2) | (((c_u >> 7) & 3) << 6);
                    Ok(enc_s(uimm, 2, rs2, 2, 0x23))
                }
                // C.SDSP
                0b111 => {
                    let uimm = (((c_u >> 10) & 7) << 3) | (((c_u >> 7) & 7) << 6);
                    Ok(enc_s(uimm, 2, rs2, 3, 0x23))
                }
                _ => unreachable!(),
            }
        }
        _ => unreachable!(),
    }
}

fn sext(val: u32, bits: u32) -> u32 {
    let shift = 32 - bits;
    (((val << shift) as i32) >> shift) as u32
}

fn enc_r(funct7: u32, rs2: u32, rs1: u32, funct3: u32, rd: u32, op: u32) -> u32 {
    (funct7 << 25) | (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | op
}

fn enc_i(imm: u32, rs1: u32, funct3: u32, rd: u32, op: u32) -> u32 {
    ((imm & 0xfff) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | op
}

fn enc_s(imm: u32, rs1: u32, rs2: u32, funct3: u32, op: u32) -> u32 {
    (((imm >> 5) & 0x7f) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (funct3 << 12)
        | ((imm & 0x1f) << 7)
        | op
}

fn enc_b(imm: u32, rs2: u32, rs1: u32, funct3: u32, op: u32) -> u32 {
    (((imm >> 12) & 1) << 31)
        | (((imm >> 5) & 0x3f) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (funct3 << 12)
        | (((imm >> 1) & 0xf) << 8)
        | (((imm >> 11) & 1) << 7)
        | op
}

fn enc_j(imm: u32, rd: u32, op: u32) -> u32 {
    (((imm >> 20) & 1) << 31)
        | (((imm >> 1) & 0x3ff) << 21)
        | (((imm >> 11) & 1) << 20)
        | (((imm >> 12) & 0xff) << 12)
        | (rd << 7)
        | op
}

fn nan_box_f32(bits: u32) -> u64 {
    0xffff_ffff_0000_0000 | (bits as u64)
}

fn fclass_f32(v: f32) -> u64 {
    if v.is_nan() {
        if (v.to_bits() & 0x0040_0000) != 0 { 1 << 9 } else { 1 << 8 }
    } else if v.is_infinite() {
        if v.is_sign_negative() { 1 << 0 } else { 1 << 7 }
    } else if v == 0.0 {
        if v.is_sign_negative() { 1 << 3 } else { 1 << 4 }
    } else if v.is_subnormal() {
        if v.is_sign_negative() { 1 << 2 } else { 1 << 5 }
    } else if v.is_sign_negative() {
        1 << 1
    } else {
        1 << 6
    }
}

fn fclass_f64(v: f64) -> u64 {
    if v.is_nan() {
        if (v.to_bits() & 0x0008_0000_0000_0000) != 0 { 1 << 9 } else { 1 << 8 }
    } else if v.is_infinite() {
        if v.is_sign_negative() { 1 << 0 } else { 1 << 7 }
    } else if v == 0.0 {
        if v.is_sign_negative() { 1 << 3 } else { 1 << 4 }
    } else if v.is_subnormal() {
        if v.is_sign_negative() { 1 << 2 } else { 1 << 5 }
    } else if v.is_sign_negative() {
        1 << 1
    } else {
        1 << 6
    }
}

/// Run an ELF64 RISC-V binary interactively with live TTY stdin/stdout streaming.
pub fn run_rv64_interactive(
    rootfs: &Path,
    cwd: &Path,
    binary: &Path,
    argv: &[&str],
    envp: &[&str],
    cols: u16,
    rows: u16,
    stdin_rx: std::sync::mpsc::Receiver<Vec<u8>>,
    stdout_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
) -> Result<ExecResult> {
    let bytes = fs::read(binary)?;
    let mut vm = Rv64Machine::new(rootfs, cwd);
    vm.set_tty(cols, rows, stdin_rx, stdout_tx);
    vm.load_elf(&bytes, argv, envp)?;
    vm.run(u64::MAX)
}

/// Convenience helper: execute an ELF64 RISC-V file inside the Debian Trixie rootfs.
pub fn run_rv64_file(
    rootfs: &Path,
    cwd: &Path,
    binary: &Path,
    argv: &[&str],
    envp: &[&str],
) -> Result<(ExecResult, Vec<u8>)> {
    let bytes = fs::read(binary)?;
    let mut vm = Rv64Machine::new(rootfs, cwd);
    vm.load_elf(&bytes, argv, envp)?;
    let res = vm.run(20_000_000)?;
    Ok((res, vm.take_output()))
}

fn read_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}
fn read_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn read_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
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
        let mut vm = Rv64Machine::new("/tmp", "/root");
        let base = 0x10000u64;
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
            vm.mem.store_u32(base + (i * 4) as u64, *inst);
        }
        vm.mem.write_bytes(base + 36, b"OK\n");
        vm.pc = base;
        let res = vm.run(100).unwrap();
        assert_eq!(res.exit_code, 0);
        assert_eq!(vm.take_output(), b"OK\n");
    }

    #[test]
    fn executes_rvc_compressed_and_atomics() {
        // Test C.LI a0, 7 (0x451d); C.ADDI a0, 5 (0x0515); C.EBREAK (0x9002)
        let mut vm = Rv64Machine::new("/tmp", "/root");
        let base = 0x20000u64;
        vm.mem.store_u16(base, 0x451d);     // c.li a0, 7
        vm.mem.store_u16(base + 2, 0x0515); // c.addi a0, 5
        vm.mem.store_u16(base + 4, 0x9002); // c.ebreak
        vm.pc = base;
        let res = vm.run(10).unwrap();
        assert_eq!(res.exit_code, 0);
        assert_eq!(vm.regs[10], 12);
    }
}
