//! Small native software widgets used by the Ferrum Nocturne shell.
//!
//! These are functions over `Canvas`, not a retained widget tree.  They own
//! the rounded/shadowed shape language so the panel, dock, launcher and
//! windows stay visually consistent.  All drawing is clipped and bounded by
//! `Canvas`; no widget can write outside its layer.

#![allow(dead_code)]

use crate::theme::{color, radius, space};
use crate::ui::{with_alpha, Canvas, Color, Rect};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Clock,
    Terminal,
    Info,
    Monitor,
    Keyboard,
    Browser,
    Settings,
}

/// Blend `fg` over `bg` by `t`/255 (0 = bg, 255 = fg), opaque result.
fn mix_rgb(bg: Color, fg: Color, t: u32) -> Color {
    let t = t.min(255);
    let m = |sa: Color, sb: Color| ((sa * (255 - t) + sb * t) / 255) & 0xff;
    (m((bg >> 16) & 0xff, (fg >> 16) & 0xff) << 16)
        | (m((bg >> 8) & 0xff, (fg >> 8) & 0xff) << 8)
        | m(bg & 0xff, fg & 0xff)
}

/// Stacked transparent rounded rectangles, painted before an opaque body.
/// Only meaningful on ARGB layers (panel/dock/menu/windows).
pub fn shadow(c: &mut Canvas, r: Rect, rad: i32) {
    // Outer, faint layers first; each later layer is smaller and darker, so
    // the ring fades outwards without any alpha-blended edge maths.
    for i in 0..5 {
        let spread = 7 - i;
        let alpha = 14 + i as u32 * 10;
        let rr = Rect::new(
            r.x - spread,
            r.y - spread + 2,
            r.w + spread * 2,
            r.h + spread * 2,
        );
        c.round_rect(rr, rad + spread, with_alpha(color::SHADOW, alpha as u8));
    }
}

/// Rounded floating body with a 1px border and drop shadow.
pub fn floating(c: &mut Canvas, r: Rect, rad: i32, fill: Color, border: Color) {
    shadow(c, r, rad);
    c.round_rect(r, rad, border);
    c.round_rect(r.inset(1), (rad - 1).max(0), fill);
}

/// A compact elevated chip (status area, taskbar entry, keycap).
pub fn chip(c: &mut Canvas, r: Rect, fill: Color, border: Color) {
    c.round_rect(r, radius::SM, fill);
    if border != 0 {
        c.stroke(r, border, 1);
    }
}

/// Horizontal memory/load meter.  `pct` is clamped to 0..=100.
pub fn meter(c: &mut Canvas, r: Rect, pct: u32, fill: Color, track: Color) {
    c.round_rect(r, r.h / 2, track);
    let inner = Rect::new(r.x + 2, r.y + 2, r.w - 4, r.h - 4);
    let w = (inner.w * pct.min(100) as i32) / 100;
    if w > 0 {
        c.round_rect(
            Rect::new(inner.x, inner.y, w, inner.h),
            (inner.h / 2).max(1),
            fill,
        );
    }
}

/// Draw a simple 2D application glyph centred on `(cx, cy)`.
pub fn icon(c: &mut Canvas, cx: i32, cy: i32, size: i32, icon: Icon, ink: Color) {
    let s = size.max(12);
    match icon {
        Icon::Clock => {
            let rad = s / 2;
            c.ring(cx, cy, rad, 2, ink);
            c.line(cx, cy, cx, cy - rad + 4, ink);
            c.line(cx, cy, cx + rad - 5, cy + 2, ink);
            c.circle(cx, cy, 2, ink);
            // 12/3/6/9 hour ticks.
            for (dx, dy) in [(0, -rad - 2), (rad + 2, 0), (0, rad + 2), (-rad - 2, 0)] {
                c.fill(Rect::new(cx + dx - 1, cy + dy - 1, 2, 2), ink);
            }
        }
        Icon::Terminal => {
            let box_r = Rect::new(cx - s / 2, cy - s / 2, s, s);
            c.round_rect(box_r, 4, mix_rgb(color::SURFACE2, ink, 40));
            c.stroke(box_r, mix_rgb(color::SURFACE2, ink, 150), 1);
            c.text(cx - s / 2 + 5, cy - 8, ">", ink, 1);
            c.text(cx - s / 2 + 5, cy + 2, "_", ink, 1);
        }
        Icon::Info => {
            c.ring(cx, cy, s / 2, 2, ink);
            c.circle(cx, cy - s / 4, 2, ink);
            c.fill(Rect::new(cx - 1, cy - 1, 3, s / 2 - 1), ink);
        }
        Icon::Monitor => {
            let base = cy + s / 2 - 2;
            let bars = [(cx - s / 3, 8), (cx, 14), (cx + s / 3, 20)];
            for (x, h) in bars {
                c.round_rect(Rect::new(x - 3, base - h, 6, h), 2, ink);
            }
            c.fill(Rect::new(cx - s / 2, base + 3, s, 2), ink);
        }
        Icon::Keyboard => {
            let kw = 6;
            let kh = 5;
            for row in 0..3 {
                for col in 0..4 {
                    let x = cx - (4 * (kw + 2) - 2) / 2 + col * (kw + 2);
                    let y = cy - 14 + row * (kh + 3);
                    c.round_rect(Rect::new(x, y, kw, kh), 1, ink);
                }
            }
            c.round_rect(Rect::new(cx - 14, cy + 12, 28, 4), 2, ink);
        }
        Icon::Browser => {
            // A globe in a rounded window frame.
            let w = s + 4;
            let h = (s * 3) / 4;
            let r = Rect::new(cx - w / 2, cy - h / 2 - 2, w, h);
            c.round_rect(r, 4, ink);
            c.round_rect(r.inset(2), 3, 0);
            c.line(r.x + 2, r.y + 5, r.right() - 3, r.y + 5, ink);
            let gy = r.y + h / 2 + 2;
            let gr = (h / 3).max(4);
            c.circle(cx, gy, gr, ink);
            c.line(cx, gy - gr, cx, gy + gr, ink);
            c.line(cx - gr, gy, cx + gr, gy, ink);
        }
        Icon::Settings => {
            // Three horizontal sliders: a settings glyph with no font or
            // icon asset dependency.
            let half = (s / 2).max(8);
            for (i, knob) in [-1i32, 1, -1].iter().enumerate() {
                let y = cy - half + 2 + i as i32 * (half * 2 / 3).max(6);
                c.fill(Rect::new(cx - half, y, half * 2, 2), ink);
                c.circle(cx + knob * (half / 2), y + 1, 4, ink);
            }
        }
    }
}

/// Bottom-dock tile: icon above a short label, with an active underline.
pub fn dock_tile(
    c: &mut Canvas,
    r: Rect,
    glyph: Icon,
    label: &str,
    accent: Color,
    active: bool,
) {
    let bg = if active { color::SURFACE2 } else { color::SURFACE1 };
    c.round_rect(r, radius::MD, bg);
    if active {
        c.round_rect(r, radius::MD, accent);
        c.round_rect(r.inset(1), radius::MD - 1, bg);
        c.fill(Rect::new(r.x + 10, r.bottom() - 4, r.w - 20, 2), accent);
    }
    icon(c, r.x + r.w / 2, r.y + 20, 26, glyph, accent);
    c.text_centered(
        r.x + r.w / 2,
        r.y + 34,
        label,
        if active { color::TEXT } else { color::SUBTEXT },
        1,
    );
}

/// Launcher-grid tile: large glyph, app name and keybind hint.
pub fn menu_tile(
    c: &mut Canvas,
    r: Rect,
    glyph: Icon,
    title: &str,
    hint: &str,
    accent: Color,
) {
    c.round_rect(r, radius::MD, color::MENU_ITEM);
    c.round_rect(
        Rect::new(r.x, r.y, 3, r.h),
        radius::SM,
        accent,
    );
    let badge = Rect::new(r.x + 14, r.y + 18, 38, 38);
    c.round_rect(badge, 10, color::SURFACE2);
    icon(c, badge.x + badge.w / 2, badge.y + badge.h / 2, 24, glyph, accent);
    c.text_clipped(r.x + 62, r.y + 17, title, r.w - 70, color::TEXT, 1);
    c.text_clipped(r.x + 62, r.y + 37, hint, r.w - 70, color::MUTED, 1);
    c.text_tracked(r.x + 62, r.y + 60, "OPEN", color::FAINT, 1, 1);
}

/// A keycap: rounded light-on-dark chip with a centred label.
pub fn keycap(c: &mut Canvas, r: Rect, label: &str) {
    c.round_rect(r, radius::SM, color::SURFACE2);
    c.stroke(r, color::OVERLAY, 1);
    let tw = Canvas::text_width(label, 1);
    c.text(r.x + (r.w - tw) / 2, r.y + (r.h - 16) / 2, label, color::TEXT, 1);
}

/// One settings/monitor row: label on the left, value on the right.
pub fn row(c: &mut Canvas, x: i32, y: i32, w: i32, label: &str, value: &str, value_ink: Color) {
    c.text_clipped(x, y, label, w / 2 - 6, color::MUTED, 1);
    let vw = Canvas::text_width(value, 1);
    c.text_clipped(x + w - vw, y, value, w / 2, value_ink, 1);
}

/// Thin rounded separator.
pub fn separator(c: &mut Canvas, x: i32, y: i32, w: i32) {
    c.fill(Rect::new(x, y, w, 1), color::BORDER_SOFT);
}

pub fn status_dot(c: &mut Canvas, x: i32, y: i32, col: Color) {
    c.circle(x, y, 3, col);
}

/// A workspace pill.  `active` uses the accent fill; inactive pills use the
/// elevated surface and show a dot when the workspace holds windows.
pub fn workspace_pill(c: &mut Canvas, r: Rect, number: u32, active: bool, occupied: bool) {
    if active {
        c.round_rect(r, radius::SM + 1, crate::theme::accent());
        let label = alloc::format!("{}", number);
        let tw = Canvas::text_width(&label, 1);
        c.text(
            r.x + (r.w - tw) / 2,
            r.y + (r.h - 16) / 2,
            &label,
            color::BASE,
            1,
        );
    } else {
        c.round_rect(r, radius::SM + 1, color::SURFACE1);
        let label = alloc::format!("{}", number);
        let tw = Canvas::text_width(&label, 1);
        c.text(
            r.x + (r.w - tw) / 2,
            r.y + (r.h - 16) / 2,
            &label,
            color::SUBTEXT,
            1,
        );
        if occupied {
            c.circle(r.x + r.w / 2, r.bottom() - 3, 2, color::LAVENDER);
        }
    }
}

/// A soft accent glow used by the wallpaper.  `radius` is in pixels; alpha
/// falls off quadratically with no floating point.
pub fn glow(c: &mut Canvas, cx: i32, cy: i32, radius: i32, col: Color, strength: u32) {
    let r2 = (radius as i64) * (radius as i64);
    let x0 = (cx - radius).max(c.clip().x);
    let x1 = (cx + radius).min(c.clip().right());
    let y0 = (cy - radius).max(c.clip().y);
    let y1 = (cy + radius).min(c.clip().bottom());
    for y in y0..y1 {
        for x in x0..x1 {
            let dx = (x - cx) as i64;
            let dy = (y - cy) as i64;
            let d2 = dx * dx + dy * dy;
            if d2 > r2 {
                continue;
            }
            let fall = ((r2 - d2) * 255 / r2) as u32;
            let a = fall * strength / 255;
            let cur = c.get(x, y);
            let mix = |s: u32, d: u32| (s * a + d * (255 - a)) / 255;
            let out = (mix((col >> 16) & 0xff, (cur >> 16) & 0xff) << 16)
                | (mix((col >> 8) & 0xff, (cur >> 8) & 0xff) << 8)
                | mix(col & 0xff, cur & 0xff);
            c.put(x, y, out);
        }
    }
}

/// Small horizontal group of dots used as a decorative launcher glyph.
pub fn launcher_glyph(c: &mut Canvas, x: i32, y: i32, ink: Color) {
    for row in 0..3 {
        for col in 0..3 {
            c.fill(Rect::new(x + col * 6, y + row * 6, 4, 4), ink);
        }
    }
}

/// Left text alignment within a rect with vertical centring (8x16 face).
pub fn text_mid_left(c: &mut Canvas, x: i32, r: Rect, s: &str, ink: Color) -> i32 {
    c.text(x, r.y + (r.h - 16) / 2, s, ink, 1)
}

pub fn centered_in(c: &mut Canvas, r: Rect, s: &str, ink: Color) {
    c.text_centered(r.x + r.w / 2, r.y + (r.h - 16) / 2, s, ink, 1);
}

pub const _SPACE: i32 = space::MD;
