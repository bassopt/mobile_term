//! RV64GC (IMAFDC + Zicsr) instruction interpreter.

use super::mem::Mem;
use anyhow::{bail, Result};

/// Why [`Cpu::step`] stopped, if it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trap {
    None,
    Ecall,
    Break,
}

#[derive(Clone)]
pub struct Cpu {
    pub regs: [u64; 32],
    pub fregs: [u64; 32], // IEEE 754 NaN-boxed f32 / f64
    pub fcsr: u32,
    pub pc: u64,
    pub instret: u64,
    pub lr_addr: Option<u64>,
    pub mem: Mem,
}

impl Cpu {
    pub fn new(mem: Mem) -> Self {
        Self { regs: [0; 32], fregs: [0; 32], fcsr: 0, pc: 0, instret: 0, lr_addr: None, mem }
    }

    pub fn step(&mut self) -> Result<Trap> {
        self.regs[0] = 0;
        let (inst, inst_len) = self.mem.fetch(self.pc, expand_rvc);

        let opcode = inst & 0x7f;
        let rd = ((inst >> 7) & 0x1f) as usize;
        let funct3 = (inst >> 12) & 0x7;
        let rs1 = ((inst >> 15) & 0x1f) as usize;
        let rs2 = ((inst >> 20) & 0x1f) as usize;
        let funct7 = (inst >> 25) & 0x7f;
        let mut next_pc = self.pc.wrapping_add(inst_len);
        let mut trap = Trap::None;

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
            0x0f => {
                if funct3 == 1 {
                    self.mem.flush_icache();
                }
            }
            // SYSTEM (ECALL / EBREAK / Zicsr)
            0x73 => {
                if funct3 == 0 {
                    if inst == 0x0000_0073 {
                        trap = Trap::Ecall;
                    } else if inst == 0x0010_0073 {
                        trap = Trap::Break;
                    }
                } else {
                    self.exec_csr(inst, rd, funct3, rs1);
                }
            }
            _ => bail!("unsupported RV64 opcode 0x{opcode:02x} (inst=0x{inst:08x}) at pc=0x{:x}", self.pc),
        }
        self.regs[0] = 0;
        self.pc = next_pc;
        self.instret += 1;
        Ok(trap)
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

}

/// Every 16-bit encoding decompressed once; invalid ones become the illegal
/// all-zero instruction.
#[inline]
pub(super) fn expand_rvc(c: u16) -> u32 {
    static TABLE: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| (0..=u16::MAX).map(|c| if c & 3 == 3 { 0 } else { decompress_rvc(c, 0).unwrap_or(0) }).collect())[c as usize]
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

