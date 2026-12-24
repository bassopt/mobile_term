//! The controlling terminal: termios state and the input line discipline.

use std::collections::VecDeque;

pub const SIGINT: u32 = 2;
pub const SIGQUIT: u32 = 3;
pub const SIGTSTP: u32 = 20;

const ICRNL: u32 = 0o400;
const INLCR: u32 = 0o100;
const OPOST: u32 = 0o1;
const ONLCR: u32 = 0o4;
const ISIG: u32 = 0o1;
const ICANON: u32 = 0o2;
const ECHO: u32 = 0o10;
const ECHOE: u32 = 0o20;
const ECHONL: u32 = 0o100;
const NOFLSH: u32 = 0o200;
const ECHOCTL: u32 = 0o1000;
const IEXTEN: u32 = 0o100000;

const VINTR: usize = 0;
const VQUIT: usize = 1;
const VERASE: usize = 2;
const VKILL: usize = 3;
const VEOF: usize = 4;
pub const VTIME: usize = 5;
pub const VMIN: usize = 6;
const VSUSP: usize = 10;
const VWERASE: usize = 14;

pub struct Tty {
    /// Kernel `struct termios` (asm-generic): 4 flag words, `c_line`, 19 `c_cc`.
    pub termios: [u8; 36],
    pub cols: u16,
    pub rows: u16,
    pub fg_pgrp: i32,
    line: Vec<u8>,
    /// Data ready for `read`. An empty chunk means end-of-file.
    pub ready: VecDeque<Vec<u8>>,
    /// Bytes waiting to be displayed.
    pub output: Vec<u8>,
}

impl Tty {
    pub fn new(cols: u16, rows: u16) -> Self {
        let mut termios = [0u8; 36];
        termios[0..4].copy_from_slice(&0x0500u32.to_le_bytes()); // ICRNL | IXON
        termios[4..8].copy_from_slice(&0x0005u32.to_le_bytes()); // OPOST | ONLCR
        termios[8..12].copy_from_slice(&0x00bfu32.to_le_bytes()); // CS8 | CREAD | B38400
        termios[12..16].copy_from_slice(&0x8a3bu32.to_le_bytes());
        let cc = [3, 28, 127, 21, 4, 0, 1, 0, 17, 19, 26, 0, 18, 15, 23, 22];
        termios[17..17 + cc.len()].copy_from_slice(&cc);
        Self {
            termios,
            cols: cols.max(20),
            rows: rows.max(5),
            fg_pgrp: 0,
            line: Vec::new(),
            ready: VecDeque::new(),
            output: Vec::new(),
        }
    }

    fn word(&self, i: usize) -> u32 {
        u32::from_le_bytes(self.termios[i * 4..i * 4 + 4].try_into().unwrap())
    }
    pub fn cc(&self, i: usize) -> u8 {
        self.termios[17 + i]
    }
    pub fn canonical(&self) -> bool {
        self.word(3) & ICANON != 0
    }

    pub fn set_termios(&mut self, t: [u8; 36], flush: bool) {
        let was_canonical = self.canonical();
        self.termios = t;
        if flush {
            self.line.clear();
            self.ready.clear();
        } else if was_canonical && !self.canonical() && !self.line.is_empty() {
            self.ready.push_back(std::mem::take(&mut self.line));
        }
    }

    /// Program output, with `\n` to `\r\n` translation when enabled.
    pub fn write(&mut self, bytes: &[u8]) {
        let onlcr = self.word(1) & (OPOST | ONLCR) == (OPOST | ONLCR);
        if !onlcr {
            self.output.extend_from_slice(bytes);
            return;
        }
        for &b in bytes {
            if b == b'\n' {
                self.output.push(b'\r');
            }
            self.output.push(b);
        }
    }

    fn echo(&mut self, b: u8) {
        let lflag = self.word(3);
        if lflag & ECHO == 0 {
            if b == b'\n' && lflag & ECHONL != 0 {
                self.write(b"\n");
            }
            return;
        }
        if b < 32 && b != b'\n' && b != b'\t' && lflag & ECHOCTL != 0 {
            self.write(&[b'^', b + 64]);
        } else {
            self.write(&[b]);
        }
    }

    fn erase_one(&mut self) -> bool {
        if self.line.is_empty() {
            return false;
        }
        // Remove a whole UTF-8 sequence.
        while let Some(b) = self.line.pop() {
            if b & 0xc0 != 0x80 {
                let echo = self.word(3) & (ECHO | ECHOE) == (ECHO | ECHOE);
                if echo {
                    let width = if b < 32 && b != b'\t' { 2 } else { 1 };
                    for _ in 0..width {
                        self.write(b"\x08 \x08");
                    }
                }
                break;
            }
        }
        true
    }

    /// Feed keyboard input. Returns the signals to send to the foreground group.
    pub fn input(&mut self, data: &[u8]) -> Vec<u32> {
        let mut signals = Vec::new();
        let mut raw = Vec::new();
        for &byte in data {
            let (iflag, lflag) = (self.word(0), self.word(3));
            let mut b = byte;
            if b == b'\r' && iflag & ICRNL != 0 {
                b = b'\n';
            } else if b == b'\n' && iflag & INLCR != 0 {
                b = b'\r';
            }
            let is = |i: usize| b != 0 && b == self.cc(i);
            if lflag & ISIG != 0 {
                let sig = if is(VINTR) {
                    Some(SIGINT)
                } else if is(VQUIT) {
                    Some(SIGQUIT)
                } else if is(VSUSP) {
                    Some(SIGTSTP)
                } else {
                    None
                };
                if let Some(sig) = sig {
                    if lflag & NOFLSH == 0 {
                        self.line.clear();
                        self.ready.clear();
                        raw.clear();
                    }
                    self.echo(b);
                    signals.push(sig);
                    continue;
                }
            }
            if lflag & ICANON == 0 {
                self.echo(b);
                raw.push(b);
                continue;
            }
            if is(VERASE) || b == 8 {
                self.erase_one();
            } else if is(VKILL) {
                while self.erase_one() {}
            } else if is(VWERASE) && lflag & IEXTEN != 0 {
                while self.line.last() == Some(&b' ') {
                    self.erase_one();
                }
                while !matches!(self.line.last(), None | Some(&b' ')) {
                    self.erase_one();
                }
            } else if is(VEOF) {
                self.ready.push_back(std::mem::take(&mut self.line));
            } else {
                self.echo(b);
                self.line.push(b);
                if b == b'\n' {
                    self.ready.push_back(std::mem::take(&mut self.line));
                }
            }
        }
        if !raw.is_empty() {
            self.ready.push_back(raw);
        }
        signals
    }

    /// Take up to `max` bytes. `None` means nothing is ready yet.
    pub fn read(&mut self, max: usize) -> Option<Vec<u8>> {
        if self.canonical() {
            let front = self.ready.front_mut()?;
            if front.len() <= max {
                return self.ready.pop_front();
            }
            return Some(front.drain(..max).collect());
        }
        if self.ready.is_empty() {
            return None;
        }
        let mut out = Vec::new();
        while let Some(front) = self.ready.front_mut() {
            let n = front.len().min(max - out.len());
            out.extend(front.drain(..n));
            if !front.is_empty() {
                break;
            }
            self.ready.pop_front();
        }
        Some(out)
    }

    pub fn available(&self) -> usize {
        self.ready.iter().map(Vec::len).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_editing_and_interrupt() {
        let mut t = Tty::new(80, 24);
        assert_eq!(t.input(b"lx\x7fs\r"), Vec::<u32>::new());
        assert_eq!(t.read(100).unwrap(), b"ls\n");
        assert_eq!(t.input(b"abc\x03"), vec![SIGINT]);
        assert!(t.read(100).is_none());
    }
}
