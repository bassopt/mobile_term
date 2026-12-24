use super::cpu::{Cpu, Trap};
use super::mem::Mem;

fn run(code: &[u8], steps: usize) -> (Cpu, Trap) {
    let mut mem = Mem::new();
    mem.write_bytes(0x10000, code);
    let mut cpu = Cpu::new(mem);
    cpu.pc = 0x10000;
    let mut trap = Trap::None;
    for _ in 0..steps {
        trap = cpu.step().unwrap();
        if trap != Trap::None {
            break;
        }
    }
    (cpu, trap)
}

#[test]
fn executes_compressed_instructions() {
    // c.li a0, 7; c.addi a0, 5; c.ebreak
    let (cpu, trap) = run(&[0x1d, 0x45, 0x15, 0x05, 0x02, 0x90], 10);
    assert_eq!((cpu.regs[10], trap), (12, Trap::Break));
}

#[test]
fn forked_memory_is_copy_on_write() {
    let mut a = Mem::new();
    a.write_u8(0x5000, 1);
    let mut b = a.clone();
    b.write_u8(0x5000, 2);
    assert_eq!((a.read_u8(0x5000), b.read_u8(0x5000)), (1, 2));
    b.zero_range(0x4000, 0x10000);
    assert_eq!((a.read_u8(0x5000), b.read_u8(0x5000)), (1, 0));
}

#[test]
fn fast_path_matches_the_reference_interpreter() {
    use super::fast::{Kind, Op};
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    const OPCODES: [u32; 11] = [0x37, 0x17, 0x6f, 0x67, 0x63, 0x03, 0x23, 0x13, 0x1b, 0x33, 0x3b];
    let mut checked = 0;
    for round in 0..400_000 {
        let mut inst = (random() as u32 & !0x7f) | OPCODES[round % OPCODES.len()];
        if matches!(inst & 0x7f, 0x33 | 0x3b) {
            let funct7 = [0, 0x20, 1][random() as usize % 3];
            inst = inst & 0x01ff_ffff | funct7 << 25;
        }
        if Op::decode(inst).kind == Kind::Slow {
            continue;
        }
        let mut mem = Mem::new();
        mem.write_bytes(0x10000, &inst.to_le_bytes());
        let mut cpu = Cpu::new(mem);
        cpu.pc = 0x10000;
        for r in 1..32 {
            cpu.regs[r] = match random() % 4 {
                0 => random() % 4,
                1 => u64::MAX - random() % 3,
                2 => 1 << (random() % 64),
                _ => random(),
            };
        }
        // Keep memory operands on a mapped page.
        if matches!(inst & 0x7f, 0x03 | 0x23) {
            let base = (inst >> 15 & 31) as usize;
            if base != 0 {
                cpu.regs[base] = 0x20800;
            }
        }
        for i in 0..1024 {
            cpu.mem.store_u64(0x20000 + i * 8, random());
        }
        let mut fast = cpu.clone();
        let slow_result = cpu.step().map_err(drop);
        let (ran, fast_result) = fast.run(1);
        assert_eq!(ran, 1);
        assert_eq!(fast_result.map_err(drop), slow_result, "{inst:08x}");
        assert_eq!(cpu.mem.fault.get(), fast.mem.fault.get(), "{inst:08x}");
        if !cpu.mem.fault.get() {
            assert_eq!((fast.pc, fast.regs, fast.instret), (cpu.pc, cpu.regs, cpu.instret), "{inst:08x}");
            assert_eq!(fast.mem.read_bytes(0x20000, 8192), cpu.mem.read_bytes(0x20000, 8192), "{inst:08x}");
        }
        checked += 1;
    }
    assert!(checked > 100_000);
}
