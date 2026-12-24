//! Pixel surface with dirty-rectangle tracking for low-latency mobile terminal rendering.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// An updated region of the terminal framebuffer in tightly-packed RGBA8888 format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

/// Offscreen RGBA8888 display surface that tracks the bounding box of modified pixels.
pub struct DisplaySurface {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    dirty: Option<Rect>,
}

impl DisplaySurface {
    pub fn new(width: u32, height: u32) -> Self {
        let width = width.max(1);
        let height = height.max(1);
        let mut pixels = vec![0u8; (width as usize) * (height as usize) * 4];
        for px in pixels.chunks_exact_mut(4) {
            px[3] = 255;
        }
        Self {
            width,
            height,
            pixels,
            dirty: Some(Rect { x: 0, y: 0, w: width, h: height }),
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn resize(&mut self, width: u32, height: u32, bg: [u8; 3]) {
        let width = width.max(1);
        let height = height.max(1);
        if self.width == width && self.height == height {
            return;
        }
        self.width = width;
        self.height = height;
        self.pixels = [bg[0], bg[1], bg[2], 255].repeat((width as usize) * (height as usize));
        self.dirty = Some(Rect { x: 0, y: 0, w: width, h: height });
    }

    pub fn fill_rect(&mut self, rect: Rect, rgba: [u8; 4]) {
        let x0 = rect.x.min(self.width);
        let y0 = rect.y.min(self.height);
        let x1 = rect.x.saturating_add(rect.w).min(self.width);
        let y1 = rect.y.saturating_add(rect.h).min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for y in y0..y1 {
            let row_start = ((y * self.width + x0) * 4) as usize;
            let row_end = ((y * self.width + x1) * 4) as usize;
            for px in self.pixels[row_start..row_end].chunks_exact_mut(4) {
                px.copy_from_slice(&rgba);
            }
        }
        self.mark_dirty(Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 });
    }

    pub fn blit_rgba(&mut self, x: u32, y: u32, w: u32, h: u32, src: &[u8]) {
        if w == 0 || h == 0 || x >= self.width || y >= self.height {
            return;
        }
        let copy_w = w.min(self.width - x);
        let copy_h = h.min(self.height - y);
        let src_stride = (w * 4) as usize;
        let copy_bytes = (copy_w * 4) as usize;
        for row in 0..copy_h {
            let src_off = (row as usize) * src_stride;
            let dst_off = (((y + row) * self.width + x) * 4) as usize;
            if src_off + copy_bytes <= src.len() && dst_off + copy_bytes <= self.pixels.len() {
                self.pixels[dst_off..dst_off + copy_bytes]
                    .copy_from_slice(&src[src_off..src_off + copy_bytes]);
            }
        }
        self.mark_dirty(Rect { x, y, w: copy_w, h: copy_h });
    }

    fn mark_dirty(&mut self, r: Rect) {
        self.dirty = Some(match self.dirty {
            None => r,
            Some(prev) => {
                let x0 = prev.x.min(r.x);
                let y0 = prev.y.min(r.y);
                let x1 = (prev.x + prev.w).max(r.x + r.w);
                let y1 = (prev.y + prev.h).max(r.y + r.h);
                Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 }
            }
        });
    }

    /// Take the accumulated dirty region as a tightly-packed RGBA8888 buffer.
    pub fn take_dirty(&mut self) -> Option<DirtyRect> {
        let r = self.dirty.take()?;
        let row_bytes = (r.w * 4) as usize;
        let mut rgba = Vec::with_capacity(row_bytes * r.h as usize);
        for row in 0..r.h {
            let off = (((r.y + row) * self.width + r.x) * 4) as usize;
            rgba.extend_from_slice(&self.pixels[off..off + row_bytes]);
        }
        Some(DirtyRect { x: r.x, y: r.y, w: r.w, h: r.h, rgba })
    }
}
