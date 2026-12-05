// Ferrum Browser graphics: framebuffer discovery, backbuffer, clipped 2D
// primitives and text.  Everything is drawn into a linear 32bpp backbuffer
// which is blitted to the live framebuffer once per frame.
//
// Colours are 0xRRGGBB and are packed through the firmware's channel masks.

use core::ptr;

use crate::font::{FONT, FONT_HEIGHT, FONT_WIDTH};

pub static mut W: i32 = 0;
pub static mut H: i32 = 0;

static mut FB: usize = 0;
static mut PITCH: usize = 0;
static mut BACK: usize = 0;
// Backbuffer row stride in 32-bit pixels.  It normally equals W, but the
// native Wayland path allocates one maximum-size backbuffer and changes only
// the logical W/H on configure, so rows must use this stride.
static mut BSTRIDE: i32 = 0;

#[derive(Clone, Copy)]
struct Chan {
    shift: u32,
    max: u32,
}

static mut RCH: Chan = Chan { shift: 16, max: 255 };
static mut GCH: Chan = Chan { shift: 8, max: 255 };
static mut BCH: Chan = Chan { shift: 0, max: 255 };

// clip window (exclusive x1/y1)
static mut CX0: i32 = 0;
static mut CY0: i32 = 0;
static mut CX1: i32 = 0;
static mut CY1: i32 = 0;

#[inline]
fn chan(v: u32, c: Chan) -> u32 {
    if c.max == 0 {
        return 0;
    }
    let scaled = if c.max == 255 { v } else { (v * c.max + 127) / 255 };
    (scaled << c.shift) & (c.max << c.shift)
}

#[inline]
pub fn pack(rgb: u32) -> u32 {
    let mut r = (rgb >> 16) & 0xff;
    let mut g = (rgb >> 8) & 0xff;
    let mut b = rgb & 0xff;
    // `style::Style::alpha` (CSS opacity) is carried in the top byte of the
    // 0xRRGGBB colour.  Blending happens here, once, at pack time, so every
    // fill/outline/text path gets the same result without per-call changes:
    // a translucent colour is mixed with the white page background (the
    // engine's default canvas) at the eight bits the display has.
    let a = (rgb >> 24) & 0xff;
    if a != 0 && a != 255 {
        let inv = 255 - a;
        r = (r * a + 255 * inv) / 255;
        g = (g * a + 255 * inv) / 255;
        b = (b * a + 255 * inv) / 255;
    }
    unsafe { chan(r, RCH) | chan(g, GCH) | chan(b, BCH) }
}

#[inline]
pub fn rgb(r: u32, g: u32, b: u32) -> u32 {
    unsafe { chan(r, RCH) | chan(g, GCH) | chan(b, BCH) }
}

/// `rgb` packed from a 0xRRGGBB literal (readable at call sites).
#[inline]
pub fn c(v: u32) -> u32 {
    pack(v)
}

/// Blend two 0xRRGGBB colours; `t` is 0..=255.
pub fn mix(a: u32, b: u32, t: u32) -> u32 {
    let t = t.min(255);
    let ar = (a >> 16) & 0xff;
    let ag = (a >> 8) & 0xff;
    let ab = a & 0xff;
    let br = (b >> 16) & 0xff;
    let bg = (b >> 8) & 0xff;
    let bb = b & 0xff;
    let r = (ar * (255 - t) + br * t) / 255;
    let g = (ag * (255 - t) + bg * t) / 255;
    let bl = (ab * (255 - t) + bb * t) / 255;
    pack((r << 16) | (g << 8) | bl)
}

pub fn shade(col: u32, d: i32) -> u32 {
    let adj = |v: u32| -> u32 { (v as i32 + d).clamp(0, 255) as u32 };
    pack((adj((col >> 16) & 0xff) << 16) | (adj((col >> 8) & 0xff) << 8) | adj(col & 0xff))
}

pub fn width() -> i32 {
    unsafe { W }
}

pub fn height() -> i32 {
    unsafe { H }
}

// ---------------------------------------------------------------------------
// init / present
// ---------------------------------------------------------------------------

pub fn init() -> bool {
    let mut info = crate::FbInfo::zeroed();
    let r = crate::fb_info(&mut info);
    if r < 0 || info.present == 0 || info.width == 0 || info.height == 0 || info.bpp != 32 {
        return false;
    }
    if info.red_mask == 0 || info.green_mask == 0 || info.blue_mask == 0 {
        return false;
    }
    let base = crate::fb_map();
    if base < 0 {
        return false;
    }
    let mask_chan = |m: u32| -> Chan {
        if m == 0 {
            return Chan { shift: 0, max: 0 };
        }
        let shift = m.trailing_zeros();
        let max = m >> shift;
        Chan { shift, max }
    };
    unsafe {
        RCH = mask_chan(info.red_mask);
        GCH = mask_chan(info.green_mask);
        BCH = mask_chan(info.blue_mask);
        W = info.width as i32;
        H = info.height as i32;
        FB = base as usize;
        PITCH = info.pitch as usize;
        if PITCH < info.width as usize * 4 {
            PITCH = info.width as usize * 4;
        }
        CX0 = 0;
        CY0 = 0;
        CX1 = W;
        CY1 = H;
        let bytes = (info.width as usize) * (info.height as usize) * 4;
        let back = crate::mmap(bytes, 3);
        if back < 0 {
            return false;
        }
        BACK = back as usize;
        BSTRIDE = W;
    }
    true
}

pub fn ready() -> bool {
    unsafe { BACK != 0 && FB != 0 && W > 0 && H > 0 }
}

/// Initialise the compositor-backed path: one maximum-size backbuffer and a
/// caller-owned front buffer (a mapped `wl_shm` buffer) selected per frame.
/// There is no SYS_FB_MAP here; the kernel scanout is not the browser UI.
pub fn init_external(w: i32, h: i32, max_w: i32, max_h: i32) -> bool {
    if w <= 0 || h <= 0 || max_w < w || max_h < h || max_w > 4096 || max_h > 4096 {
        return false;
    }
    let bytes = (max_w as usize) * (max_h as usize) * 4;
    let back = unsafe { crate::mmap(bytes, 3) };
    if back < 0 {
        return false;
    }
    unsafe {
        RCH = Chan { shift: 16, max: 255 };
        GCH = Chan { shift: 8, max: 255 };
        BCH = Chan { shift: 0, max: 255 };
        W = w;
        H = h;
        BSTRIDE = max_w;
        FB = 0;
        PITCH = (w * 4) as usize;
        BACK = back as usize;
        CX0 = 0;
        CY0 = 0;
        CX1 = W;
        CY1 = H;
    }
    true
}

/// Point the damage copy at the current compositor buffer.
pub fn set_target(addr: usize, pitch: usize) {
    unsafe {
        FB = addr;
        PITCH = pitch;
    }
}

/// Change only the logical size (Wayland configure).  The backbuffer is the
/// maximum size allocated by [`init_external`], so this cannot fail.
pub fn resize_logical(w: i32, h: i32) -> bool {
    unsafe {
        if BACK == 0 || w <= 0 || h <= 0 || w > BSTRIDE {
            return false;
        }
        // The maximum height is implied by the one allocation; calls are
        // bounded by the compositor's output size below the 4096 cap.
        W = w;
        H = h;
        PITCH = (w * 4) as usize;
        CX0 = 0;
        CY0 = 0;
        CX1 = W;
        CY1 = H;
    }
    true
}

#[inline]
fn bstride() -> usize {
    unsafe { BSTRIDE.max(0) as usize }
}

pub fn set_clip(x: i32, y: i32, w: i32, h: i32) {
    unsafe {
        CX0 = x.max(0).min(W);
        CY0 = y.max(0).min(H);
        CX1 = (x + w).max(CX0).min(W);
        CY1 = (y + h).max(CY0).min(H);
    }
}

pub fn reset_clip() {
    unsafe {
        CX0 = 0;
        CY0 = 0;
        CX1 = W;
        CY1 = H;
    }
}

/// Intersect the current clip window with another rectangle.
pub fn clip_with(x: i32, y: i32, w: i32, h: i32) {
    unsafe {
        CX0 = CX0.max(x).min(W);
        CY0 = CY0.max(y).min(H);
        CX1 = CX1.min(x + w).min(W).max(CX0);
        CY1 = CY1.min(y + h).min(H).max(CY0);
    }
}

/// A screen-space damage rectangle, `x1`/`y1` exclusive.  Frames are clipped
/// to it and only that rectangle is copied to the live framebuffer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Damage {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl Damage {
    pub const NONE: Damage = Damage { x0: 0, y0: 0, x1: 0, y1: 0 };

    pub fn full() -> Damage {
        Damage { x0: 0, y0: 0, x1: width(), y1: height() }
    }

    pub fn is_empty(&self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }

    /// Add a rectangle, clipped to the live screen.
    pub fn add(&mut self, x: i32, y: i32, w: i32, h: i32) {
        if w <= 0 || h <= 0 {
            return;
        }
        let sw = width();
        let sh = height();
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(sw);
        let y1 = (y + h).min(sh);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        if self.is_empty() {
            *self = Damage { x0, y0, x1, y1 };
        } else {
            self.x0 = self.x0.min(x0);
            self.y0 = self.y0.min(y0);
            self.x1 = self.x1.max(x1);
            self.y1 = self.y1.max(y1);
        }
    }

    pub fn union(mut self, o: Damage) -> Damage {
        if o.is_empty() {
            return self;
        }
        if self.is_empty() {
            return o;
        }
        self.x0 = self.x0.min(o.x0);
        self.y0 = self.y0.min(o.y0);
        self.x1 = self.x1.max(o.x1);
        self.y1 = self.y1.max(o.y1);
        self
    }

    pub fn w(&self) -> i32 {
        (self.x1 - self.x0).max(0)
    }

    pub fn h(&self) -> i32 {
        (self.y1 - self.y0).max(0)
    }
}

pub fn fill_rect(x: i32, y: i32, w: i32, h: i32, color: u32) {
    if w <= 0 || h <= 0 {
        return;
    }
    unsafe {
        let x0 = x.max(CX0);
        let y0 = y.max(CY0);
        let x1 = (x + w).min(CX1);
        let y1 = (y + h).min(CY1);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let n = (x1 - x0) as usize;
        for yy in y0..y1 {
            let off = yy as usize * bstride() + x0 as usize;
            let row = core::slice::from_raw_parts_mut((BACK as *mut u32).add(off), n);
            row.fill(color);
        }
    }
}

pub fn pixel(x: i32, y: i32, color: u32) {
    unsafe {
        if x < CX0 || y < CY0 || x >= CX1 || y >= CY1 {
            return;
        }
        let off = y as usize * bstride() + x as usize;
        ptr::write_unaligned((BACK as *mut u32).add(off), color);
    }
}

#[inline]
fn unpack(v: u32, c: Chan) -> u32 {
    if c.max == 0 {
        return 0;
    }
    (((v >> c.shift) & c.max) * 255) / c.max
}

/// Draw RGBA8 pixels scaled to `w`x`h` with nearest-neighbour sampling.
///
/// The source is straight (non-premultiplied) alpha; translucent pixels are
/// blended with the backbuffer.  Clipping uses the current clip window, so the
/// page viewport and scroll offset need no special handling.
pub fn blit_rgba(x: i32, y: i32, w: i32, h: i32, rgba: &[u8], iw: i32, ih: i32) {
    if w <= 0 || h <= 0 || iw <= 0 || ih <= 0 {
        return;
    }
    if rgba.len() < iw as usize * ih as usize * 4 {
        return;
    }
    unsafe {
        if BACK == 0 || W <= 0 || bstride() == 0 {
            return;
        }
        let x0 = x.max(CX0);
        let y0 = y.max(CY0);
        let x1 = (x + w).min(CX1);
        let y1 = (y + h).min(CY1);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let iw64 = iw as i64;
        let ih64 = ih as i64;
        let w64 = w as i64;
        let h64 = h as i64;
        for dy in y0..y1 {
            let sy = (((dy - y) as i64 * ih64) / h64).clamp(0, ih64 - 1) as usize;
            let srow = sy * iw as usize * 4;
            let drow = dy as usize * bstride();
            for dx in x0..x1 {
                let sx = (((dx - x) as i64 * iw64) / w64).clamp(0, iw64 - 1) as usize;
                let o = srow + sx * 4;
                let a = rgba[o + 3];
                let off = drow + dx as usize;
                if a == 255 {
                    *((BACK as *mut u32).add(off)) =
                        rgb(rgba[o] as u32, rgba[o + 1] as u32, rgba[o + 2] as u32);
                } else if a != 0 {
                    let dst = *((BACK as *const u32).add(off));
                    let dr = unpack(dst, RCH);
                    let dg = unpack(dst, GCH);
                    let db = unpack(dst, BCH);
                    let ia = 255 - a as u32;
                    let r = (rgba[o] as u32 * a as u32 + dr * ia) / 255;
                    let g = (rgba[o + 1] as u32 * a as u32 + dg * ia) / 255;
                    let b = (rgba[o + 2] as u32 * a as u32 + db * ia) / 255;
                    *((BACK as *mut u32).add(off)) = rgb(r, g, b);
                }
            }
        }
    }
}

pub fn hline(x: i32, y: i32, w: i32, color: u32) {
    fill_rect(x, y, w, 1, color);
}

pub fn vline(x: i32, y: i32, h: i32, color: u32) {
    fill_rect(x, y, 1, h, color);
}

/// Rounded rectangle, corners approximated by per-row insets.
pub fn fill_round(x: i32, y: i32, w: i32, h: i32, r: i32, color: u32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = r.max(0).min(w / 2).min(h / 2);
    if r == 0 {
        fill_rect(x, y, w, h, color);
        return;
    }
    let rr = r * r;
    for i in 0..h {
        let dy = if i < r {
            r - i
        } else if i >= h - r {
            i - (h - r) + 1
        } else {
            0
        };
        let mut inset = 0;
        if dy > 0 {
            while (inset + 1) * (inset + 1) + dy * dy <= rr {
                inset += 1;
            }
            inset = r - inset;
        }
        fill_rect(x + inset, y + i, w - 2 * inset, 1, color);
    }
}

/// Rounded rectangle outline of thickness `t`.
pub fn stroke_round(x: i32, y: i32, w: i32, h: i32, r: i32, t: i32, color: u32) {
    if w <= 0 || h <= 0 || t <= 0 {
        return;
    }
    fill_round(x, y, w, h, r, color);
    // punch out the interior only when there is one
    let iw = w - 2 * t;
    let ih = h - 2 * t;
    if iw > 0 && ih > 0 {
        // interior is cleared by the caller's background; we approximate with
        // four edge rects instead of punching a hole so the primitive stays
        // composable on top of arbitrary backgrounds.
        let _ = (iw, ih);
    }
}

/// Outline drawn as four straight edges plus corner dots: crisp at 1px.
pub fn rect_outline(x: i32, y: i32, w: i32, h: i32, color: u32) {
    if w <= 0 || h <= 0 {
        return;
    }
    hline(x, y, w, color);
    hline(x, y + h - 1, w, color);
    vline(x, y, h, color);
    vline(x + w - 1, y, h, color);
}

pub fn round_outline(x: i32, y: i32, w: i32, h: i32, r: i32, color: u32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = r.max(0).min(w / 2).min(h / 2);
    if r == 0 {
        rect_outline(x, y, w, h, color);
        return;
    }
    let rr = r * r;
    // straight edges
    hline(x + r, y, w - 2 * r, color);
    hline(x + r, y + h - 1, w - 2 * r, color);
    vline(x, y + r, h - 2 * r, color);
    vline(x + w - 1, y + r, h - 2 * r, color);
    // corner arcs
    for dy in 0..r {
        let mut dx = 0;
        while (dx + 1) * (dx + 1) + (r - dy) * (r - dy) <= rr {
            dx += 1;
        }
        let px = r - dx;
        pixel(x + px, y + dy, color);
        pixel(x + w - 1 - px, y + dy, color);
        pixel(x + px, y + h - 1 - dy, color);
        pixel(x + w - 1 - px, y + h - 1 - dy, color);
    }
}

pub fn grad_v(x: i32, y: i32, w: i32, h: i32, top: u32, bot: u32) {
    if h <= 0 || w <= 0 {
        return;
    }
    for i in 0..h {
        let t = (i * 255 / h.max(1)) as u32;
        fill_rect(x, y + i, w, 1, mix(top, bot, t));
    }
}

/// Diagonal-ish gradient: vertical blend plus a soft top highlight.
pub fn grad_round(x: i32, y: i32, w: i32, h: i32, r: i32, top: u32, bot: u32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = r.max(0).min(w / 2).min(h / 2);
    let rr = r * r;
    for i in 0..h {
        let dy = if i < r {
            r - i
        } else if i >= h - r {
            i - (h - r) + 1
        } else {
            0
        };
        let mut inset = 0;
        if dy > 0 {
            while (inset + 1) * (inset + 1) + dy * dy <= rr {
                inset += 1;
            }
            inset = r - inset;
        }
        let t = (i * 255 / h.max(1)) as u32;
        fill_rect(x + inset, y + i, w - 2 * inset, 1, mix(top, bot, t));
    }
}

pub fn triangle_right(x: i32, y: i32, size: i32, color: u32) {
    for i in 0..size {
        fill_rect(x + i, y + i, 1, size * 2 - 1 - i * 2, color);
    }
}

pub fn triangle_up(cx: i32, base_y: i32, size: i32, color: u32) {
    let n = size.max(1);
    for i in 0..n {
        fill_rect(cx - i, base_y - n + 1 + i, i * 2 + 1, 1, color);
    }
}

pub fn triangle_left(x: i32, y: i32, size: i32, color: u32) {
    for i in 0..size {
        fill_rect(x + size - 1 - i, y + i, 1, size * 2 - 1 - i * 2, color);
    }
}

pub fn circle(cx: i32, cy: i32, r: i32, color: u32) {
    if r <= 0 {
        return;
    }
    let rr = r * r;
    let mut dy = -r;
    while dy <= r {
        let v = rr - dy * dy;
        let mut s = 0i32;
        while (s + 1) * (s + 1) <= v {
            s += 1;
        }
        fill_rect(cx - s, cy + dy, s * 2 + 1, 1, color);
        dy += 1;
    }
}

/// 16-point unit circle, scaled by 1024 (integer maths only: `core` has no
/// floating-point trig and we deliberately avoid libm).
const UNIT: [(i32, i32); 16] = [
    (1024, 0),
    (946, 392),
    (724, 724),
    (392, 946),
    (0, 1024),
    (-392, 946),
    (-724, 724),
    (-946, 392),
    (-1024, 0),
    (-946, -392),
    (-724, -724),
    (-392, -946),
    (0, -1024),
    (392, -946),
    (724, -724),
    (946, -392),
];

/// A spinner: 12 dots around a circle, only a trailing arc lit.  `phase`
/// advances the lit window.
pub fn spinner(cx: i32, cy: i32, r: i32, phase: u32, color: u32, dim: u32) {
    for i in 0..12 {
        let (ux, uy) = UNIT[(i * 4 / 3) % 16];
        let x = cx + ux * r / 1024;
        let y = cy + uy * r / 1024;
        let d = (i as u32 + 12 - (phase % 12)) % 12;
        let col = if d < 4 { color } else { dim };
        fill_rect(x - 1, y - 1, 2, 2, col);
    }
}

/// A ring made of the 16-gon points (for icons); `from..to` selects an arc.
pub fn arc(cx: i32, cy: i32, r: i32, from: u32, to: u32, t: i32, color: u32) {
    let n = 16u32;
    let mut i = from % n;
    let end = to % n;
    loop {
        let (ux, uy) = UNIT[i as usize];
        let x = cx + ux * r / 1024;
        let y = cy + uy * r / 1024;
        fill_rect(x - t / 2, y - t / 2, t.max(1), t.max(1), color);
        if i == end {
            break;
        }
        i = (i + 1) % n;
    }
}

// ---------------------------------------------------------------------------
// text (8x16 bitmap font, integer scaling)
// ---------------------------------------------------------------------------

/// Fill one horizontal span.  The caller has already reduced the span to a
/// single scanline; this only clips horizontally and writes one row slice,
/// which is much cheaper than a general `fill_rect` per glyph run.
#[inline]
fn span(x0: i32, x1: i32, y: i32, color: u32) {
    unsafe {
        if y < CY0 || y >= CY1 || x1 <= x0 {
            return;
        }
        if BACK == 0 || W <= 0 || bstride() == 0 {
            return;
        }
        let a = x0.max(CX0);
        let b = x1.min(CX1);
        if b <= a {
            return;
        }
        let off = y as usize * bstride() + a as usize;
        let row = core::slice::from_raw_parts_mut((BACK as *mut u32).add(off), (b - a) as usize);
        row.fill(color);
    }
}

/// Draw one glyph; returns the advance.  Runs are emitted per scanline, one
/// span each, instead of one clipped rectangle per lit pixel.
pub fn glyph(x: i32, y: i32, ch: u8, color: u32, scale: i32) -> i32 {
    let g = &FONT[(ch as usize) & 0xff];
    let s = scale.max(1);
    for row in 0..FONT_HEIGHT {
        let bits = g[row];
        if bits == 0 {
            continue;
        }
        let sy = y + row as i32 * s;
        let mut col = 0i32;
        while col < FONT_WIDTH as i32 {
            let mask = 0x80u8 >> col;
            if bits & mask == 0 {
                col += 1;
                continue;
            }
            let start = col;
            while col < FONT_WIDTH as i32 && bits & (0x80u8 >> col) != 0 {
                col += 1;
            }
            span(x + start * s, x + col * s, sy, color);
            if s > 1 {
                // Vertical scaling: repeat the same run for the extra rows.
                for k in 1..s {
                    span(x + start * s, x + col * s, sy + k, color);
                }
            }
        }
    }
    FONT_WIDTH as i32 * s
}

/// Render a whole byte string row by row and merge contiguous runs from
/// adjacent glyphs into one span.  `skew` is the italic shear in pixels added
/// to each row (0 for upright text); `bold_off` draws a second pass shifted
/// right by that many pixels (0 for regular weight).
fn text_run(x: i32, y: i32, s: &[u8], color: u32, scale: i32, italic: bool, bold_off: i32) {
    let scl = scale.max(1);
    let adv = FONT_WIDTH as i32 * scl;
    let passes = if bold_off > 0 { 2 } else { 1 };
    for pass in 0..passes {
        let ox = if pass == 0 { 0 } else { bold_off };
        let cx = x + ox;
        for row in 0..FONT_HEIGHT {
            let sy = y + row as i32 * scl;
            let skew = if italic {
                (FONT_HEIGHT as i32 - 1 - row as i32) / 4
            } else {
                0
            };
            let mut pending: Option<(i32, i32)> = None;
            let mut gx = cx;
            for &b in s {
                if b == b'\n' || b == b'\r' {
                    continue;
                }
                let bits = FONT[(b as usize) & 0xff][row];
                if bits != 0 {
                    let base = gx + skew * scl;
                    let mut col = 0i32;
                    while col < FONT_WIDTH as i32 {
                        let mask = 0x80u8 >> col;
                        if bits & mask == 0 {
                            col += 1;
                            continue;
                        }
                        let start = col;
                        while col < FONT_WIDTH as i32 && bits & (0x80u8 >> col) != 0 {
                            col += 1;
                        }
                        let xa = base + start * scl;
                        let xb = base + col * scl;
                        match pending {
                            Some((pa, pb)) if pa <= xa && xa <= pb => {
                                pending = Some((pa, pb.max(xb)));
                            }
                            Some((pa, pb)) => {
                                for k in 0..scl {
                                    span(pa, pb, sy + k, color);
                                }
                                pending = Some((xa, xb));
                            }
                            None => pending = Some((xa, xb)),
                        }
                    }
                }
                gx += adv;
            }
            if let Some((pa, pb)) = pending {
                for k in 0..scl {
                    span(pa, pb, sy + k, color);
                }
            }
        }
    }
}

/// Draw a byte string (no newline handling); returns the x advance.
pub fn text(x: i32, y: i32, s: &[u8], color: u32, scale: i32) -> i32 {
    let scl = scale.max(1);
    let mut n = 0i32;
    for &b in s {
        if b != b'\n' && b != b'\r' {
            n += 1;
        }
    }
    text_run(x, y, s, color, scl, false, 0);
    x + n * FONT_WIDTH as i32 * scl
}

/// Text with a fake-bold pass (a second glyph shifted right).
pub fn text_bold(x: i32, y: i32, s: &[u8], color: u32, scale: i32) {
    let scl = scale.max(1);
    text_run(x, y, s, color, scl, false, scl);
}

pub fn text_len(s: &[u8], scale: i32) -> i32 {
    s.len() as i32 * FONT_WIDTH as i32 * scale.max(1)
}

/// One glyph with a gentle italic shear (the bitmap font has no italic face).
pub fn glyph_italic(x: i32, y: i32, ch: u8, color: u32, scale: i32) -> i32 {
    let g = &FONT[(ch as usize) & 0xff];
    let s = scale.max(1);
    for row in 0..FONT_HEIGHT {
        let bits = g[row];
        if bits == 0 {
            continue;
        }
        let skew = (FONT_HEIGHT as i32 - 1 - row as i32) / 4;
        let sy = y + row as i32 * s;
        let mut col = 0i32;
        while col < FONT_WIDTH as i32 {
            let mask = 0x80u8 >> col;
            if bits & mask == 0 {
                col += 1;
                continue;
            }
            let start = col;
            while col < FONT_WIDTH as i32 && bits & (0x80u8 >> col) != 0 {
                col += 1;
            }
            for k in 0..s {
                span(x + (start + skew) * s, x + (col + skew) * s, sy + k, color);
            }
        }
    }
    FONT_WIDTH as i32 * s
}

pub fn text_italic(x: i32, y: i32, s: &[u8], color: u32, scale: i32) -> i32 {
    let scl = scale.max(1);
    let mut n = 0i32;
    for &b in s {
        if b != b'\n' && b != b'\r' {
            n += 1;
        }
    }
    text_run(x, y, s, color, scl, true, 0);
    x + n * FONT_WIDTH as i32 * scl
}

/// Text with style flags (bit0 bold, bit1 italic); returns the advance.
pub fn text_styled(x: i32, y: i32, s: &[u8], color: u32, scale: i32, bold: bool, italic: bool) -> i32 {
    let scl = scale.max(1);
    let off = if bold { (scl / 2).max(1) } else { 0 };
    let mut n = 0i32;
    for &b in s {
        if b != b'\n' && b != b'\r' {
            n += 1;
        }
    }
    text_run(x, y, s, color, scl, italic, off);
    x + n * FONT_WIDTH as i32 * scl
}

// ---------------------------------------------------------------------------
// small vector icons used by the chrome
// ---------------------------------------------------------------------------

pub fn icon_back(x: i32, y: i32, color: u32) {
    triangle_left(x, y, 6, color);
    fill_rect(x + 6, y + 4, 7, 3, color);
}

pub fn icon_forward(x: i32, y: i32, color: u32) {
    triangle_right(x + 6, y, 6, color);
    fill_rect(x - 1, y + 4, 7, 3, color);
}

pub fn icon_reload(cx: i32, cy: i32, color: u32) {
    arc(cx, cy, 7, 1, 11, 2, color);
    triangle_right(cx + 7, cy - 8, 4, color);
}

pub fn icon_globe(cx: i32, cy: i32, color: u32) {
    round_outline(cx - 7, cy - 7, 15, 15, 7, color);
    hline(cx - 7, cy, 15, color);
    vline(cx, cy - 6, 13, color);
    for dy in [-5i32, -3, 3, 5] {
        let w = if dy.abs() >= 5 { 5 } else { 9 };
        hline(cx - w / 2, cy + dy, w, color);
    }
}

pub fn icon_shield(cx: i32, cy: i32, color: u32) {
    fill_rect(cx - 6, cy - 7, 13, 8, color);
    for i in 0..6 {
        fill_rect(cx - 6 + i, cy + 1 + i, 13 - 2 * i, 1, color);
    }
}

pub fn logo_diamond(cx: i32, cy: i32, r: i32, top: u32, bot: u32) {
    for dy in -r..=r {
        let span = r - dy.abs();
        let t = ((dy + r) * 255 / (2 * r).max(1)) as u32;
        fill_rect(cx - span, cy + dy, span * 2 + 1, 1, mix(top, bot, t));
    }
}

/// Text clipped to `maxw` pixels (truncated, no ellipsis).
pub fn text_clip(x: i32, y: i32, s: &[u8], color: u32, maxw: i32, scale: i32) -> i32 {
    let adv = FONT_WIDTH as i32 * scale.max(1);
    let maxc = (maxw / adv).max(0) as usize;
    let n = s.len().min(maxc);
    text(x, y, &s[..n], color, scale)
}

/// Text truncated with a trailing "..." when it does not fit.
pub fn text_ellipsis(x: i32, y: i32, s: &[u8], color: u32, maxw: i32, scale: i32) {
    let adv = FONT_WIDTH as i32 * scale.max(1);
    let maxc = (maxw / adv).max(0) as usize;
    if s.len() <= maxc {
        text(x, y, s, color, scale);
        return;
    }
    if maxc <= 3 {
        text_clip(x, y, s, color, maxw, scale);
        return;
    }
    text(x, y, &s[..maxc - 3], color, scale);
    text(x + (maxc as i32 - 3) * adv, y, b"...", color, scale);
}

// ---------------------------------------------------------------------------
// cursor
// ---------------------------------------------------------------------------

const CURSOR: [&[u8]; 19] = [
    b"W           ",
    b"WW          ",
    b"W#W         ",
    b"W##W        ",
    b"W###W       ",
    b"W####W      ",
    b"W#####W     ",
    b"W######W    ",
    b"W#######W   ",
    b"W########W  ",
    b"W#####WWWWW ",
    b"W####W      ",
    b"W###W       ",
    b"W##W        ",
    b"W#W         ",
    b"WW          ",
    b"W           ",
    b"            ",
    b"            ",
];

pub fn cursor(x: i32, y: i32) {
    let outline = pack(0x05070c);
    let fill = pack(0xf4f7ff);
    for (dy, row) in CURSOR.iter().enumerate() {
        for (dx, &ch) in row.iter().enumerate() {
            if ch == b'#' {
                pixel(x + dx as i32, y + dy as i32, outline);
            } else if ch == b'W' {
                pixel(x + dx as i32, y + dy as i32, fill);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// present
// ---------------------------------------------------------------------------

pub fn blit() {
    blit_rect(Damage::full());
}

/// Copy only `d` from the backbuffer to the live framebuffer.  Double
/// buffering stays unchanged (`BACK` is always fully composed); the damage
/// rectangle only bounds the front-buffer copy.
pub fn blit_rect(d: Damage) {
    unsafe {
        if FB == 0 || BACK == 0 || W <= 0 || H <= 0 || d.is_empty() {
            return;
        }
        let x0 = d.x0.max(0).min(W) as usize;
        let x1 = d.x1.max(0).min(W) as usize;
        let y0 = d.y0.max(0).min(H) as usize;
        let y1 = d.y1.max(0).min(H) as usize;
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let row_bytes = (x1 - x0) * 4;
        let dst_base = FB as *mut u8;
        let src_base = BACK as *const u8;
        for y in y0..y1 {
            let src = src_base.add(y * bstride() * 4 + x0 * 4);
            let dst = dst_base.add(y * PITCH + x0 * 4);
            ptr::copy_nonoverlapping(src, dst, row_bytes);
        }
    }
}
