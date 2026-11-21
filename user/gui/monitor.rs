// Monitor application: live memory, uptime, CPU and task information.

use crate::gfx;
use crate::theme;
use crate::util::{self, Buf};
use crate::{PsEntry, SysInfo};

pub struct Monitor {
    info: SysInfo,
    ps: [PsEntry; 32],
    nps: usize,
    last_refresh: u64,
    have: bool,
    pub dirty: bool,
}

impl Monitor {
    pub const fn new() -> Self {
        Monitor {
            info: SysInfo::zeroed(),
            ps: [PsEntry::zeroed(); 32],
            nps: 0,
            last_refresh: 0,
            have: false,
            dirty: false,
        }
    }

    pub fn refresh(&mut self) {
        let now = crate::uptime();
        if self.have && now.saturating_sub(self.last_refresh) < 400 {
            return;
        }
        self.last_refresh = now;
        let _ = crate::info(&mut self.info);
        let n = crate::ps(&mut self.ps);
        self.nps = if n < 0 { 0 } else { (n as usize).min(self.ps.len()) };
        self.have = true;
        self.dirty = true;
    }

    pub fn draw(&mut self, x: i32, y: i32, w: i32, h: i32) {
        self.refresh();
        gfx::fill_rect(x, y, w, h, gfx::pack(theme::WINDOW_BG));

        let pad = 14;
        let mut cy = y + pad;

        // --- memory card ---------------------------------------------------
        let card_h = 106;
        card(x, cy, w, card_h);
        gfx::text(x + pad, cy + 10, b"MEMORY", gfx::pack(theme::ACCENT), 1);
        let used = self.info.used_mem;
        let total = self.info.total_mem.max(1);
        let pct = (used * 100 / total).min(100);

        let mut b = Buf::<48>::new();
        let us = util::size_str(used);
        let ts = util::size_str(total);
        b.push_str(us.as_str());
        b.push_str(" / ");
        b.push_str(ts.as_str());
        gfx::text(x + w - pad - gfx::text_len(b.as_bytes(), 1), cy + 10, b.as_bytes(), gfx::pack(theme::INK), 1);

        // bar
        let bx = x + pad;
        let bw = w - pad * 2;
        let by = cy + 34;
        gfx::fill_round(bx, by, bw, 18, 9, gfx::pack(0x232a37));
        let fill_w = (bw as i64 * used as i64 / total as i64) as i32;
        if fill_w > 2 {
            let c0 = gfx::pack(0x3f7f5c);
            let c1 = gfx::pack(theme::ACCENT);
            gfx::fill_round(bx, by, fill_w.max(6), 18, 9, c0);
            let steps = (fill_w - 6).max(1);
            for i in 0..steps {
                let t = (i * 255 / steps) as u32;
                gfx::fill_rect(bx + 3 + i, by + 1, 1, 16, gfx::mix(0x3f7f5c, 0xe8a33d, t));
            }
            gfx::fill_round(bx, by, 18, 18, 9, c0);
            let _ = c1;
        }
        // percent text on the bar
        let mut pb = Buf::<16>::new();
        pb.u64(pct);
        pb.push(b'%');
        gfx::text(bx + 10, by + 1, pb.as_bytes(), gfx::pack(0x0b0e14), 1);

        let mut free = Buf::<64>::new();
        let fs = util::size_str(self.info.free_mem);
        free.push_str("free ");
        free.push_str(fs.as_str());
        gfx::text(x + pad, cy + 60, free.as_bytes(), gfx::pack(theme::INK_MUTED), 1);
        let mut usedb = Buf::<64>::new();
        usedb.push_str("used ");
        usedb.push_str(us.as_str());
        gfx::text(x + pad, cy + 78, usedb.as_bytes(), gfx::pack(theme::INK_FAINT), 1);
        cy += card_h + 12;

        // --- stat grid -----------------------------------------------------
        let grid_h = 82;
        card(x, cy, w, grid_h);
        let cells: [(Buf<24>, Buf<32>); 4] = [
            (label("UPTIME"), uptime_val(self.info.uptime_ms)),
            (label("TASKS"), u32_val(self.info.tasks)),
            (label("CPUS"), u32_val(self.info.cpu_count)),
            (label("TSC"), tsc_val(self.info.tsc_hz)),
        ];
        let col_w = (w - pad * 2) / 2;
        for i in 0..4 {
            let cx = x + pad + (i as i32 % 2) * col_w;
            let cyy = cy + 10 + (i as i32 / 2) * 34;
            gfx::text(cx, cyy, cells[i].0.as_bytes(), gfx::pack(theme::INK_FAINT), 1);
            gfx::text(cx, cyy + 14, cells[i].1.as_bytes(), gfx::pack(theme::INK), 1);
        }
        cy += grid_h + 12;

        // --- framebuffer ---------------------------------------------------
        let fb_h = 30;
        let mut fb = Buf::<72>::new();
        fb.push_str("framebuffer ");
        fb.u64(self.info.fb_width as u64);
        fb.push(b'x');
        fb.u64(self.info.fb_height as u64);
        fb.push_str("  ");
        fb.u64(self.info.fb_bpp as u64);
        fb.push_str("bpp  pitch ");
        fb.u64(self.info.fb_pitch as u64);
        gfx::text(x + pad, cy, fb.as_bytes(), gfx::pack(theme::INK_FAINT), 1);
        cy += fb_h - 6;

        // --- processes -----------------------------------------------------
        let list_top = cy + 6;
        let avail = y + h - list_top - 10;
        let rows = (avail / 20).max(1) as usize;
        gfx::text(x + pad, list_top, b"PROCESSES", gfx::pack(theme::ACCENT), 1);
        gfx::hline(x + pad, list_top + 18, w - pad * 2, gfx::pack(0x262d3b));
        let hy = list_top + 22;
        gfx::text(x + pad, hy, b"PID", gfx::pack(theme::INK_FAINT), 1);
        gfx::text(x + pad + 44, hy, b"STATE", gfx::pack(theme::INK_FAINT), 1);
        gfx::text(x + pad + 132, hy, b"CPU", gfx::pack(theme::INK_FAINT), 1);
        gfx::text(x + pad + 188, hy, b"NAME", gfx::pack(theme::INK_FAINT), 1);
        let mut y0 = hy + 20;
        for p in self.ps.iter().take(self.nps).take(rows) {
            let dot = match p.state {
                2 => theme::GREEN,
                4 => theme::BLUE,
                5 => theme::RED,
                _ => theme::INK_FAINT,
            };
            let mut pid = Buf::<8>::new();
            pid.u64(p.pid as u64);
            gfx::text(x + pad, y0, pid.as_bytes(), gfx::pack(theme::INK), 1);
            gfx::circle(x + pad + 48, y0 + 7, 4, gfx::pack(dot));
            let state: &[u8] = match p.state {
                1 => b"ready",
                2 => b"run",
                3 => b"block",
                4 => b"sleep",
                5 => b"zombie",
                _ => b"?",
            };
            gfx::text(x + pad + 58, y0, state, gfx::pack(theme::INK_MUTED), 1);
            let mut cpu = Buf::<16>::new();
            cpu.u64(p.cpu_ticks);
            gfx::text(x + pad + 132, y0, cpu.as_bytes(), gfx::pack(theme::INK_FAINT), 1);
            let name = p.name_bytes();
            let name = if name.is_empty() { b"?" as &[u8] } else { name };
            gfx::text_clip(x + pad + 188, y0, name, gfx::pack(theme::INK_MUTED), w - pad * 2 - 188, 1);
            y0 += 20;
        }
        if self.nps == 0 {
            gfx::text(x + pad, y0, b"no tasks", gfx::pack(theme::INK_FAINT), 1);
        }
        self.dirty = false;
    }

    pub fn click(&mut self, _lx: i32, _ly: i32) {}
}

fn card(x: i32, y: i32, w: i32, h: i32) {
    gfx::fill_round(x + 10, y, w - 20, h, 10, gfx::pack(0x161b26));
    gfx::fill_round(x + 10, y, w - 20, 1, 1, gfx::pack(0x232a38));
}

fn label(s: &str) -> Buf<24> {
    let mut b = Buf::new();
    b.push_str(s);
    b
}

fn u32_val(v: u32) -> Buf<32> {
    let mut b = Buf::new();
    b.u64(v as u64);
    b
}

fn uptime_val(ms: u64) -> Buf<32> {
    let u = util::uptime_str(ms);
    let mut b = Buf::new();
    b.push_str(u.as_str());
    b
}

fn tsc_val(hz: u64) -> Buf<32> {
    let mut b = Buf::new();
    let x10 = hz / 100_000_000;
    b.u64(x10 / 10);
    b.push(b'.');
    b.u64(x10 % 10);
    b.push_str(" GHz");
    b
}
