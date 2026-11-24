//! Bounded software drawing for the native FerrumOS desktop toolkit.
//!
//! Everything is CPU-side into an XRGB8888/ARGB8888 `wl_shm` buffer: filled
//! rectangles, rounded rectangles, lines, clipping and an 8x16 bitmap font.
//! There is no GPU, no EGL/GL and no external graphics crate.  Every operation
//! clips against a rectangle and validates its buffer bounds, so a bad widget
//! coordinate cannot write outside the surface.

#![allow(dead_code)]

use crate::font::{FONT, FONT_HEIGHT, FONT_WIDTH};

/// A colour in `0x00RRGGBB` form.  The alpha byte is unused by this toolkit's
/// opaque XRGB windows; ARGB layers write explicit alpha through `Canvas`.
pub type Color = u32;

#[inline]
pub const fn rgb(r: u32, g: u32, b: u32) -> Color {
    ((r & 0xff) << 16) | ((g & 0xff) << 8) | (b & 0xff)
}

#[inline]
pub const fn with_alpha(c: Color, a: u8) -> u32 {
    ((a as u32) << 24) | (c & 0x00ff_ffff)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }

    pub const fn empty() -> Rect {
        Rect { x: 0, y: 0, w: 0, h: 0 }
    }

    pub fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        !self.is_empty()
            && x >= self.x
            && y >= self.y
            && x < self.x.saturating_add(self.w)
            && y < self.y.saturating_add(self.h)
    }

    pub fn right(&self) -> i32 {
        self.x.saturating_add(self.w)
    }

    pub fn bottom(&self) -> i32 {
        self.y.saturating_add(self.h)
    }

    pub fn inset(&self, n: i32) -> Rect {
        Rect::new(self.x + n, self.y + n, (self.w - n * 2).max(0), (self.h - n * 2).max(0))
    }

    pub fn intersect(&self, o: Rect) -> Rect {
        let x0 = self.x.max(o.x);
        let y0 = self.y.max(o.y);
        let x1 = self.right().min(o.right());
        let y1 = self.bottom().min(o.bottom());
        if x1 <= x0 || y1 <= y0 {
            Rect::empty()
        } else {
            Rect::new(x0, y0, x1 - x0, y1 - y0)
        }
    }

    pub fn translate(&self, dx: i32, dy: i32) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w, self.h)
    }
}

/// Integer square root for the rounded-corner walk (no floating point).
fn isqrt(v: u64) -> i32 {
    let mut x = v;
    let mut r = 0u64;
    let mut b = 1u64 << 62;
    while b > x {
        b >>= 2;
    }
    while b != 0 {
        if x >= r + b {
            x -= r + b;
            r = (r >> 1) + b;
        } else {
            r >>= 1;
        }
        b >>= 2;
    }
    r as i32
}

/// A clipped 32-bit pixel canvas.  `stride` is in pixels.
pub struct Canvas<'a> {
    px: &'a mut [u32],
    pub width: i32,
    pub height: i32,
    pub stride: i32,
    clip: Rect,
    /// ARGB layers need every normal paint op to be opaque unless the caller
    /// supplied an explicit alpha (shadows/backdrops).  The palette constants
    /// are `0x00RRGGBB`, so forcing alpha here keeps window content opaque
    /// while preserving intentional translucent layers.
    force_opaque: bool,
}

impl<'a> Canvas<'a> {
    pub fn new(px: &'a mut [u32], width: i32, height: i32, stride: i32) -> Canvas<'a> {
        let clip = Rect::new(0, 0, width, height);
        Canvas { px, width, height, stride, clip, force_opaque: false }
    }

    pub fn new_argb(px: &'a mut [u32], width: i32, height: i32, stride: i32) -> Canvas<'a> {
        let clip = Rect::new(0, 0, width, height);
        Canvas { px, width, height, stride, clip, force_opaque: true }
    }

    #[inline]
    fn paint(&self, c: u32) -> u32 {
        if self.force_opaque && (c >> 24) == 0 {
            c | 0xff00_0000
        } else {
            c
        }
    }

    pub fn clip(&self) -> Rect {
        self.clip
    }

    pub fn set_clip(&mut self, r: Rect) {
        self.clip = r.intersect(Rect::new(0, 0, self.width, self.height));
    }

    pub fn clear(&mut self, c: u32) {
        let n = self.stride.max(0) as usize * self.height.max(0) as usize;
        let n = n.min(self.px.len());
        for p in &mut self.px[..n] {
            *p = c;
        }
    }

    #[inline]
    pub fn put(&mut self, x: i32, y: i32, c: u32) {
        if x < self.clip.x || y < self.clip.y {
            return;
        }
        if x >= self.clip.right() || y >= self.clip.bottom() {
            return;
        }
        if x < 0 || y < 0 || x >= self.width || y >= self.height {
            return;
        }
        let c = self.paint(c);
        let off = y as usize * self.stride as usize + x as usize;
        if off < self.px.len() {
            self.px[off] = c;
        }
    }

    pub fn get(&self, x: i32, y: i32) -> u32 {
        if x < 0 || y < 0 || x >= self.width || y >= self.height {
            return 0;
        }
        let off = y as usize * self.stride as usize + x as usize;
        self.px.get(off).copied().unwrap_or(0)
    }

    pub fn fill(&mut self, r: Rect, c: u32) {
        let r = r.intersect(self.clip);
        if r.is_empty() {
            return;
        }
        let c = self.paint(c);
        for y in r.y..r.bottom() {
            let row = y as usize * self.stride as usize;
            let x0 = r.x as usize;
            let x1 = r.right() as usize;
            if row + x1 <= self.px.len() {
                for p in &mut self.px[row + x0..row + x1] {
                    *p = c;
                }
            }
        }
    }

    /// Fill a rectangle with a vertical RGB gradient (top -> bottom).  The
    /// alpha byte is ignored: this is used by opaque XRGB shell layers.
    pub fn fill_vgradient(&mut self, r: Rect, top: Color, bottom: Color) {
        let r = r.intersect(self.clip);
        if r.is_empty() {
            return;
        }
        for y in r.y..r.bottom() {
            let t = (y - r.y) as u32;
            let d = (r.h.max(1) - 1) as u32;
            let mix = |a: u32, b: u32| -> u32 {
                if d == 0 {
                    a
                } else {
                    (a * (d - t) + b * t) / d
                }
            };
            let col = (mix((top >> 16) & 0xff, (bottom >> 16) & 0xff) << 16)
                | (mix((top >> 8) & 0xff, (bottom >> 8) & 0xff) << 8)
                | mix(top & 0xff, bottom & 0xff);
            self.fill(Rect::new(r.x, y, r.w, 1), col);
        }
    }

    /// Set every pixel in `r` to fully transparent.  Used by ARGB windows for
    /// the transparent shadow margin/rounded corner mask.
    pub fn clear_rect(&mut self, r: Rect) {
        let r = r.intersect(self.clip);
        if r.is_empty() {
            return;
        }
        for y in r.y..r.bottom() {
            let row = y as usize * self.stride as usize;
            let x0 = r.x as usize;
            let x1 = r.right() as usize;
            if row + x1 <= self.px.len() {
                for p in &mut self.px[row + x0..row + x1] {
                    *p = 0;
                }
            }
        }
    }

    /// Erase pixels outside the rounded rectangle's four corner arcs.  The
    /// window body is drawn separately; this restores the transparent margin
    /// after an application content closure has filled the content rect.
    pub fn mask_round_corners(&mut self, r: Rect, radius: i32) {
        let rad = radius.clamp(0, r.w / 2).clamp(0, r.h / 2);
        if rad <= 1 {
            return;
        }
        let rad2 = (rad as i64) * (rad as i64);
        for dy in 0..rad {
            let d = (rad - 1 - dy) as i64;
            let inset = rad - isqrt((rad2 - d * d).max(0) as u64);
            if inset <= 0 {
                continue;
            }
            let top = r.y + dy;
            let bottom = r.bottom() - 1 - dy;
            self.clear_rect(Rect::new(r.x, top, inset, 1));
            self.clear_rect(Rect::new(r.right() - inset, top, inset, 1));
            if bottom != top {
                self.clear_rect(Rect::new(r.x, bottom, inset, 1));
                self.clear_rect(Rect::new(r.right() - inset, bottom, inset, 1));
            }
        }
    }

    /// Fill with a constant alpha (0..=255) over the existing pixels.  ARGB
    /// layers use this for shadows; opaque windows normally use `fill`.
    pub fn blend(&mut self, r: Rect, c: Color, alpha: u32) {
        let r = r.intersect(self.clip);
        if r.is_empty() || alpha == 0 {
            return;
        }
        let a = alpha.min(255);
        let sr = (c >> 16) & 0xff;
        let sg = (c >> 8) & 0xff;
        let sb = c & 0xff;
        for y in r.y..r.bottom() {
            let row = y as usize * self.stride as usize;
            for x in r.x..r.right() {
                let off = row + x as usize;
                if off >= self.px.len() {
                    break;
                }
                let d = self.px[off];
                let dr = (d >> 16) & 0xff;
                let dg = (d >> 8) & 0xff;
                let db = d & 0xff;
                let or = (sr * a + dr * (255 - a)) / 255;
                let og = (sg * a + dg * (255 - a)) / 255;
                let ob = (sb * a + db * (255 - a)) / 255;
                let da = (d >> 24) & 0xff;
                let oa = a + da * (255 - a) / 255;
                self.px[off] = (oa << 24) | (or << 16) | (og << 8) | ob;
            }
        }
    }

    pub fn round_rect(&mut self, r: Rect, radius: i32, c: u32) {
        let r = r.intersect(self.clip);
        if r.is_empty() {
            return;
        }
        let rad = radius.clamp(0, r.w / 2).clamp(0, r.h / 2);
        if rad <= 1 {
            self.fill(r, c);
            return;
        }
        let rad2 = (rad as i64) * (rad as i64);
        // Top band, centre band, bottom band.
        for dy in 0..rad {
            let d = (rad - 1 - dy) as i64;
            let inset = rad - isqrt((rad2 - d * d).max(0) as u64);
            let y = r.y + dy;
            self.fill(Rect::new(r.x + inset, y, r.w - inset * 2, 1), c);
            let y2 = r.bottom() - 1 - dy;
            if y2 != y {
                self.fill(Rect::new(r.x + inset, y2, r.w - inset * 2, 1), c);
            }
        }
        if r.h > rad * 2 {
            self.fill(Rect::new(r.x, r.y + rad, r.w, r.h - rad * 2), c);
        }
    }

    pub fn stroke(&mut self, r: Rect, c: u32, t: i32) {
        let t = t.max(1);
        self.fill(Rect::new(r.x, r.y, r.w, t), c);
        self.fill(Rect::new(r.x, r.bottom() - t, r.w, t), c);
        self.fill(Rect::new(r.x, r.y, t, r.h), c);
        self.fill(Rect::new(r.right() - t, r.y, t, r.h), c);
    }

    /// Filled circle via one scanline per row (no floating point).
    pub fn circle(&mut self, cx: i32, cy: i32, radius: i32, c: u32) {
        let rad = radius.max(0);
        if rad == 0 {
            self.put(cx, cy, c);
            return;
        }
        let rad2 = (rad as i64) * (rad as i64);
        for dy in -rad..=rad {
            let d = dy as i64;
            let half = isqrt((rad2 - d * d).max(0) as u64);
            self.fill(Rect::new(cx - half, cy + dy, half * 2 + 1, 1), c);
        }
    }

    /// Circle outline of thickness `t`.
    pub fn ring(&mut self, cx: i32, cy: i32, radius: i32, t: i32, c: u32) {
        let rad = radius.max(1);
        let inner = (rad - t.max(1)).max(0);
        let rad2 = (rad as i64) * (rad as i64);
        let in2 = (inner as i64) * (inner as i64);
        for dy in -rad..=rad {
            let d = (dy as i64) * (dy as i64);
            let half = isqrt((rad2 - d).max(0) as u64);
            let ih = if inner > 0 {
                isqrt((in2 - d).max(0) as u64)
            } else {
                0
            };
            if inner > 0 && half > ih {
                self.fill(Rect::new(cx - half, cy + dy, half - ih, 1), c);
                self.fill(Rect::new(cx + ih + 1, cy + dy, half - ih, 1), c);
            } else if inner == 0 {
                self.fill(Rect::new(cx - half, cy + dy, half * 2 + 1, 1), c);
            }
        }
    }

    pub fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, c: u32) {
        let dx = (x1 - x0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let dy = -(y1 - y0).abs();
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        let mut x = x0;
        let mut y = y0;
        let mut guard = 0;
        loop {
            self.put(x, y, c);
            if x == x1 && y == y1 {
                break;
            }
            let e2 = err * 2;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
            guard += 1;
            if guard > 8192 {
                break;
            }
        }
    }

    /// Draw a thick horizontal/vertical line without diagonal gaps.
    pub fn thick_line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, t: i32, c: u32) {
        let t = t.max(1);
        let dx = (x1 - x0).abs();
        let dy = (y1 - y0).abs();
        let steps = dx.max(dy).max(1);
        for i in 0..=steps {
            let x = x0 + (x1 - x0) * i / steps;
            let y = y0 + (y1 - y0) * i / steps;
            self.fill(Rect::new(x - t / 2, y - t / 2, t, t), c);
        }
    }

    pub fn glyph(&mut self, x: i32, y: i32, ch: u8, c: u32, scale: i32) {
        let scale = scale.clamp(1, 4);
        let glyph = &FONT[ch as usize];
        for (row, bits) in glyph.iter().enumerate() {
            if *bits == 0 {
                continue;
            }
            // Emit horizontal runs, not one rect per lit pixel: terminal
            // cells and labels are the hottest text path in the shell.
            let mut col = 0;
            while col < FONT_WIDTH {
                if bits & (0x80 >> col) == 0 {
                    col += 1;
                    continue;
                }
                let start = col;
                while col < FONT_WIDTH && bits & (0x80 >> col) != 0 {
                    col += 1;
                }
                self.fill(
                    Rect::new(
                        x + start as i32 * scale,
                        y + row as i32 * scale,
                        (col - start) as i32 * scale,
                        scale,
                    ),
                    c,
                );
            }
        }
    }

    /// Render a whole string row by row, merging contiguous runs from
    /// adjacent glyphs into one span.  `track` is the extra inter-glyph
    /// spacing used by the tracked uppercase shell labels.
    fn text_run(&mut self, x: i32, y: i32, s: &str, c: u32, scale: i32, track: i32) -> i32 {
        let scale = scale.clamp(1, 4);
        let per = FONT_WIDTH as i32 * scale + track;
        let bytes = s.as_bytes();
        let mut placed = 0i32;
        for row in 0..FONT_HEIGHT {
            let sy = y + row as i32 * scale;
            let mut pending: Option<(i32, i32)> = None;
            let mut gx = x;
            for &b in bytes {
                let bits = FONT[b as usize][row];
                if bits != 0 {
                    let mut col = 0;
                    while col < FONT_WIDTH {
                        if bits & (0x80 >> col) == 0 {
                            col += 1;
                            continue;
                        }
                        let start = col;
                        while col < FONT_WIDTH && bits & (0x80 >> col) != 0 {
                            col += 1;
                        }
                        let xa = gx + start as i32 * scale;
                        let xb = gx + col as i32 * scale;
                        match pending {
                            Some((pa, pb)) if pa <= xa && xa <= pb => {
                                pending = Some((pa, pb.max(xb)));
                            }
                            Some((pa, pb)) => {
                                self.fill(Rect::new(pa, sy, pb - pa, scale), c);
                                pending = Some((xa, xb));
                            }
                            None => pending = Some((xa, xb)),
                        }
                    }
                }
                gx += per;
                if row == 0 {
                    placed += 1;
                }
            }
            if let Some((pa, pb)) = pending {
                self.fill(Rect::new(pa, sy, pb - pa, scale), c);
            }
        }
        if placed == 0 {
            return x;
        }
        x + placed * per - track
    }

    pub fn text(&mut self, x: i32, y: i32, s: &str, c: u32, scale: i32) -> i32 {
        let scale = scale.clamp(1, 4);
        if s.as_bytes().contains(&b'\n') {
            // Rare multi-line labels keep the historical newline semantics.
            let mut cx = x;
            for b in s.bytes() {
                if b == b'\n' {
                    cx = x;
                    continue;
                }
                self.glyph(cx, y, b, c, scale);
                cx += FONT_WIDTH as i32 * scale;
            }
            return cx;
        }
        self.text_run(x, y, s, c, scale, 0)
    }

    /// Like `text` but inserts `track` extra pixels between glyphs.  Used for
    /// the tracked uppercase labels in the top bar.
    pub fn text_tracked(&mut self, x: i32, y: i32, s: &str, c: u32, scale: i32, track: i32) -> i32 {
        let scale = scale.clamp(1, 4);
        if s.as_bytes().contains(&b'\n') {
            let mut cx = x;
            for b in s.bytes() {
                if b == b'\n' {
                    cx = x;
                    continue;
                }
                self.glyph(cx, y, b, c, scale);
                cx += FONT_WIDTH as i32 * scale + track;
            }
            return cx - track;
        }
        self.text_run(x, y, s, c, scale, track)
    }

    pub fn tracked_width(s: &str, scale: i32, track: i32) -> i32 {
        let scale = scale.clamp(1, 4);
        if s.is_empty() {
            return 0;
        }
        s.bytes().count() as i32 * (FONT_WIDTH as i32 * scale + track) - track
    }

    pub fn text_height(scale: i32) -> i32 {
        FONT_HEIGHT as i32 * scale.clamp(1, 4)
    }

    pub fn text_width(s: &str, scale: i32) -> i32 {
        s.bytes().count() as i32 * FONT_WIDTH as i32 * scale.clamp(1, 4)
    }

    pub fn text_centered(&mut self, cx: i32, y: i32, s: &str, c: u32, scale: i32) {
        let w = Self::text_width(s, scale);
        self.text(cx - w / 2, y, s, c, scale);
    }

    /// Truncate a UTF-8 string to at most `max_px` pixels, appending an ASCII
    /// ellipsis when clipped.  Used by bounded taskbar entries.  Works on
    /// bytes so arbitrary UTF-8 cannot create an invalid string slice.
    pub fn text_clipped(&mut self, x: i32, y: i32, s: &str, max_px: i32, c: u32, scale: i32) -> i32 {
        let scale = scale.clamp(1, 4);
        let per = FONT_WIDTH as i32 * scale;
        let max_chars = (max_px / per).max(0) as usize;
        let bytes = s.as_bytes();
        if bytes.len() <= max_chars {
            self.text(x, y, s, c, scale);
            return x + bytes.len() as i32 * per;
        }
        let mut cx = x;
        let keep = max_chars.saturating_sub(3);
        for &b in &bytes[..keep] {
            self.glyph(cx, y, b, c, scale);
            cx += per;
        }
        if max_chars >= 3 {
            self.text(cx, y, "...", c, scale);
            cx + 3 * per
        } else {
            cx
        }
    }
}
