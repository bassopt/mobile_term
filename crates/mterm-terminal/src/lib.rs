//! Shared xterm-256color terminal emulator and pixel renderer, modeled directly after GuacaRust's
//! `guac-terminal`:
//! - `vt100` escape-sequence engine with scrollback
//! - anti-aliased glyph rasterization (`fontdue`) with `DejaVuSansMono` and `NotoColorEmoji`
//! - DEC line-drawing characters (`ESC ( 0`) and status-query responses
//! - OSC 52 clipboard updates and Bracketed Paste Mode with escape-injection protection
//! - WCAG contrast auto-adjustment on OLED black (`#000000`) with `#F4F5F7` text and `#60A5FA` cursor
//! - Shift-selection that holds output while selecting and works inside mouse-aware apps like `tmux`

pub mod keys;
pub mod surface;

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use fontdue::{Font, FontSettings, Metrics};
use std::collections::HashMap;
use std::num::NonZeroU16;
use std::path::Path;
use std::sync::OnceLock;
use surface::{DisplaySurface, Rect};
use tracing::{info, warn};
use ttf_parser::{Face, GlyphId, RasterImageFormat};
use unicode_normalization::UnicodeNormalization;
use vt100::{Color, MouseProtocolEncoding, MouseProtocolMode};

pub use surface::DirtyRect;

const CURSOR_BG: [u8; 3] = [96, 165, 250];
const MAX_HELD_OUTPUT: usize = 1024 * 1024;
const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct TerminalOptions {
    pub font_px: f32,
    pub foreground: [u8; 3],
    pub background: [u8; 3],
    pub scrollback: usize,
}

impl Default for TerminalOptions {
    fn default() -> Self {
        Self {
            font_px: 15.0,
            foreground: [244, 245, 247],
            background: [0, 0, 0],
            scrollback: 2000,
        }
    }
}

fn emoji_font() -> Option<&'static Face<'static>> {
    static FONT: OnceLock<Option<Face<'static>>> = OnceLock::new();
    FONT.get_or_init(|| {
        let path = std::env::var("MTERM_EMOJI_FONT_PATH")
            .or_else(|_| std::env::var("GUAC_TERMINAL_EMOJI_FONT_PATH"))
            .ok()?;
        let data = std::fs::read(&path).ok()?;
        Face::parse(data.leak(), 0)
            .map_err(|e| warn!(%path, error = %e, "failed loading emoji font"))
            .ok()
    })
    .as_ref()
}

fn emoji_index(font: &Face, text: &[char]) -> Option<GlyphId> {
    use ttf_parser::gsub::SubstitutionSubtable;
    let glyphs: Vec<GlyphId> = text
        .iter()
        .filter(|c| **c != '\u{FE0F}')
        .filter_map(|c| font.glyph_index(*c))
        .collect();
    let (first, rest) = glyphs.split_first()?;
    if rest.is_empty() {
        return Some(*first);
    }
    let lookups = font.tables().gsub.map(|t| t.lookups);
    for lookup in lookups.into_iter().flatten() {
        for table in lookup.subtables.into_iter::<SubstitutionSubtable>() {
            let SubstitutionSubtable::Ligature(table) = table else { continue };
            let Some(set) = table.coverage.get(*first).and_then(|i| table.ligature_sets.get(i)) else {
                continue;
            };
            for ligature in set {
                if ligature.components.len() as usize == rest.len()
                    && ligature.components.into_iter().eq(rest.iter().copied())
                {
                    return Some(ligature.glyph);
                }
            }
        }
    }
    Some(*first)
}

fn emoji_glyph(font: &Face, text: &[char], width: u32, height: u32) -> Option<CachedGlyph> {
    let picture = font.glyph_raster_image(emoji_index(font, text)?, u16::MAX)?;
    if picture.format != RasterImageFormat::PNG {
        return None;
    }
    let source = image::load_from_memory(picture.data).ok()?.into_rgba8();
    let scale = (width as f32 / source.width() as f32).min(height as f32 / source.height() as f32);
    let side = |n: u32| ((n as f32 * scale).round() as u32).max(1);
    let (w, h) = (side(source.width()), side(source.height()));
    let scaled = image::imageops::resize(&source, w, h, image::imageops::FilterType::Triangle);
    Some(CachedGlyph::Emoji {
        x: (width.saturating_sub(w) / 2) as i32,
        y: (height.saturating_sub(h) / 2) as i32,
        picture: scaled,
    })
}

enum CachedGlyph {
    Text { metrics: Metrics, bitmap: Vec<u8> },
    Emoji { x: i32, y: i32, picture: image::RgbaImage },
}

type Text = [char; 5];

fn cell_text(contents: &str) -> Text {
    let mut text = ['\0'; 5];
    text.iter_mut().zip(contents.nfc()).for_each(|(t, c)| *t = c);
    if text[0] == '\0' {
        text[0] = ' ';
    }
    text
}

fn is_regional_indicator(text: &Text) -> bool {
    matches!(text, ['\u{1F1E6}'..='\u{1F1FF}', '\0', ..])
}

fn text_font() -> Option<&'static Font> {
    static FONT: OnceLock<Option<Font>> = OnceLock::new();
    FONT.get_or_init(|| {
        let env_path = std::env::var("MTERM_FONT_PATH")
            .or_else(|_| std::env::var("GUAC_TERMINAL_FONT_PATH"))
            .ok();
        let candidates = [
            env_path.as_deref(),
            Some("/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf"),
            Some("/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf"),
            Some("/usr/share/fonts/truetype/noto/NotoSansMono-Regular.ttf"),
            Some("/system/fonts/DroidSansMono.ttf"),
            Some("/System/Library/Fonts/Core/Menlo.ttc"),
            Some("/System/Library/Fonts/Menlo.ttc"),
        ];
        for path in candidates.into_iter().flatten() {
            if !Path::new(path).exists() {
                continue;
            }
            let loaded = std::fs::read(path)
                .map_err(|e| e.to_string())
                .and_then(|b| Font::from_bytes(b, FontSettings::default()).map_err(str::to_string));
            match loaded {
                Ok(font) => {
                    info!(font_path = path, "loaded terminal font");
                    return Some(font);
                }
                Err(e) => warn!(font_path = path, error = %e, "failed loading font"),
            }
        }
        warn!("no monospace font found; text will be drawn as solid blocks");
        None
    })
    .as_ref()
}

struct GlyphCache {
    font: Option<&'static Font>,
    px_size: f32,
    ascent: f32,
    cell_w: u32,
    cell_h: u32,
    cache: HashMap<Text, Vec<CachedGlyph>>,
}

impl GlyphCache {
    fn new(px_size: f32) -> Self {
        let font = text_font();
        let line = font.and_then(|f| f.horizontal_line_metrics(px_size));
        let ascent = line.map_or(px_size * 0.8, |m| m.ascent);
        let cell_h = line.map_or(px_size * 1.2, |m| m.ascent - m.descent).ceil() as u32;
        let cell_w = font.map_or((px_size * 0.6).ceil(), |f| {
            f.metrics('M', px_size).advance_width.round()
        }) as u32;
        Self {
            font,
            px_size,
            ascent,
            cell_w: cell_w.max(1),
            cell_h: cell_h.max(1),
            cache: HashMap::new(),
        }
    }

    fn rasterize(&mut self, text: Text, width: u32) -> Option<&[CachedGlyph]> {
        let font = self.font?;
        if self.cache.len() > 8192 {
            self.cache.clear();
        }
        let (px_size, cell_h) = (self.px_size, self.cell_h);
        let glyphs = self.cache.entry(text).or_insert_with(|| {
            let len = text.iter().position(|c| *c == '\0').unwrap_or(text.len());
            let text = &text[..len];
            if font.lookup_glyph_index(text[0]) == 0 || text.contains(&'\u{FE0F}') {
                if let Some(glyph) =
                    emoji_font().and_then(|emoji| emoji_glyph(emoji, text, width, cell_h))
                {
                    return vec![glyph];
                }
            }
            let shown = |(i, c): &(usize, &char)| *i == 0 || font.lookup_glyph_index(**c) != 0;
            text.iter()
                .enumerate()
                .filter(shown)
                .map(|(i, c)| {
                    let (mut metrics, bitmap) = font.rasterize(*c, px_size);
                    if i > 0 && metrics.advance_width == 0.0 && metrics.xmin < 0 {
                        metrics.xmin += width as i32;
                    }
                    CachedGlyph::Text { metrics, bitmap }
                })
                .collect()
        });
        Some(glyphs)
    }
}

#[derive(Default)]
struct Events {
    clipboard: Vec<String>,
    responses: Vec<u8>,
}

impl vt100::Callbacks for Events {
    fn copy_to_clipboard(&mut self, _: &mut vt100::Screen, _ty: &[u8], data: &[u8]) {
        if data.len() > MAX_CLIPBOARD_BYTES * 4 / 3 + 4 {
            return;
        }
        if let Some(text) = B64.decode(data).ok().and_then(|raw| String::from_utf8(raw).ok()) {
            if !text.is_empty() {
                self.clipboard.push(text);
            }
        }
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        if self.responses.len() > 4096 {
            return;
        }
        let first = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (i1, c, first) {
            (None, 'n', 5) => self.responses.extend_from_slice(b"\x1b[0n"),
            (None, 'n', 6) => {
                let (row, col) = screen.cursor_position();
                self.responses
                    .extend_from_slice(format!("\x1b[{};{}R", row + 1, col + 1).as_bytes());
            }
            (None, 'c', 0) => self.responses.extend_from_slice(b"\x1b[?1;2c"),
            (Some(b'>'), 'c', 0) => self.responses.extend_from_slice(b"\x1b[>0;10;0c"),
            _ => {}
        }
    }
}

#[derive(Default)]
struct LineDrawing {
    state: EscState,
    graphics: [bool; 2],
    active: usize,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum EscState {
    #[default]
    Ground,
    Escape,
    Designate(usize),
    Csi,
    Text,
}

impl LineDrawing {
    fn translate(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len());
        for &b in data {
            match self.state {
                EscState::Ground => match b {
                    0x1b => self.state = EscState::Escape,
                    0x0e => self.active = 1,
                    0x0f => self.active = 0,
                    0x60..=0x7e if self.graphics[self.active] => {
                        const MAP: [char; 31] = [
                            '◆', '▒', '␉', '␌', '␍', '␊', '°', '±', '␤', '␋', '┘', '┐', '┌', '└',
                            '┼', '⎺', '⎻', '─', '⎼', '⎽', '├', '┤', '┴', '┬', '│', '≤', '≥', 'π',
                            '≠', '£', '·',
                        ];
                        let mut utf8 = [0; 4];
                        out.extend_from_slice(
                            MAP[(b - 0x60) as usize].encode_utf8(&mut utf8).as_bytes(),
                        );
                        continue;
                    }
                    _ => {}
                },
                EscState::Escape => {
                    self.state = match b {
                        b'(' => EscState::Designate(0),
                        b')' => EscState::Designate(1),
                        b'[' => EscState::Csi,
                        b']' | b'P' | b'_' | b'^' | b'X' => EscState::Text,
                        0x1b => EscState::Escape,
                        b'c' => {
                            *self = Self::default();
                            EscState::Ground
                        }
                        _ => EscState::Ground,
                    }
                }
                EscState::Designate(g) => {
                    self.graphics[g] = b == b'0';
                    self.state = EscState::Ground;
                }
                EscState::Csi => match b {
                    0x40..=0x7e | 0x18 | 0x1a => self.state = EscState::Ground,
                    0x1b => self.state = EscState::Escape,
                    _ => {}
                },
                EscState::Text => match b {
                    0x07 | 0x18 | 0x1a => self.state = EscState::Ground,
                    0x1b => self.state = EscState::Escape,
                    _ => {}
                },
            }
            out.push(b);
        }
        out
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Drawn {
    text: Text,
    fg: [u8; 3],
    bg: [u8; 3],
    wide: bool,
    underline: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct MouseResult {
    pub report: Vec<u8>,
    pub copied: Option<String>,
}

fn nz(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v).unwrap_or(NonZeroU16::MIN)
}

pub struct TerminalEmulator {
    parser: vt100::Parser<Events>,
    line_drawing: LineDrawing,
    glyphs: GlyphCache,
    drawn: Vec<Option<Drawn>>,
    mouse_mask: u8,
    mouse_cell: (u16, u16),
    options: TerminalOptions,
    selection: Option<((u16, u16), (u16, u16))>,
    selecting: bool,
    held_output: Vec<u8>,
}

impl TerminalEmulator {
    pub fn new(width: u32, height: u32, options: TerminalOptions) -> Self {
        let glyphs = GlyphCache::new(options.font_px.clamp(6.0, 96.0));
        let (cols, rows) = grid_size(&glyphs, width, height);
        Self {
            parser: vt100::Parser::new_with_callbacks(
                nz(rows),
                nz(cols),
                options.scrollback,
                Events::default(),
            ),
            line_drawing: LineDrawing::default(),
            glyphs,
            drawn: Vec::new(),
            mouse_mask: 0,
            mouse_cell: (0, 0),
            options,
            selection: None,
            selecting: false,
            held_output: Vec::new(),
        }
    }

    pub fn size(&self) -> (u16, u16) {
        let (rows, cols) = self.parser.screen().size();
        (cols.get(), rows.get())
    }

    pub fn background(&self) -> [u8; 3] {
        self.options.background
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        let (cols, rows) = grid_size(&self.glyphs, width, height);
        self.parser.set_size(nz(rows), nz(cols));
        self.selection = None;
        self.redraw();
    }

    pub fn set_font_px(&mut self, px: f32, width: u32, height: u32) {
        self.options.font_px = px.clamp(6.0, 96.0);
        self.glyphs = GlyphCache::new(self.options.font_px);
        self.resize(width, height);
    }

    pub fn scroll(&mut self, lines: i32) {
        let offset = self.parser.screen().scrollback() as i64 + lines as i64;
        self.parser.screen_mut().set_scrollback(offset.max(0) as usize);
        self.selection = None;
    }

    pub fn scroll_to_end(&mut self) {
        if self.parser.screen().scrollback() > 0 {
            self.parser.screen_mut().set_scrollback(0);
            self.selection = None;
        }
    }

    fn selected_range(&self) -> Option<((u16, u16), (u16, u16))> {
        self.selection.map(|(a, b)| if a <= b { (a, b) } else { (b, a) })
    }

    pub fn redraw(&mut self) {
        self.drawn.clear();
    }

    pub fn feed_bytes(&mut self, data: &[u8]) {
        if self.selecting && self.held_output.len() + data.len() <= MAX_HELD_OUTPUT {
            self.held_output.extend_from_slice(data);
            return;
        }
        let held = std::mem::take(&mut self.held_output);
        let selected = self.selected_text();
        for chunk in [&held, data] {
            if chunk.is_empty() {
                continue;
            }
            let translated = self.line_drawing.translate(chunk);
            self.parser.process(&translated);
        }
        if self.selection.is_some() && self.selected_text() != selected {
            self.selection = None;
        }
    }

    fn selected_text(&self) -> Option<String> {
        let (start, end) = self.selected_range()?;
        let (cols, _) = self.size();
        Some(
            self.parser
                .screen()
                .contents_between(start.0, start.1, end.0, (end.1 + 1).min(cols)),
        )
    }

    pub fn contents(&self) -> String {
        self.parser.screen().contents()
    }

    pub fn application_cursor(&self) -> bool {
        self.parser.screen().application_cursor()
    }

    pub fn bracketed_paste(&self) -> bool {
        self.parser.screen().bracketed_paste()
    }

    pub fn drain_clipboard_updates(&mut self) -> Vec<String> {
        std::mem::take(&mut self.parser.callbacks_mut().clipboard)
    }

    pub fn drain_responses(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.parser.callbacks_mut().responses)
    }

    pub fn format_paste_bytes(&self, text: &str) -> Vec<u8> {
        let normalized: String = text
            .replace("\r\n", "\r")
            .replace('\n', "\r")
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\r' | '\t'))
            .collect();
        if self.bracketed_paste() {
            [b"\x1b[200~", normalized.as_bytes(), b"\x1b[201~"].concat()
        } else {
            normalized.into_bytes()
        }
    }

    pub fn mouse(&mut self, x: u32, y: u32, mask: u8, select: bool) -> MouseResult {
        let (cols, rows) = self.size();
        let cell = (
            (x / self.glyphs.cell_w).min(cols as u32 - 1) as u16,
            (y / self.glyphs.cell_h).min(rows as u32 - 1) as u16,
        );
        let previous = std::mem::replace(&mut self.mouse_mask, mask);
        let moved = std::mem::replace(&mut self.mouse_cell, cell) != cell;
        let screen = self.parser.screen();
        let mode = screen.mouse_protocol_mode();
        let pressed = mask & 1 != 0 && previous & 1 == 0;
        if pressed && (select || mode == MouseProtocolMode::None) {
            self.selecting = true;
        }
        if mode == MouseProtocolMode::None || self.selecting {
            let copied = self.mouse_locally(cell, previous, mask);
            if mask & 1 == 0 && std::mem::take(&mut self.selecting) {
                self.feed_bytes(&[]);
            }
            return MouseResult { report: Vec::new(), copied };
        }
        if pressed {
            self.selection = None;
        }
        let sgr = screen.mouse_protocol_encoding() == MouseProtocolEncoding::Sgr;
        let mut out = Vec::new();
        let mut emit = |button: u8, press: bool| {
            let (cx, cy) = (cell.0 + 1, cell.1 + 1);
            if sgr {
                let end = if press { 'M' } else { 'm' };
                out.extend_from_slice(format!("\x1b[<{button};{cx};{cy}{end}").as_bytes());
            } else if cx <= 223 && cy <= 223 {
                let code = if press { button } else { 3 };
                out.extend_from_slice(&[0x1b, b'[', b'M', 32 + code, 32 + cx as u8, 32 + cy as u8]);
            }
        };

        for (bit, button) in [(1u8, 0u8), (2, 1), (4, 2)] {
            let (was, now) = (previous & bit != 0, mask & bit != 0);
            if now && !was {
                emit(button, true);
            } else if was && !now && mode != MouseProtocolMode::Press {
                emit(button, false);
            }
        }
        for (bit, button) in [(8u8, 64u8), (16, 65)] {
            if mask & bit != 0 && previous & bit == 0 {
                emit(button, true);
            }
        }
        if moved && previous & 7 == mask & 7 {
            let held = [(1u8, 0u8), (2, 1), (4, 2)]
                .iter()
                .find(|(b, _)| mask & b != 0)
                .map(|(_, n)| *n);
            match (mode, held) {
                (MouseProtocolMode::ButtonMotion | MouseProtocolMode::AnyMotion, Some(n)) => {
                    emit(32 + n, true)
                }
                (MouseProtocolMode::AnyMotion, None) => emit(35, true),
                _ => {}
            }
        }
        MouseResult { report: out, copied: None }
    }

    fn mouse_locally(&mut self, cell: (u16, u16), previous: u8, mask: u8) -> Option<String> {
        let at = (cell.1, cell.0);
        let pressed = mask & !previous;
        if pressed & 8 != 0 {
            self.scroll(3);
        }
        if pressed & 16 != 0 {
            self.scroll(-3);
        }
        if pressed & 1 != 0 {
            self.selection = Some((at, at));
        } else if mask & 1 != 0 {
            if let Some((_, end)) = &mut self.selection {
                *end = at;
            }
        } else if previous & 1 != 0 {
            let (start, end) = self.selected_range()?;
            if start == end {
                self.selection = None;
                return None;
            }
            return self.selected_text().filter(|t| !t.is_empty());
        }
        None
    }

    pub fn render_to_surface(&mut self, surface: &mut DisplaySurface) {
        let (cols, rows) = self.size();
        let total = cols as usize * rows as usize;
        if self.drawn.len() != total {
            self.drawn = vec![None; total];
            let full = Rect { x: 0, y: 0, w: surface.width(), h: surface.height() };
            let [r, g, b] = self.options.background;
            surface.fill_rect(full, [r, g, b, 255]);
        }
        let (cursor_row, cursor_col) = self.parser.screen().cursor_position();
        let show_cursor =
            !self.parser.screen().hide_cursor() && self.parser.screen().scrollback() == 0;
        let selected = self.selected_range();

        for row in 0..rows {
            let mut flag_end = None;
            for col in 0..cols {
                let Some(cell) = self.parser.screen().cell(row, col) else { continue };
                let index = row as usize * cols as usize + col as usize;
                if cell.is_wide_continuation() || flag_end == Some(col) {
                    self.drawn[index] = None;
                    continue;
                }
                let mut fg = resolve(cell.fgcolor(), self.options.foreground, cell.bold());
                let mut bg = resolve(cell.bgcolor(), self.options.background, false);
                if cell.dim() {
                    fg = fg.map(|v| (v as u16 * 2 / 3) as u8);
                }
                let in_selection =
                    selected.is_some_and(|(a, b)| a != b && (row, col) >= a && (row, col) <= b);
                if cell.inverse() != in_selection {
                    std::mem::swap(&mut fg, &mut bg);
                }
                let mut text = cell_text(cell.contents());
                let mut wide = cell.is_wide();
                if !wide && is_regional_indicator(&text) {
                    let next = self
                        .parser
                        .screen()
                        .cell(row, col + 1)
                        .map(|c| cell_text(c.contents()));
                    if let Some(next) = next.filter(is_regional_indicator) {
                        text[1] = next[0];
                        wide = true;
                        flag_end = Some(col + 1);
                    }
                }
                let ch = text[0];
                let drawing = matches!(ch, '\u{2500}'..='\u{259F}' | '\u{E000}'..='\u{F8FF}');
                if !drawing && fg != bg {
                    fg = readable(fg, bg);
                }
                if show_cursor && row == cursor_row && col == cursor_col.min(cols - 1) {
                    (fg, bg) = ([0, 0, 0], CURSOR_BG);
                }
                let next = Drawn { text, fg, bg, wide, underline: cell.underline() };
                if self.drawn[index] != Some(next) {
                    self.drawn[index] = Some(next);
                    self.paint(
                        surface,
                        col as u32 * self.glyphs.cell_w,
                        row as u32 * self.glyphs.cell_h,
                        next,
                    );
                }
            }
        }
    }

    fn paint(&mut self, surface: &mut DisplaySurface, x: u32, y: u32, cell: Drawn) {
        let (cell_w, cell_h) = (self.glyphs.cell_w, self.glyphs.cell_h);
        let w = if cell.wide { cell_w * 2 } else { cell_w };
        let mut px = [cell.bg[0], cell.bg[1], cell.bg[2], 255].repeat((w * cell_h) as usize);
        let mut blend = |dx: i32, dy: i32, alpha: u16| {
            if dx < 0 || dy < 0 || dx >= w as i32 || dy >= cell_h as i32 {
                return;
            }
            let off = ((dy as u32 * w + dx as u32) * 4) as usize;
            for i in 0..3 {
                px[off + i] = ((cell.fg[i] as u16 * alpha + px[off + i] as u16 * (255 - alpha))
                    / 255) as u8;
            }
        };

        let ascent = self.glyphs.ascent.round() as i32;
        let mut emoji = None;
        if cell.text[0] != ' ' {
            match self.glyphs.rasterize(cell.text, w) {
                Some(glyphs) => {
                    for glyph in glyphs {
                        let (metrics, bitmap) = match glyph {
                            CachedGlyph::Text { metrics, bitmap } => (metrics, bitmap),
                            CachedGlyph::Emoji { x, y, picture } => {
                                emoji = Some((*x, *y, picture));
                                continue;
                            }
                        };
                        let top = ascent - metrics.height as i32 - metrics.ymin;
                        for gy in 0..metrics.height {
                            for gx in 0..metrics.width {
                                let alpha = bitmap[gy * metrics.width + gx] as u16;
                                blend(metrics.xmin + gx as i32, top + gy as i32, alpha);
                            }
                        }
                    }
                }
                None => {
                    for dy in 4..cell_h as i32 - 4 {
                        for dx in 2..w as i32 - 2 {
                            blend(dx, dy, 255);
                        }
                    }
                }
            }
        }
        if cell.underline {
            for dx in 0..w as i32 {
                blend(dx, cell_h as i32 - 2, 255);
            }
        }
        if let Some((left, top, picture)) = emoji {
            for (gx, gy, pixel) in picture.enumerate_pixels() {
                let (dx, dy) = (left + gx as i32, top + gy as i32);
                if dx < 0 || dy < 0 || dx >= w as i32 || dy >= cell_h as i32 {
                    continue;
                }
                let off = ((dy as u32 * w + dx as u32) * 4) as usize;
                let alpha = pixel[3] as u16;
                for i in 0..3 {
                    px[off + i] = ((pixel[i] as u16 * alpha + px[off + i] as u16 * (255 - alpha))
                        / 255) as u8;
                }
            }
        }
        surface.blit_rgba(x, y, w, cell_h, &px);
    }
}

fn grid_size(glyphs: &GlyphCache, width: u32, height: u32) -> (u16, u16) {
    let cols = (width / glyphs.cell_w).clamp(4, 1000) as u16;
    let rows = (height / glyphs.cell_h).clamp(2, 500) as u16;
    (cols, rows)
}

const MIN_CONTRAST: f32 = 4.5;

fn luminance(color: [u8; 3]) -> f32 {
    let [r, g, b] = color.map(|v| {
        let v = v as f32 / 255.0;
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

fn contrast(a: [u8; 3], b: [u8; 3]) -> f32 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

fn readable(fg: [u8; 3], bg: [u8; 3]) -> [u8; 3] {
    let target = if contrast([255; 3], bg) >= contrast([0; 3], bg) { 255u16 } else { 0 };
    let mut color = fg;
    for step in 1..=10u16 {
        if contrast(color, bg) >= MIN_CONTRAST {
            break;
        }
        color = fg.map(|v| ((v as u16 * (10 - step) + target * step) / 10) as u8);
    }
    color
}

fn resolve(color: Color, default: [u8; 3], bold: bool) -> [u8; 3] {
    match color {
        Color::Default => default,
        Color::Rgb(r, g, b) => [r, g, b],
        Color::Idx(i) if bold && i < 8 => indexed_color(i + 8),
        Color::Idx(i) => indexed_color(i),
    }
}

fn indexed_color(code: u8) -> [u8; 3] {
    const BASIC: [[u8; 3]; 16] = [
        [0, 0, 0],
        [255, 123, 114],
        [86, 211, 100],
        [227, 179, 65],
        [121, 184, 255],
        [210, 168, 255],
        [86, 212, 221],
        [201, 209, 217],
        [139, 148, 158],
        [255, 161, 152],
        [126, 231, 135],
        [242, 204, 96],
        [165, 214, 255],
        [226, 197, 255],
        [145, 232, 240],
        [255, 255, 255],
    ];
    let level = |n: u8| if n == 0 { 0 } else { 55 + n * 40 };
    match code {
        0..=15 => BASIC[code as usize],
        16..=231 => {
            let v = code - 16;
            [level(v / 36), level(v % 36 / 6), level(v % 6)]
        }
        232..=255 => [8 + (code - 232) * 10; 3],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terminal(cols: u32, rows: u32) -> TerminalEmulator {
        let probe = TerminalEmulator::new(1, 1, TerminalOptions::default());
        let (w, h) = (probe.glyphs.cell_w, probe.glyphs.cell_h);
        let term = TerminalEmulator::new(cols * w, rows * h, TerminalOptions::default());
        assert_eq!(term.size(), (cols as u16, rows as u16));
        term
    }

    #[test]
    fn osc52_and_bracketed_paste_work() {
        let mut term = terminal(40, 10);
        assert_eq!(term.format_paste_bytes("a\r\nb"), b"a\rb");
        term.feed_bytes(b"\x1b[?2004h\x1b]52;c;SGVsbG8gQWxwaW5lIQ==\x07");
        assert!(term.bracketed_paste());
        assert_eq!(term.drain_clipboard_updates(), vec!["Hello Alpine!"]);
        assert_eq!(term.format_paste_bytes("ls -la\n"), b"\x1b[200~ls -la\r\x1b[201~");
    }

    #[test]
    fn dragging_selects_text_and_renders_dirty_rect() {
        let mut term = terminal(20, 6);
        let mut surface = DisplaySurface::new(200, 120);
        term.feed_bytes(b"hello world\r\nsecond");
        term.render_to_surface(&mut surface);
        let rect = surface.take_dirty().expect("initial dirty rect");
        assert!(rect.w > 0 && rect.h > 0);
        let (w, h) = (term.glyphs.cell_w, term.glyphs.cell_h);
        term.mouse(6 * w, 0, 1, false);
        term.mouse(2 * w, h, 1, false);
        assert_eq!(term.mouse(2 * w, h, 0, false).copied.as_deref(), Some("world\nsec"));
    }
}
