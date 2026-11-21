// FerrumOS desktop graphics: framebuffer discovery, backbuffer, wallpaper and
// 2D primitives.  All drawing is done into a linear 32-bit backbuffer which is
// blitted to the live framebuffer once per frame (one tight copy).
//
// The framebuffer is 32bpp but the channel masks come from the firmware, so
// every colour goes through `pack()` which honours red/green/blue masks.

use core::ptr;

use crate::font::{FONT, FONT_HEIGHT, FONT_WIDTH};

pub static mut W: usize = 0;
pub static mut H: usize = 0;

static mut FB: usize = 0; // framebuffer base (user VA from SYS_FB_MAP)
static mut PITCH: usize = 0; // framebuffer pitch in bytes
static mut BACK: usize = 0; // backbuffer base
static mut WALL: usize = 0; // pre-rendered wallpaper

#[derive(Clone, Copy)]
struct Chan {
    shift: u32,
    max: u32,
}

static mut RCH: Chan = Chan { shift: 16, max: 255 };
static mut GCH: Chan = Chan { shift: 8, max: 255 };
static mut BCH: Chan = Chan { shift: 0, max: 255 };

pub fn width() -> i32 {
    unsafe { W as i32 }
}

pub fn height() -> i32 {
    unsafe { H as i32 }
}

#[inline]
fn chan(v: u32, c: Chan) -> u32 {
    if c.max == 0 {
        return 0;
    }
    let scaled = if c.max == 255 {
        v
    } else {
        (v * c.max + 127) / 255
    };
    (scaled << c.shift) & (c.max << c.shift)
}

/// Pack an 0xRRGGBB colour into the framebuffer's native pixel format.
#[inline]
pub fn pack(rgb: u32) -> u32 {
    let r = (rgb >> 16) & 0xff;
    let g = (rgb >> 8) & 0xff;
    let b = rgb & 0xff;
    unsafe { chan(r, RCH) | chan(g, GCH) | chan(b, BCH) }
}

#[inline]
pub fn rgb(r: u32, g: u32, b: u32) -> u32 {
    unsafe { chan(r, RCH) | chan(g, GCH) | chan(b, BCH) }
}

/// Blend two 0xRRGGBB colours; `t` is 0..=255.
#[inline(never)]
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

/// Lighten/darken an 0xRRGGBB colour by `d` (-255..=255).
#[inline(never)]
pub fn shade(c: u32, d: i32) -> u32 {
    let adj = |v: u32| -> u32 {
        let n = v as i32 + d;
        n.clamp(0, 255) as u32
    };
    pack((adj((c >> 16) & 0xff) << 16) | (adj((c >> 8) & 0xff) << 8) | adj(c & 0xff))
}

// ---------------------------------------------------------------------------
// init
// ---------------------------------------------------------------------------

/// Discover the framebuffer, map it, allocate the backbuffer + wallpaper and
/// paint the wallpaper.  Returns false when there is no usable framebuffer.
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
    // Channel masks are authoritative: the boot loader reports them in
    // memory-numeric form for both VBE and GOP.
    unsafe {
        RCH = mask_chan(info.red_mask);
        GCH = mask_chan(info.green_mask);
        BCH = mask_chan(info.blue_mask);
        W = info.width as usize;
        H = info.height as usize;
        FB = base as usize;
        PITCH = info.pitch as usize;
        if PITCH < info.width as usize * 4 {
            PITCH = info.width as usize * 4;
        }

        let pixels = W * H;
        let back = crate::mmap(pixels * 4, 3);
        if back < 0 {
            return false;
        }
        BACK = back as usize;
        let wall = crate::mmap(pixels * 4, 3);
        if wall < 0 {
            return false;
        }
        WALL = wall as usize;
    }

    build_wallpaper();
    true
}

/// Fill the backbuffer with the pre-rendered wallpaper (single tight copy).
pub fn clear_to_wallpaper() {
    unsafe {
        if BACK == 0 || WALL == 0 {
            return;
        }
        let n = W * H;
        ptr::copy_nonoverlapping(WALL as *const u32, BACK as *mut u32, n);
    }
}

// ---------------------------------------------------------------------------
// wallpaper
// ---------------------------------------------------------------------------

fn lerp3(a: u32, b: u32, t: u32) -> u32 {
    let ar = (a >> 16) & 0xff;
    let ag = (a >> 8) & 0xff;
    let ab = a & 0xff;
    let br = (b >> 16) & 0xff;
    let bg = (b >> 8) & 0xff;
    let bb = b & 0xff;
    let r = (ar * (255 - t) + br * t) / 255;
    let g = (ag * (255 - t) + bg * t) / 255;
    let bl = (ab * (255 - t) + bb * t) / 255;
    (r << 16) | (g << 8) | bl
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        (x >> 16) as u32
    }
}

fn build_wallpaper() {
    unsafe {
        let w = W;
        let h = H;
        if w == 0 || h == 0 || WALL == 0 {
            return;
        }
        let buf = core::slice::from_raw_parts_mut(WALL as *mut u32, w * h);

        let top = 0x0a0d16u32;
        let bot = 0x141a28u32;
        let amber = (0x2a, 0x18, 0x06);
        let cool = (0x06, 0x14, 0x22);

        let wx = w as i32;
        let hy = h as i32;
        let ax = wx * 4 / 5;
        let ay = hy / 6;
        let bx = wx / 6;
        let by = hy * 3 / 4;
        let glow_r: i64 = (wx.min(hy) as i64) * 3 / 4;

        for y in 0..h {
            let t = (y * 255 / h) as u32;
            let base = lerp3(top, bot, t);
            let row = &mut buf[y * w..(y + 1) * w];
            let dy_a = y as i32 - ay;
            let dy_b = y as i32 - by;
            for x in 0..w {
                let mut r = ((base >> 16) & 0xff) as i32;
                let mut g = ((base >> 8) & 0xff) as i32;
                let mut b = (base & 0xff) as i32;

                // gentle horizontal sheen
                let sheen = (x as i32 * 18 / wx.max(1)) - 9;
                r += sheen / 2;
                g += sheen / 2;
                b += sheen;

                // warm glow top-right
                let dx = x as i32 - ax;
                let d2 = (dx as i64 * dx as i64 + dy_a as i64 * dy_a as i64) / 16;
                if d2 < glow_r {
                    let k = ((glow_r - d2) * 100 / glow_r) as i32;
                    r += amber.0 as i32 * k / 900;
                    g += amber.1 as i32 * k / 900;
                    b += amber.2 as i32 * k / 900;
                }
                // cool glow bottom-left
                let dx = x as i32 - bx;
                let d2 = (dx as i64 * dx as i64 + dy_b as i64 * dy_b as i64) / 20;
                if d2 < glow_r {
                    let k = ((glow_r - d2) * 100 / glow_r) as i32;
                    r += cool.0 as i32 * k / 1100;
                    g += cool.1 as i32 * k / 1100;
                    b += cool.2 as i32 * k / 900;
                }

                // faint 64px grid
                if x % 64 == 0 || y % 64 == 0 {
                    let gx = if x % 64 == 0 { 3 } else { 0 };
                    let gy = if y % 64 == 0 { 3 } else { 0 };
                    r += gx + gy;
                    g += gx + gy;
                    b += gx + gy + 1;
                }

                // vignette at the very edges
                let edge = (x < 3 || y < 3 || x + 3 >= w || y + 3 >= h) as i32;
                r -= edge * 2;
                g -= edge * 2;
                b -= edge * 2;

                row[x] = rgb(r.clamp(0, 255) as u32, g.clamp(0, 255) as u32, b.clamp(0, 255) as u32);
            }
        }

        // deterministic star field
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for i in 0..300 {
            let x = (rng.next() as usize) % w;
            let y = (rng.next() as usize) % (h.saturating_sub(8));
            let v = 40 + (rng.next() % 90);
            let tint = rng.next() % 3;
            let (r, g, b) = match tint {
                0 => (v + 20, v + 12, v),
                1 => (v, v + 8, v + 22),
                _ => (v, v, v + 10),
            };
            let c = rgb(r.min(255), g.min(255), b.min(255));
            buf[y * w + x] = c;
            if i % 37 == 0 && x + 1 < w && y + 1 < h {
                let dim = rgb(r / 3, g / 3, b / 3);
                buf[(y + 1) * w + x] = dim;
                buf[y * w + x + 1] = dim;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// primitives (backbuffer, clipped)
// ---------------------------------------------------------------------------

#[inline]
fn inside(x: i32, y: i32) -> bool {
    x >= 0 && y >= 0 && x < width() && y < height()
}

#[inline(never)]
pub fn pixel(x: i32, y: i32, color: u32) {
    if !inside(x, y) {
        return;
    }
    unsafe {
        let off = y as usize * W + x as usize;
        ptr::write_unaligned((BACK as *mut u32).add(off), color);
    }
}

#[inline(never)]
pub fn fill_rect(x: i32, y: i32, w: i32, h: i32, color: u32) {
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
    let n = (x1 - x0) as usize;
    unsafe {
        for yy in y0..y1 {
            let off = yy as usize * W + x0 as usize;
            let row = core::slice::from_raw_parts_mut((BACK as *mut u32).add(off), n);
            row.fill(color);
        }
    }
}

#[inline(never)]
pub fn hline(x: i32, y: i32, w: i32, color: u32) {
    fill_rect(x, y, w, 1, color);
}

#[inline(never)]
pub fn vline(x: i32, y: i32, h: i32, color: u32) {
    fill_rect(x, y, 1, h, color);
}

#[inline(never)]
pub fn fill_round(x: i32, y: i32, w: i32, h: i32, r: i32, color: u32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = r.max(0).min(w / 2).min(h / 2);
    if r == 0 {
        fill_rect(x, y, w, h, color);
        return;
    }
    fill_rect(x + r, y, w - 2 * r, h, color);
    fill_rect(x, y + r, r, h - 2 * r, color);
    fill_rect(x + w - r, y + r, r, h - 2 * r, color);
    let rr = r * r;
    for dy in 0..r {
        for dx in 0..r {
            if dx * dx + dy * dy <= rr {
                pixel(x + r - 1 - dx, y + r - 1 - dy, color);
                pixel(x + w - r + dx, y + r - 1 - dy, color);
                pixel(x + r - 1 - dx, y + h - r + dy, color);
                pixel(x + w - r + dx, y + h - r + dy, color);
            }
        }
    }
}

/// Rounded rectangle outline of thickness `t`.
#[inline(never)]
pub fn round_stroke(x: i32, y: i32, w: i32, h: i32, r: i32, t: i32, color: u32, bg: u32) {
    fill_round(x, y, w, h, r, color);
    fill_round(x + t, y + t, w - 2 * t, h - 2 * t, (r - t).max(0), bg);
}

#[inline(never)]
pub fn triangle_up(cx: i32, cy: i32, size: i32, color: u32) {
    for i in 0..size {
        fill_rect(cx - i, cy + size - 1 - i, i * 2 + 1, 1, color);
    }
}

pub fn triangle_down(cx: i32, cy: i32, size: i32, color: u32) {
    for i in 0..size {
        fill_rect(cx - i, cy + i, i * 2 + 1, 1, color);
    }
}

pub fn circle(cx: i32, cy: i32, r: i32, color: u32) {
    let rr = r * r;
    for dy in -r..=r {
        let span = {
            let v = rr - dy * dy;
            if v <= 0 {
                0
            } else {
                let mut s = 0i32;
                while (s + 1) * (s + 1) <= v {
                    s += 1;
                }
                s
            }
        };
        fill_rect(cx - span, cy + dy, span * 2 + 1, 1, color);
    }
}

#[inline(never)]
pub fn ring(cx: i32, cy: i32, r: i32, t: i32, color: u32) {
    if r <= 0 {
        return;
    }
    let ri = (r - t).max(0);
    let ro2 = r * r;
    let ri2 = ri * ri;
    for dy in -r..=r {
        let y = cy + dy;
        let xo = isqrt(ro2 - dy * dy);
        if ri2 > dy * dy {
            let xi = isqrt(ri2 - dy * dy);
            let left = xo - xi;
            if left > 0 {
                fill_rect(cx - xo, y, left, 1, color);
                fill_rect(cx + xi + 1, y, left, 1, color);
            }
        } else {
            fill_rect(cx - xo, y, xo * 2 + 1, 1, color);
        }
    }
}

fn isqrt(v: i32) -> i32 {
    if v <= 0 {
        return 0;
    }
    let mut x = v;
    let mut y = (x + 1) / 2;
    while y < x {
        x = y;
        y = (x + v / x) / 2;
    }
    x
}

/// Vertical gradient fill.
#[inline(never)]
pub fn grad_v(x: i32, y: i32, w: i32, h: i32, top: u32, bot: u32) {
    if h <= 0 || w <= 0 {
        return;
    }
    for i in 0..h {
        let t = (i * 255 / h.max(1)) as u32;
        let c = mix(top, bot, t);
        fill_rect(x, y + i, w, 1, c);
    }
}

/// Diagonal sheen used by panels: a vertical gradient with a subtle top-left
/// highlight.
#[inline(never)]
pub fn panel(x: i32, y: i32, w: i32, h: i32, r: i32, top: u32, bot: u32, border: u32) {
    if w <= 0 || h <= 0 {
        return;
    }
    fill_round(x, y, w, h, r, border);
    let r2 = (r - 1).max(0);
    // fill interior with a vertical gradient clipped to the rounded inset
    fill_round(x + 1, y + 1, w - 2, h - 2, r2, mix(top, bot, 128));
    let steps = (h - 2).max(1);
    for i in 0..steps {
        let t = (i * 255 / steps.max(1)) as u32;
        let c = mix(top, bot, t);
        // keep the rounded corners by insetting the first/last rows
        let inset = if i < r2 {
            let dy = r2 - i;
            let mut dx = 0;
            while (dx + 1) * (dx + 1) + dy * dy <= r2 * r2 {
                dx += 1;
            }
            dx
        } else if i >= steps - r2 {
            let dy = i - (steps - r2) + 1;
            let mut dx = 0;
            while (dx + 1) * (dx + 1) + dy * dy <= r2 * r2 {
                dx += 1;
            }
            dx
        } else {
            0
        };
        fill_rect(x + 1 + inset, y + 1 + i, w - 2 - 2 * inset, 1, c);
    }
}

// ---------------------------------------------------------------------------
// text
// ---------------------------------------------------------------------------

/// Draw one glyph.  Returns the advance (8 * scale).
#[inline(never)]
pub fn glyph(x: i32, y: i32, ch: u8, color: u32, scale: i32) -> i32 {
    let g = &FONT[(ch as usize) & 0xff];
    let s = scale.max(1);
    for row in 0..FONT_HEIGHT {
        let bits = g[row];
        for col in 0..FONT_WIDTH {
            if bits & (0x80 >> col) != 0 {
                fill_rect(
                    x + col as i32 * s,
                    y + row as i32 * s,
                    s,
                    s,
                    color,
                );
            }
        }
    }
    (FONT_WIDTH as i32) * s
}

pub fn text_len(s: &[u8], scale: i32) -> i32 {
    s.len() as i32 * FONT_WIDTH as i32 * scale.max(1)
}

/// Draw a byte string.  Returns the x advance.
#[inline(never)]
pub fn text(x: i32, y: i32, s: &[u8], color: u32, scale: i32) -> i32 {
    let mut cx = x;
    let scl = scale.max(1);
    for &b in s {
        if b == b'\n' {
            continue;
        }
        cx += glyph(cx, y, b, color, scl);
    }
    cx
}

/// Draw text clipped to `maxw` pixels (truncated, no ellipsis).
#[inline(never)]
pub fn text_clip(x: i32, y: i32, s: &[u8], color: u32, maxw: i32, scale: i32) -> i32 {
    let scl = scale.max(1);
    let adv = FONT_WIDTH as i32 * scl;
    let maxc = (maxw / adv).max(0) as usize;
    let n = s.len().min(maxc);
    text(x, y, &s[..n], color, scl)
}

/// Draw text with a 1px shadow for titles on light-ish backdrops.
#[inline(never)]
pub fn text_shadow(x: i32, y: i32, s: &[u8], color: u32, shadow: u32, scale: i32) {
    text(x + 1, y + 1, s, shadow, scale);
    text(x, y, s, color, scale);
}

// ---------------------------------------------------------------------------
// cursor
// ---------------------------------------------------------------------------

// Classic arrow pointer, 12x19.  '#' outline, 'W' fill, ' ' transparent.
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
        for (dx, &c) in row.iter().enumerate() {
            if c == b'#' {
                pixel(x + dx as i32, y + dy as i32, outline);
            } else if c == b'W' {
                pixel(x + dx as i32, y + dy as i32, fill);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// present
// ---------------------------------------------------------------------------

/// Copy the backbuffer to the live framebuffer.  Rows are copied with the
/// framebuffer pitch, the only per-frame cost beyond drawing.
pub fn blit() {
    unsafe {
        if FB == 0 || BACK == 0 || W == 0 || H == 0 {
            return;
        }
        let row_bytes = W * 4;
        let dst_base = FB as *mut u8;
        let src_base = BACK as *const u8;
        for y in 0..H {
            let src = src_base.add(y * row_bytes);
            let dst = dst_base.add(y * PITCH);
            ptr::copy_nonoverlapping(src, dst, row_bytes);
        }
    }
}
