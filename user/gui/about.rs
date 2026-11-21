// About window content.

use crate::gfx;
use crate::theme;
use crate::util::{self, Buf};

pub fn draw(x: i32, y: i32, w: i32, h: i32) {
    gfx::fill_rect(x, y, w, h, gfx::pack(theme::WINDOW_BG));

    let pad = 22;
    // brand mark
    crate::icons::logo(x + pad + 26, y + pad + 26, 26);

    gfx::text(x + pad + 64, y + pad + 8, b"FerrumOS", gfx::pack(theme::INK), 2);
    gfx::text(x + pad + 64, y + pad + 40, b"version 0.1  -  x86_64", gfx::pack(theme::INK_MUTED), 1);
    gfx::text(x + pad, y + pad + 70, b"a from-scratch monolithic Rust operating system", gfx::pack(theme::INK_FAINT), 1);

    gfx::hline(x + pad, y + pad + 92, w - pad * 2, gfx::pack(0x262d3b));

    let bullets: [&[u8]; 7] = [
        b"Monolithic Rust kernel, no libc, no dependencies",
        b"Preemptive scheduler, paging, heap, VFS + initrd",
        b"PS/2 keyboard + mouse, 32bpp linear framebuffer",
        b"User space: freestanding ELF, int 0x80 syscalls",
        b"Pipes, spawn, wait, brk, mmap, RTC, ACPI poweroff",
        b"Software-rendered desktop, zero heap allocation",
        b"Windows, taskbar, workspaces, four bundled applications",
    ];
    let mut by = y + pad + 104;
    for b in bullets {
        gfx::circle(x + pad + 4, by + 7, 3, gfx::pack(theme::ACCENT));
        gfx::text_clip(x + pad + 16, by, b, gfx::pack(theme::INK_MUTED), w - pad * 2 - 16, 1);
        by += 22;
    }

    let fy = y + h - 44;
    gfx::hline(x + pad, fy - 8, w - pad * 2, gfx::pack(0x262d3b));
    let mut foot = Buf::<200>::new();
    foot.push_str("Apps  -  Ctrl+Q/Esc close  -  Tab focus  -  grip resize");
    gfx::text_clip(x + pad, fy, foot.as_bytes(), gfx::pack(theme::INK_FAINT), w - pad * 2, 1);

    // uptime corner accent
    let up = util::uptime_str(crate::uptime());
    let mut ub = Buf::<32>::new();
    ub.push_str("up ");
    ub.push_str(up.as_str());
    let tw = gfx::text_len(ub.as_bytes(), 1);
    gfx::text(x + w - pad - tw, y + pad + 42, ub.as_bytes(), gfx::pack(theme::INK_DIM), 1);
}
