//! Sparse paged guest memory. Pages are shared copy-on-write between a process
//! and its forked children.

use super::cpu::expand_rvc;
use super::fast::Op;
use std::cell::Cell;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

pub const PAGE_SHIFT: u64 = 12;
pub const PAGE_SIZE: usize = 1 << PAGE_SHIFT;
const PAGE_MASK: u64 = PAGE_SIZE as u64 - 1;
/// Per-process ceiling on resident guest memory (768 MiB).
const MAX_PAGES: usize = (768 << 20) / PAGE_SIZE;

type Page = [u8; PAGE_SIZE];

/// Multiplicative hash: page numbers are small integers, SipHash is wasted on them.
#[derive(Default, Clone)]
pub struct PageHasher(u64);
impl Hasher for PageHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = v.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(26);
    }
}

const TLB_SIZE: usize = 512;
const ICACHE_SIZE: usize = 1 << 14;

/// A fetched and decompressed instruction.
#[derive(Clone, Copy)]
struct Decoded {
    pc: u64,
    inst: u32,
    len: u32,
    op: Op,
}
const EMPTY: Decoded = Decoded { pc: u64::MAX, inst: 0, len: 0, op: Op::SLOW };

/// Direct-mapped cache of page pointers, to skip the hash lookup.
struct Tlb {
    tag: [Cell<u64>; TLB_SIZE],
    ptr: [Cell<*mut u8>; TLB_SIZE],
}

impl Tlb {
    fn new() -> Box<Self> {
        Box::new(Self {
            tag: std::array::from_fn(|_| Cell::new(u64::MAX)),
            ptr: std::array::from_fn(|_| Cell::new(std::ptr::null_mut())),
        })
    }
    #[inline]
    fn get(&self, idx: u64) -> Option<*mut u8> {
        let i = idx as usize % TLB_SIZE;
        (self.tag[i].get() == idx).then(|| self.ptr[i].get())
    }
    fn put(&self, idx: u64, ptr: *mut u8) {
        let i = idx as usize % TLB_SIZE;
        self.tag[i].set(idx);
        self.ptr[i].set(ptr);
    }
    fn flush(&self) {
        self.tag.iter().for_each(|t| t.set(u64::MAX));
    }
}

pub struct Mem {
    pages: HashMap<u64, Arc<Page>, BuildHasherDefault<PageHasher>>,
    read_tlb: Box<Tlb>,
    /// Only holds pages this address space owns exclusively.
    write_tlb: Box<Tlb>,
    /// Valid until `fence.i` or a change of mapping, as on real hardware.
    icache: Box<[Decoded; ICACHE_SIZE]>,
    /// Set on an access to the zero page or when the page limit is exceeded.
    pub fault: Cell<bool>,
}

// The TLBs only ever point into pages owned by `pages` of the same value.
unsafe impl Send for Mem {}

impl Clone for Mem {
    fn clone(&self) -> Self {
        // Every page becomes shared, so the next write must copy it.
        self.write_tlb.flush();
        Self { pages: self.pages.clone(), ..Self::new() }
    }
}

impl Default for Mem {
    fn default() -> Self {
        Self::new()
    }
}

impl Mem {
    pub fn new() -> Self {
        Self {
            pages: HashMap::default(),
            read_tlb: Tlb::new(),
            write_tlb: Tlb::new(),
            icache: Box::new([EMPTY; ICACHE_SIZE]),
            fault: Default::default(),
        }
    }

    pub fn resident_bytes(&self) -> u64 {
        (self.pages.len() * PAGE_SIZE) as u64
    }

    /// Pointer to the start of page `idx`, if it has ever been written.
    #[inline]
    fn read_ptr(&self, idx: u64) -> Option<*const u8> {
        if let Some(p) = self.read_tlb.get(idx) {
            return Some(p);
        }
        if idx == 0 {
            self.fault.set(true);
        }
        let ptr = self.pages.get(&idx)?.as_ptr() as *mut u8;
        self.read_tlb.put(idx, ptr);
        Some(ptr)
    }

    fn page(&self, idx: u64) -> Option<&Page> {
        // SAFETY: `read_ptr` returns a live page of `self`.
        self.read_ptr(idx).map(|p| unsafe { &*(p as *const Page) })
    }

    #[inline]
    fn write_ptr(&mut self, idx: u64) -> Option<*mut u8> {
        if let Some(p) = self.write_tlb.get(idx) {
            return Some(p);
        }
        if idx == 0 || (self.pages.len() >= MAX_PAGES && !self.pages.contains_key(&idx)) {
            self.fault.set(true);
            return None;
        }
        let page = self.pages.entry(idx).or_insert_with(|| Arc::new([0; PAGE_SIZE]));
        let ptr = Arc::make_mut(page).as_mut_ptr();
        // Copy-on-write may have moved the page.
        self.read_tlb.put(idx, ptr);
        self.write_tlb.put(idx, ptr);
        Some(ptr)
    }

    pub fn flush_icache(&mut self) {
        self.icache.fill(EMPTY);
    }

    /// The instruction at `pc` and its length, decoded once per address.
    #[inline]
    pub fn fetch(&mut self, pc: u64, expand: fn(u16) -> u32) -> (u32, u64) {
        let slot = (pc >> 1) as usize % ICACHE_SIZE;
        let d = &self.icache[slot];
        if d.pc == pc {
            return (d.inst, d.len as u64);
        }
        self.decode(pc, expand);
        let d = &self.icache[slot];
        (d.inst, d.len as u64)
    }

    /// Like [`Self::fetch`], for the fast path.
    #[inline]
    pub fn op(&mut self, pc: u64) -> (Op, u64) {
        let slot = (pc >> 1) as usize % ICACHE_SIZE;
        let d = &self.icache[slot];
        if d.pc == pc {
            return (d.op, d.len as u64);
        }
        self.decode(pc, expand_rvc);
        let d = &self.icache[slot];
        (d.op, d.len as u64)
    }

    #[cold]
    fn decode(&mut self, pc: u64, expand: fn(u16) -> u32) {
        let slot = (pc >> 1) as usize % ICACHE_SIZE;
        if self.read_ptr(pc >> PAGE_SHIFT).is_none() {
            self.fault.set(true);
        }
        let half = self.load_u16(pc);
        let (inst, len) = if half & 0b11 != 0b11 {
            (expand(half), 2)
        } else {
            (half as u32 | (self.load_u16(pc.wrapping_add(2)) as u32) << 16, 4)
        };
        self.icache[slot] = Decoded { pc, inst, len, op: Op::decode(inst) };
    }

    #[inline]
    fn load<const N: usize>(&self, addr: u64) -> [u8; N] {
        let off = (addr & PAGE_MASK) as usize;
        let mut out = [0u8; N];
        if off + N <= PAGE_SIZE {
            if let Some(p) = self.read_ptr(addr >> PAGE_SHIFT) {
                // SAFETY: `off + N` lies within the page.
                unsafe { std::ptr::copy_nonoverlapping(p.add(off), out.as_mut_ptr(), N) };
            }
        } else {
            out.copy_from_slice(&self.read_bytes(addr, N));
        }
        out
    }

    #[inline]
    fn store<const N: usize>(&mut self, addr: u64, bytes: [u8; N]) {
        let off = (addr & PAGE_MASK) as usize;
        if off + N <= PAGE_SIZE {
            if let Some(p) = self.write_ptr(addr >> PAGE_SHIFT) {
                // SAFETY: `off + N` lies within the page.
                unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(off), N) };
            }
        } else {
            self.write_bytes(addr, &bytes);
        }
    }

    pub fn read_u8(&self, addr: u64) -> u8 {
        self.load::<1>(addr)[0]
    }
    pub fn load_u16(&self, addr: u64) -> u16 {
        u16::from_le_bytes(self.load(addr))
    }
    pub fn load_u32(&self, addr: u64) -> u32 {
        u32::from_le_bytes(self.load(addr))
    }
    pub fn load_u64(&self, addr: u64) -> u64 {
        u64::from_le_bytes(self.load(addr))
    }
    pub fn write_u8(&mut self, addr: u64, v: u8) {
        self.store(addr, [v]);
    }
    pub fn store_u16(&mut self, addr: u64, v: u16) {
        self.store(addr, v.to_le_bytes());
    }
    pub fn store_u32(&mut self, addr: u64, v: u32) {
        self.store(addr, v.to_le_bytes());
    }
    pub fn store_u64(&mut self, addr: u64, v: u64) {
        self.store(addr, v.to_le_bytes());
    }

    pub fn read_bytes(&self, addr: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut done = 0;
        while done < len {
            let cur = addr.wrapping_add(done as u64);
            let off = (cur & PAGE_MASK) as usize;
            let chunk = (PAGE_SIZE - off).min(len - done);
            if let Some(p) = self.page(cur >> PAGE_SHIFT) {
                out[done..done + chunk].copy_from_slice(&p[off..off + chunk]);
            }
            done += chunk;
        }
        out
    }

    pub fn write_bytes(&mut self, addr: u64, data: &[u8]) {
        let mut done = 0;
        while done < data.len() {
            let cur = addr.wrapping_add(done as u64);
            let off = (cur & PAGE_MASK) as usize;
            let chunk = (PAGE_SIZE - off).min(data.len() - done);
            let Some(p) = self.write_ptr(cur >> PAGE_SHIFT) else { return };
            // SAFETY: `off + chunk` lies within the page.
            unsafe { std::ptr::copy_nonoverlapping(data[done..].as_ptr(), p.add(off), chunk) };
            done += chunk;
        }
    }

    /// Zero a range. Whole pages are simply dropped, so huge ranges cost nothing.
    pub fn zero_range(&mut self, addr: u64, len: u64) {
        let end = addr.saturating_add(len);
        self.read_tlb.flush();
        self.write_tlb.flush();
        self.flush_icache();
        let first = addr.saturating_add(PAGE_MASK) >> PAGE_SHIFT;
        let last = end >> PAGE_SHIFT;
        if first < last {
            if last - first > self.pages.len() as u64 {
                self.pages.retain(|&i, _| i < first || i >= last);
            } else {
                for i in first..last {
                    self.pages.remove(&i);
                }
            }
        }
        for (a, b) in [(addr, end.min(first << PAGE_SHIFT)), ((last << PAGE_SHIFT).max(addr), end)] {
            if a < b && self.pages.contains_key(&(a >> PAGE_SHIFT)) {
                self.write_bytes(a, &vec![0; (b - a) as usize]);
            }
        }
    }

    pub fn read_cstring(&self, mut addr: u64) -> String {
        let mut out = Vec::new();
        while out.len() < 1 << 17 {
            let b = self.read_u8(addr);
            if b == 0 {
                break;
            }
            out.push(b);
            addr = addr.wrapping_add(1);
        }
        String::from_utf8_lossy(&out).into_owned()
    }
}
