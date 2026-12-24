//! X11 keysym to xterm-256color byte sequence translation, matching GuacaRust mobile key tables.

pub const KEY_BACKSPACE: u32 = 0xff08;
pub const KEY_TAB: u32 = 0xff09;
pub const KEY_ENTER: u32 = 0xff0d;
pub const KEY_ESCAPE: u32 = 0xff1b;
pub const KEY_HOME: u32 = 0xff50;
pub const KEY_LEFT: u32 = 0xff51;
pub const KEY_UP: u32 = 0xff52;
pub const KEY_RIGHT: u32 = 0xff53;
pub const KEY_DOWN: u32 = 0xff54;
pub const KEY_PAGE_UP: u32 = 0xff55;
pub const KEY_PAGE_DOWN: u32 = 0xff56;
pub const KEY_END: u32 = 0xff57;
pub const KEY_INSERT: u32 = 0xff63;
pub const KEY_F1: u32 = 0xffbe;
pub const KEY_F12: u32 = 0xffc9;
pub const KEY_SHIFT_L: u32 = 0xffe1;
pub const KEY_SHIFT_R: u32 = 0xffe2;
pub const KEY_CTRL_L: u32 = 0xffe3;
pub const KEY_CTRL_R: u32 = 0xffe4;
pub const KEY_ALT_L: u32 = 0xffe9;
pub const KEY_ALT_R: u32 = 0xffea;
pub const KEY_DELETE: u32 = 0xffff;

#[derive(Debug, Default, Clone, Copy)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Modifiers {
    fn xterm_param(self) -> Option<u8> {
        let mut code = 1u8;
        if self.shift {
            code += 1;
        }
        if self.alt {
            code += 2;
        }
        if self.ctrl {
            code += 4;
        }
        (code > 1).then_some(code)
    }

    pub fn update(&mut self, keysym: u32, pressed: bool) -> bool {
        match keysym {
            KEY_CTRL_L | KEY_CTRL_R => {
                self.ctrl = pressed;
                true
            }
            KEY_ALT_L | KEY_ALT_R => {
                self.alt = pressed;
                true
            }
            KEY_SHIFT_L | KEY_SHIFT_R => {
                self.shift = pressed;
                true
            }
            _ => false,
        }
    }
}

/// Translate a single keysym press with active modifiers into terminal bytes.
pub fn keysym_to_bytes(keysym: u32, mods: Modifiers, app_cursor: bool) -> Vec<u8> {
    let mut out = Vec::new();
    match keysym {
        KEY_BACKSPACE => {
            if mods.alt {
                out.push(0x1b);
            }
            out.push(if mods.ctrl { 0x08 } else { 0x7f });
        }
        KEY_TAB => {
            if mods.shift {
                out.extend_from_slice(b"\x1b[Z");
            } else {
                if mods.alt {
                    out.push(0x1b);
                }
                out.push(b'\t');
            }
        }
        KEY_ENTER => {
            if mods.alt {
                out.push(0x1b);
            }
            out.push(b'\r');
        }
        KEY_ESCAPE => out.push(0x1b),
        KEY_UP | KEY_DOWN | KEY_RIGHT | KEY_LEFT => {
            let letter = match keysym {
                KEY_UP => 'A',
                KEY_DOWN => 'B',
                KEY_RIGHT => 'C',
                KEY_LEFT => 'D',
                _ => unreachable!(),
            };
            if let Some(m) = mods.xterm_param() {
                out.extend_from_slice(format!("\x1b[1;{m}{letter}").as_bytes());
            } else if app_cursor {
                out.extend_from_slice(format!("\x1bO{letter}").as_bytes());
            } else {
                out.extend_from_slice(format!("\x1b[{letter}").as_bytes());
            }
        }
        KEY_HOME | KEY_END => {
            let letter = if keysym == KEY_HOME { 'H' } else { 'F' };
            if let Some(m) = mods.xterm_param() {
                out.extend_from_slice(format!("\x1b[1;{m}{letter}").as_bytes());
            } else if app_cursor {
                out.extend_from_slice(format!("\x1bO{letter}").as_bytes());
            } else {
                out.extend_from_slice(format!("\x1b[{letter}").as_bytes());
            }
        }
        KEY_INSERT | KEY_DELETE | KEY_PAGE_UP | KEY_PAGE_DOWN => {
            let code = match keysym {
                KEY_INSERT => 2,
                KEY_DELETE => 3,
                KEY_PAGE_UP => 5,
                KEY_PAGE_DOWN => 6,
                _ => unreachable!(),
            };
            if let Some(m) = mods.xterm_param() {
                out.extend_from_slice(format!("\x1b[{code};{m}~").as_bytes());
            } else {
                out.extend_from_slice(format!("\x1b[{code}~").as_bytes());
            }
        }
        KEY_F1..=KEY_F12 => {
            let n = keysym - KEY_F1 + 1;
            match n {
                1..=4 => {
                    let letter = [b'P', b'Q', b'R', b'S'][(n - 1) as usize] as char;
                    if let Some(m) = mods.xterm_param() {
                        out.extend_from_slice(format!("\x1b[1;{m}{letter}").as_bytes());
                    } else {
                        out.extend_from_slice(format!("\x1bO{letter}").as_bytes());
                    }
                }
                5..=12 => {
                    let code = [15, 17, 18, 19, 20, 21, 23, 24][(n - 5) as usize];
                    if let Some(m) = mods.xterm_param() {
                        out.extend_from_slice(format!("\x1b[{code};{m}~").as_bytes());
                    } else {
                        out.extend_from_slice(format!("\x1b[{code}~").as_bytes());
                    }
                }
                _ => {}
            }
        }
        0x20..=0x7e => {
            let ch = keysym as u8;
            if mods.alt {
                out.push(0x1b);
            }
            if mods.ctrl {
                let ctrl_byte = match ch {
                    b'a'..=b'z' => ch - b'a' + 1,
                    b'A'..=b'Z' => ch - b'A' + 1,
                    b'@' | b' ' | b'2' => 0x00,
                    b'[' | b'3' => 0x1b,
                    b'\\' | b'4' => 0x1c,
                    b']' | b'5' => 0x1d,
                    b'^' | b'6' => 0x1e,
                    b'_' | b'/' | b'7' => 0x1f,
                    b'?' | b'8' => 0x7f,
                    other => other,
                };
                out.push(ctrl_byte);
            } else {
                out.push(ch);
            }
        }
        0xa0..=0x10ffff => {
            if let Some(c) = char::from_u32(keysym) {
                if mods.alt {
                    out.push(0x1b);
                }
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
        _ => {}
    }
    out
}

/// Translate a simultaneous shortcut sequence (e.g. `[KEY_CTRL_L, 'c']`) into terminal bytes.
pub fn shortcut_to_bytes(keysyms: &[u32], app_cursor: bool) -> Vec<u8> {
    let mut mods = Modifiers::default();
    let mut target = None;
    for &k in keysyms {
        if !mods.update(k, true) {
            target = Some(k);
        }
    }
    match target {
        Some(k) => keysym_to_bytes(k, mods, app_cursor),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_c_and_arrows() {
        assert_eq!(shortcut_to_bytes(&[KEY_CTRL_L, b'c' as u32], false), b"\x03");
        assert_eq!(shortcut_to_bytes(&[KEY_ALT_L, b'b' as u32], false), b"\x1bb");
        assert_eq!(shortcut_to_bytes(&[KEY_UP], false), b"\x1b[A");
        assert_eq!(shortcut_to_bytes(&[KEY_UP], true), b"\x1bOA");
        assert_eq!(shortcut_to_bytes(&[KEY_CTRL_L, KEY_RIGHT], false), b"\x1b[1;5C");
        assert_eq!(shortcut_to_bytes(&[KEY_F1], false), b"\x1bOP");
        assert_eq!(shortcut_to_bytes(&[KEY_F12], false), b"\x1b[24~");
    }
}
