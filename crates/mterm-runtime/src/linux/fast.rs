//! The fast path: each instruction is decoded once into an [`Op`], and runs of
//! common integer instructions execute in one loop. Everything else goes to
//! [`Cpu::step`], which is also the reference for what each [`Op`] must do.

use super::cpu::{Cpu, Trap};
use anyhow::Result;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Slow,
    Lui, Auipc, Jal, Jalr,
    Beq, Bne, Blt, Bge, Bltu, Bgeu,
    Lb, Lh, Lw, Ld, Lbu, Lhu, Lwu,
    Sb, Sh, Sw, Sd,
    Addi, Slli, Slti, Sltiu, Xori, Srli, Srai, Ori, Andi,
    Addiw, Slliw, Srliw, Sraiw,
    Add, Sub, Sll, Slt, Sltu, Xor, Srl, Sra, Or, And, Mul,
    Addw, Subw, Sllw, Srlw, Sraw, Mulw,
}

/// A decoded instruction. `imm` holds the immediate or shift amount.
#[derive(Clone, Copy)]
pub struct Op {
    pub kind: Kind,
    pub rd: u8,
    pub rs1: u8,
    pub rs2: u8,
    pub imm: i32,
}

impl Op {
    pub const SLOW: Self = Self { kind: Kind::Slow, rd: 0, rs1: 0, rs2: 0, imm: 0 };

    pub fn decode(inst: u32) -> Self {
        use Kind::*;
        let funct3 = (inst >> 12) & 7;
        let funct7 = inst >> 25;
        let imm_i = (inst as i32) >> 20;
        let shamt = ((inst >> 20) & 0x3f) as i32;
        let (kind, imm) = match inst & 0x7f {
            0x37 => (Lui, (inst & 0xffff_f000) as i32),
            0x17 => (Auipc, (inst & 0xffff_f000) as i32),
            0x6f => {
                let v = (((inst >> 21) & 0x3ff) << 1)
                    | (((inst >> 20) & 1) << 11)
                    | (((inst >> 12) & 0xff) << 12)
                    | ((inst >> 31) << 20);
                (Jal, ((v << 11) as i32) >> 11)
            }
            0x67 => (Jalr, imm_i),
            0x63 => {
                let v = (((inst >> 8) & 0xf) << 1)
                    | (((inst >> 25) & 0x3f) << 5)
                    | (((inst >> 7) & 1) << 11)
                    | ((inst >> 31) << 12);
                let kind = match funct3 {
                    0 => Beq,
                    1 => Bne,
                    4 => Blt,
                    5 => Bge,
                    6 => Bltu,
                    7 => Bgeu,
                    _ => Slow,
                };
                (kind, ((v << 19) as i32) >> 19)
            }
            0x03 => {
                let kind = [Lb, Lh, Lw, Ld, Lbu, Lhu, Lwu, Slow][funct3 as usize];
                (kind, imm_i)
            }
            0x23 => {
                let kind = [Sb, Sh, Sw, Sd, Slow, Slow, Slow, Slow][funct3 as usize];
                (kind, ((imm_i >> 5) << 5) | ((inst >> 7) & 0x1f) as i32)
            }
            0x13 => match funct3 {
                1 => (Slli, shamt),
                5 => (if (inst >> 30) & 1 != 0 { Srai } else { Srli }, shamt),
                _ => ([Addi, Slow, Slti, Sltiu, Xori, Slow, Ori, Andi][funct3 as usize], imm_i),
            },
            0x1b => match funct3 {
                0 => (Addiw, imm_i),
                1 => (Slliw, shamt & 0x1f),
                5 => (if (inst >> 30) & 1 != 0 { Sraiw } else { Srliw }, shamt & 0x1f),
                _ => (Slow, 0),
            },
            0x33 => {
                let kind = match (funct3, funct7) {
                    (0, 0x00) => Add,
                    (0, 0x20) => Sub,
                    (0, 0x01) => Mul,
                    (1, 0x00) => Sll,
                    (2, 0x00) => Slt,
                    (3, 0x00) => Sltu,
                    (4, 0x00) => Xor,
                    (5, 0x00) => Srl,
                    (5, 0x20) => Sra,
                    (6, 0x00) => Or,
                    (7, 0x00) => And,
                    _ => Slow, // divisions and high multiplies
                };
                (kind, 0)
            }
            0x3b => {
                let kind = match (funct3, funct7) {
                    (0, 0x00) => Addw,
                    (0, 0x20) => Subw,
                    (0, 0x01) => Mulw,
                    (1, 0x00) => Sllw,
                    (5, 0x00) => Srlw,
                    (5, 0x20) => Sraw,
                    _ => Slow,
                };
                (kind, 0)
            }
            _ => (Slow, 0),
        };
        Self {
            kind,
            rd: ((inst >> 7) & 0x1f) as u8,
            rs1: ((inst >> 15) & 0x1f) as u8,
            rs2: ((inst >> 20) & 0x1f) as u8,
            imm,
        }
    }
}

impl Cpu {
    /// Execute up to `budget` instructions, stopping early at a trap or a memory
    /// fault (which leaves `pc` on the faulting instruction). Returns how many ran.
    pub fn run(&mut self, budget: u32) -> (u32, Result<Trap>) {
        let mut pc = self.pc;
        let mut done = 0;
        // Instructions executed here rather than in `step`, which counts its own.
        let mut inline = 0u64;
        let result = loop {
            if done >= budget {
                break Ok(Trap::None);
            }
            let (op, len) = self.mem.op(pc);
            if self.mem.fault.get() {
                break Ok(Trap::None);
            }
            done += 1;
            if op.kind == Kind::Slow {
                self.pc = pc;
                self.instret += std::mem::take(&mut inline);
                match self.step() {
                    Ok(Trap::None) if !self.mem.fault.get() => {
                        pc = self.pc;
                        continue;
                    }
                    other => {
                        if self.mem.fault.get() {
                            self.pc = pc;
                        }
                        return (done, other);
                    }
                }
            }
            // Indices are masked so that the compiler can drop the bounds checks.
            let (rd, rs1, rs2) = (op.rd as usize & 31, op.rs1 as usize & 31, op.rs2 as usize & 31);
            let a = self.regs[rs1];
            let b = self.regs[rs2];
            let imm = op.imm as i64 as u64;
            let mut next = pc.wrapping_add(len);
            let word = |v: u32| v as i32 as i64 as u64;

            macro_rules! branch {
                ($taken:expr) => {{
                    if $taken {
                        next = pc.wrapping_add(imm);
                    }
                    pc = next;
                    inline += 1;
                    continue;
                }};
            }
            macro_rules! load {
                ($value:expr) => {{
                    let value = $value;
                    if self.mem.fault.get() {
                        break Ok(Trap::None);
                    }
                    value
                }};
            }
            macro_rules! store {
                ($write:expr) => {{
                    $write;
                    if self.mem.fault.get() {
                        break Ok(Trap::None);
                    }
                    pc = next;
                    inline += 1;
                    continue;
                }};
            }
            let address = a.wrapping_add(imm);
            let value = match op.kind {
                Kind::Slow => unreachable!(),
                Kind::Lui => imm,
                Kind::Auipc => pc.wrapping_add(imm),
                Kind::Jal => {
                    let link = next;
                    next = pc.wrapping_add(imm);
                    link
                }
                Kind::Jalr => {
                    let link = next;
                    next = address & !1;
                    link
                }
                Kind::Beq => branch!(a == b),
                Kind::Bne => branch!(a != b),
                Kind::Blt => branch!((a as i64) < (b as i64)),
                Kind::Bge => branch!((a as i64) >= (b as i64)),
                Kind::Bltu => branch!(a < b),
                Kind::Bgeu => branch!(a >= b),
                Kind::Lb => load!(self.mem.read_u8(address) as i8 as i64 as u64),
                Kind::Lh => load!(self.mem.load_u16(address) as i16 as i64 as u64),
                Kind::Lw => load!(word(self.mem.load_u32(address))),
                Kind::Ld => load!(self.mem.load_u64(address)),
                Kind::Lbu => load!(self.mem.read_u8(address) as u64),
                Kind::Lhu => load!(self.mem.load_u16(address) as u64),
                Kind::Lwu => load!(self.mem.load_u32(address) as u64),
                Kind::Sb => store!(self.mem.write_u8(address, b as u8)),
                Kind::Sh => store!(self.mem.store_u16(address, b as u16)),
                Kind::Sw => store!(self.mem.store_u32(address, b as u32)),
                Kind::Sd => store!(self.mem.store_u64(address, b)),
                Kind::Addi => address,
                Kind::Slli => a << (imm & 0x3f),
                Kind::Slti => ((a as i64) < (imm as i64)) as u64,
                Kind::Sltiu => (a < imm) as u64,
                Kind::Xori => a ^ imm,
                Kind::Srli => a >> (imm & 0x3f),
                Kind::Srai => ((a as i64) >> (imm & 0x3f)) as u64,
                Kind::Ori => a | imm,
                Kind::Andi => a & imm,
                Kind::Addiw => word((a as u32).wrapping_add(imm as u32)),
                Kind::Slliw => word((a as u32) << (imm & 0x1f)),
                Kind::Srliw => word((a as u32) >> (imm & 0x1f)),
                Kind::Sraiw => word(((a as i32) >> (imm & 0x1f)) as u32),
                Kind::Add => a.wrapping_add(b),
                Kind::Sub => a.wrapping_sub(b),
                Kind::Sll => a << (b & 0x3f),
                Kind::Slt => ((a as i64) < (b as i64)) as u64,
                Kind::Sltu => (a < b) as u64,
                Kind::Xor => a ^ b,
                Kind::Srl => a >> (b & 0x3f),
                Kind::Sra => ((a as i64) >> (b & 0x3f)) as u64,
                Kind::Or => a | b,
                Kind::And => a & b,
                Kind::Mul => a.wrapping_mul(b),
                Kind::Addw => word((a as u32).wrapping_add(b as u32)),
                Kind::Subw => word((a as u32).wrapping_sub(b as u32)),
                Kind::Sllw => word((a as u32) << (b & 0x1f)),
                Kind::Srlw => word((a as u32) >> (b & 0x1f)),
                Kind::Sraw => word(((a as i32) >> (b & 0x1f)) as u32),
                Kind::Mulw => word((a as u32).wrapping_mul(b as u32)),
            };
            self.regs[rd] = value;
            self.regs[0] = 0;
            pc = next;
            inline += 1;
        };
        self.pc = pc;
        self.instret += inline;
        (done, result)
    }
}
