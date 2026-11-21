// Small vector icons drawn with gfx primitives.

use crate::gfx;
use crate::theme;

fn p(c: u32) -> u32 {
    gfx::pack(c)
}

/// Filled hexagon (flat-top), used as the FerrumOS mark.
pub fn hexagon(cx: i32, cy: i32, r: i32, color: u32) {
    let c = p(color);
    // flat-top hexagon: vertices at angles 0,60,...  (pointy left/right)
    let h = r;
    let w = r * 87 / 100;
    for dy in -h..=h {
        let t = dy.abs() as i64 * 100 / h.max(1) as i64;
        // width shrinks linearly outside the middle third
        let inset = if t > 50 { (t - 50) * w as i64 / 50 } else { 0 };
        let half = w as i64 - inset;
        if half <= 0 {
            continue;
        }
        gfx::fill_rect(cx - half as i32, cy + dy, (half * 2 + 1) as i32, 1, c);
    }
}

pub fn logo(cx: i32, cy: i32, r: i32) {
    hexagon(cx, cy, r, theme::ACCENT);
    hexagon(cx, cy, r * 62 / 100, 0x101319);
    hexagon(cx, cy, r * 30 / 100, theme::ACCENT_HI);
}

pub fn icon_terminal(x: i32, y: i32, s: i32, color: u32) {
    let c = p(color);
    gfx::fill_round(x, y, s, s, 4, c);
    let bg = p(0x0c1018);
    gfx::fill_round(x + 2, y + 2, s - 4, s - 4, 3, bg);
    // prompt ">" chevron + underscore
    let cx = x + s / 4;
    let cy = y + s / 2 - 1;
    for i in 0..4 {
        gfx::fill_rect(cx + i, cy - 4 + i, 2, 2, c);
        gfx::fill_rect(cx + i, cy + 2 - i, 2, 2, c);
    }
    gfx::fill_rect(cx + 7, cy + 3, 6, 2, c);
}

pub fn icon_files(x: i32, y: i32, s: i32, color: u32) {
    let c = p(color);
    gfx::fill_round(x, y + s / 5, s, s - s / 5, 3, c);
    gfx::fill_round(x, y + s / 8, s / 2 + 2, s / 3, 2, c);
    let bg = p(gfx::shade(color, -28) & 0xffffff);
    gfx::fill_rect(x + 2, y + s / 2, s - 4, s / 2 - 3, bg);
    gfx::hline(x + 2, y + s / 3 + 2, s - 4, p(0xffffff));
}

pub fn icon_monitor(x: i32, y: i32, s: i32, color: u32) {
    let c = p(color);
    let dim = p(gfx::shade(color, -60) & 0xffffff);
    let base = y + s - 2;
    let bw = (s - 6) / 3;
    let bars = [s / 3, s / 2, s * 2 / 3];
    for (i, bh) in bars.iter().enumerate() {
        let bx = x + 3 + i as i32 * (bw + 1);
        gfx::fill_rect(bx, base - bh, bw, *bh, if i == 2 { c } else { dim });
    }
    gfx::fill_rect(x + 2, base, s - 4, 2, c);
}

pub fn icon_about(x: i32, y: i32, s: i32, color: u32) {
    let c = p(color);
    gfx::ring(x + s / 2, y + s / 2, s / 2, 2, c);
    gfx::fill_rect(x + s / 2 - 1, y + s / 4, 3, 3, c);
    gfx::fill_rect(x + s / 2 - 1, y + s / 2 - 1, 3, s / 3, c);
}

pub fn icon_exit(x: i32, y: i32, s: i32, color: u32) {
    let c = p(color);
    let cx = x + s / 2;
    let cy = y + s / 2;
    let r = s / 2 - 1;
    // open ring (power symbol)
    for dy in -r..=r {
        let yy = cy + dy;
        let v = r * r - dy * dy;
        if v < 0 {
            continue;
        }
        let mut span = 0i32;
        while (span + 1) * (span + 1) <= v {
            span += 1;
        }
        // skip the top wedge
        if dy < -(r * 55 / 100) {
            gfx::fill_rect(cx - span, yy, span * 2 + 1, 1, c);
        } else {
            gfx::fill_rect(cx - span, yy, 3, 1, c);
            gfx::fill_rect(cx + span - 2, yy, 3, 1, c);
        }
    }
    gfx::fill_rect(cx - 1, cy - r, 3, r + 1, c);
}

/// Close glyph (x) for title bars.
pub fn close_button(x: i32, y: i32, s: i32, color: u32, hover: bool) {
    if hover {
        gfx::fill_round(x, y, s, s, 5, p(0xc44a44));
    }
    let c = p(if hover { 0xffffff } else { color });
    let inset = s / 4;
    for i in 0..(s - inset * 2) {
        gfx::fill_rect(x + inset + i, y + inset + i, 2, 2, c);
        gfx::fill_rect(x + s - inset - 2 - i, y + inset + i, 2, 2, c);
    }
}

/// Minimize glyph for symmetry in the title bar.
pub fn minimize_button(x: i32, y: i32, s: i32, color: u32, hover: bool) {
    if hover {
        gfx::fill_round(x, y, s, s, 5, p(0x2c3546));
    }
    gfx::fill_rect(x + s / 4, y + s / 2 + 1, s / 2, 2, p(color));
}

/// Maximize glyph: a hollow square with a slightly brighter top edge.
pub fn maximize_button(x: i32, y: i32, s: i32, color: u32, hover: bool) {
    if hover {
        gfx::fill_round(x, y, s, s, 5, p(0x2c3546));
    }
    let c = p(color);
    let inset = s / 4;
    let side = s - inset * 2;
    gfx::fill_rect(x + inset, y + inset, side, 2, c);
    gfx::fill_rect(x + inset, y + inset + side - 2, side, 2, c);
    gfx::fill_rect(x + inset, y + inset, 2, side, c);
    gfx::fill_rect(x + inset + side - 2, y + inset, 2, side, c);
}

/// Restore glyph: two offset squares (the back one partly hidden).
pub fn restore_button(x: i32, y: i32, s: i32, color: u32, hover: bool) {
    if hover {
        gfx::fill_round(x, y, s, s, 5, p(0x2c3546));
    }
    let c = p(color);
    let inset = s / 4;
    let side = s - inset * 2 - 2;
    // back square
    gfx::fill_rect(x + inset + 3, y + inset - 1, side, 2, c);
    gfx::fill_rect(x + inset + 3 + side - 2, y + inset - 1, 2, side, c);
    // front square
    gfx::fill_rect(x + inset - 1, y + inset + 3, side, 2, c);
    gfx::fill_rect(x + inset - 1, y + inset + 3 + side - 2, side, 2, c);
    gfx::fill_rect(x + inset - 1, y + inset + 3, 2, side, c);
    gfx::fill_rect(x + inset - 1 + side - 2, y + inset + 3, 2, side, c);
}

/// Nine-dot application launcher glyph.
pub fn icon_apps(x: i32, y: i32, s: i32, color: u32) {
    let c = p(color);
    let dot = (s / 5).max(2);
    let gap = (s - dot * 3) / 2;
    for row in 0..3 {
        for col in 0..3 {
            let dx = x + col * (dot + gap);
            let dy = y + row * (dot + gap);
            gfx::fill_round(dx, dy, dot, dot, 1, c);
        }
    }
}

/// Minimize-all glyph: two stacked title bars.
pub fn icon_minimize_all(x: i32, y: i32, s: i32, color: u32) {
    let c = p(color);
    gfx::fill_rect(x + 1, y + 2, s - 4, 2, c);
    gfx::fill_rect(x + 1, y + 2, 2, s - 5, c);
    gfx::fill_rect(x + s - 5, y + 2, 2, s - 5, c);
    gfx::fill_rect(x + 1, y + s - 5, s - 4, 2, c);
    gfx::fill_rect(x + 4, y + s - 8, s - 7, 2, c);
    gfx::fill_rect(x + 4, y + s - 8, 2, 3, c);
    gfx::fill_rect(x + s - 5, y + s - 8, 2, 3, c);
}

pub fn chevron_down(cx: i32, cy: i32, color: u32, size: i32) {
    for i in 0..size {
        gfx::fill_rect(cx - i, cy + i, 1, 1, p(color));
        gfx::fill_rect(cx + i, cy + i, 1, 1, p(color));
    }
}
