// Window manager + desktop shell.
//
// A small but complete desktop environment drawn entirely in software:
//   * top bar: brand, workspace switcher, focus indicator, RAM/uptime/clock
//   * taskbar: application launcher, live window list, exit button
//   * windows: drag, resize, minimize, maximize/restore, close, click-to-focus
//   * launcher menu and desktop context menu
//   * layered wallpaper and subtle window shadows
//
// Everything is fixed-size state; there is no allocator.  Frames are painted
// into an mmap'd backbuffer and blitted once, and the shell only redraws when
// something actually changed.

use crate::filesapp::Files;
use crate::gfx;
use crate::icons;
use crate::monitor::Monitor;
use crate::terminal::{Action, Term};
use crate::theme;
use crate::util::{self, Buf};
use crate::{InputEvent, SysInfo};

pub const MAX_WIN: usize = 4;
pub const APP_TERM: u8 = 0;
pub const APP_FILES: u8 = 1;
pub const APP_MON: u8 = 2;
pub const APP_ABOUT: u8 = 3;

pub const WS_N: usize = 3;

const MIN_W: i32 = 280;
const MIN_H: i32 = 180;
const CHROME_S: i32 = 20;
const CHROME_GAP: i32 = 3;
const CHROME_RIGHT: i32 = 6;
const GRIP: i32 = 16;

const MENU_W: i32 = 196;
const MENU_HEADER: i32 = 26;
const MENU_ITEM_H: i32 = 34;
const MENU_PAD_B: i32 = 8;

const MENU_NONE: u8 = 0;
const MENU_LAUNCH: u8 = 1;
const MENU_DESKTOP: u8 = 2;

#[derive(Clone, Copy)]
struct Win {
    used: bool,
    app: u8,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    ws: u8,
    minimized: bool,
    maximized: bool,
    // geometry saved when the window was maximized
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
}

const WIN_NONE: Win = Win {
    used: false,
    app: 0,
    x: 0,
    y: 0,
    w: 0,
    h: 0,
    ws: 0,
    minimized: false,
    maximized: false,
    rx: 0,
    ry: 0,
    rw: 0,
    rh: 0,
};

pub struct Desktop {
    wins: [Win; MAX_WIN],
    order: [u8; MAX_WIN],
    norder: usize,
    pub term: Term,
    pub files: Files,
    pub mon: Monitor,

    cx: i32,
    cy: i32,
    prev_buttons: u8,

    dragging: i32,
    drag_active: bool,
    drag_anchor_x: i32,
    drag_anchor_y: i32,
    drag_dx: i32,
    drag_dy: i32,

    resizing: i32,
    resize_mode: u8,
    resize_active: bool,
    resize_anchor_x: i32,
    resize_anchor_y: i32,
    resize_start_w: i32,
    resize_start_h: i32,

    menu: u8,
    menu_x: i32,
    menu_y: i32,

    cur_ws: u8,
    dirty: bool,
    pub quit: bool,
    clock: [u8; 19],
    date: [u8; 10],
    clock_ms: u64,
    last_time_poll: u64,
    blink_on: bool,
    blink_ms: u64,
    sys: SysInfo,
    sys_ms: u64,
    started: bool,
}

impl Desktop {
    pub const fn new() -> Self {
        Desktop {
            wins: [WIN_NONE; MAX_WIN],
            order: [0; MAX_WIN],
            norder: 0,
            term: Term::new(),
            files: Files::new(),
            mon: Monitor::new(),
            cx: 0,
            cy: 0,
            prev_buttons: 0,
            dragging: -1,
            drag_active: false,
            drag_anchor_x: 0,
            drag_anchor_y: 0,
            drag_dx: 0,
            drag_dy: 0,
            resizing: -1,
            resize_mode: 0,
            resize_active: false,
            resize_anchor_x: 0,
            resize_anchor_y: 0,
            resize_start_w: 0,
            resize_start_h: 0,
            menu: MENU_NONE,
            menu_x: 0,
            menu_y: 0,
            cur_ws: 0,
            dirty: true,
            quit: false,
            clock: [b'0'; 19],
            date: *b"0000-00-00",
            clock_ms: 0,
            last_time_poll: 0,
            blink_on: true,
            blink_ms: 0,
            sys: SysInfo::zeroed(),
            sys_ms: 0,
            started: false,
        }
    }

    pub fn start(&mut self) {
        let sw = gfx::width();
        let sh = gfx::height();
        self.cx = sw / 2;
        self.cy = sh / 2;

        // terminal on the left, files on the right, never overlapping
        let (tx, ty, tw, th) = initial_term_rect(sw, sh);
        self.place(APP_TERM, tx, ty, tw, th);
        let (fx, fy, fw, fh) = initial_files_rect(sw, sh);
        self.place(APP_FILES, fx, fy, fw, fh);

        // wrap the boot banner at the terminal's real content width
        self.term.set_cols(tw - 2);
        self.term.boot();
        self.files.boot();

        self.focus(APP_FILES);
        self.focus(APP_TERM);

        // preload the first clock value so the top bar is correct on frame 1
        self.poll_time(true);
        self.poll_sys(true);
        self.dirty = true;
        self.started = true;
    }

    // -----------------------------------------------------------------------
    // public geometry (also reported to the test harness over serial)
    // -----------------------------------------------------------------------

    /// Geometry of the terminal window at startup.
    pub fn term_rect(&self) -> (i32, i32, i32, i32) {
        self.win_rect(APP_TERM)
    }

    /// Geometry of the Files window at startup.
    pub fn files_rect(&self) -> (i32, i32, i32, i32) {
        self.win_rect(APP_FILES)
    }

    fn win_rect(&self, app: u8) -> (i32, i32, i32, i32) {
        let idx = self.find(app);
        if idx >= 0 {
            let w = self.wins[idx as usize];
            (w.x, w.y, w.w, w.h)
        } else {
            (0, 0, 0, 0)
        }
    }

    /// Content rect (client area) of the terminal window.
    pub fn term_content_rect(&self) -> (i32, i32, i32, i32) {
        let (x, y, w, h) = self.term_rect();
        (x + 1, y + theme::TITLE_H + 1, w - 2, h - theme::TITLE_H - 2)
    }

    /// Current number of open windows on the active workspace.
    pub fn window_count(&self) -> usize {
        self.count_ws(self.cur_ws)
    }

    // -----------------------------------------------------------------------
    // window bookkeeping
    // -----------------------------------------------------------------------

    fn find(&self, app: u8) -> i32 {
        for i in 0..MAX_WIN {
            if self.wins[i].used && self.wins[i].app == app {
                return i as i32;
            }
        }
        -1
    }

    fn count_ws(&self, ws: u8) -> usize {
        let mut n = 0;
        for i in 0..MAX_WIN {
            if self.wins[i].used && self.wins[i].ws == ws {
                n += 1;
            }
        }
        n
    }

    fn ws_has_windows(&self, ws: u8) -> bool {
        self.count_ws(ws) > 0
    }

    /// Nth open window on the active workspace, in stable slot order.  Used by
    /// the taskbar so entries do not jump around when focus changes.
    fn visible_nth(&self, n: usize) -> i32 {
        let mut seen = 0;
        for i in 0..MAX_WIN {
            let w = self.wins[i];
            if w.used && w.ws == self.cur_ws {
                if seen == n {
                    return i as i32;
                }
                seen += 1;
            }
        }
        -1
    }

    fn place(&mut self, app: u8, x: i32, y: i32, w: i32, h: i32) -> i32 {
        let mut slot = MAX_WIN;
        for i in 0..MAX_WIN {
            if !self.wins[i].used {
                slot = i;
                break;
            }
        }
        if slot == MAX_WIN {
            return -1;
        }
        let sw = gfx::width();
        let tby = taskbar_rect().1;
        let ww = w.clamp(MIN_W, (sw - 12).max(MIN_W));
        let hh = h.clamp(MIN_H, (tby - theme::TOPBAR_H - 12).max(MIN_H));
        let xx = x.clamp(6, (sw - ww - 6).max(6));
        let yy = y.clamp(theme::TOPBAR_H + 6, (tby - hh - 6).max(theme::TOPBAR_H + 6));
        self.wins[slot] = Win {
            used: true,
            app,
            x: xx,
            y: yy,
            w: ww,
            h: hh,
            ws: self.cur_ws,
            minimized: false,
            maximized: false,
            rx: xx,
            ry: yy,
            rw: ww,
            rh: hh,
        };
        if self.norder < MAX_WIN {
            self.order[self.norder] = slot as u8;
            self.norder += 1;
        }
        self.dirty = true;
        slot as i32
    }

    fn raise(&mut self, idx: usize) {
        let mut pos = None;
        for i in 0..self.norder {
            if self.order[i] as usize == idx {
                pos = Some(i);
                break;
            }
        }
        if let Some(p) = pos {
            if p + 1 == self.norder {
                return;
            }
            for i in p..self.norder - 1 {
                self.order[i] = self.order[i + 1];
            }
            self.order[self.norder - 1] = idx as u8;
            self.dirty = true;
        }
    }

    fn focus(&mut self, app: u8) {
        let idx = self.find(app);
        if idx >= 0 {
            self.raise(idx as usize);
        }
    }

    fn focused_win(&self) -> i32 {
        if self.norder == 0 {
            return -1;
        }
        let mut k = self.norder;
        while k > 0 {
            k -= 1;
            let idx = self.order[k] as usize;
            let w = self.wins[idx];
            if w.used && w.ws == self.cur_ws && !w.minimized {
                return idx as i32;
            }
        }
        -1
    }

    fn focused_app(&self) -> i32 {
        let idx = self.focused_win();
        if idx < 0 {
            -1
        } else {
            self.wins[idx as usize].app as i32
        }
    }

    fn close_win(&mut self, idx: usize) {
        if idx >= MAX_WIN || !self.wins[idx].used {
            return;
        }
        self.wins[idx].used = false;
        let mut n = 0;
        for i in 0..self.norder {
            if self.order[i] as usize != idx {
                self.order[n] = self.order[i];
                n += 1;
            }
        }
        self.norder = n;
        if self.dragging == idx as i32 {
            self.dragging = -1;
            self.drag_active = false;
        }
        if self.resizing == idx as i32 {
            self.resizing = -1;
            self.resize_active = false;
        }
        self.announce(b"close", idx);
        self.dirty = true;
    }

    fn minimize_win(&mut self, idx: usize) {
        if idx >= MAX_WIN || !self.wins[idx].used {
            return;
        }
        self.wins[idx].minimized = true;
        if self.dragging == idx as i32 {
            self.dragging = -1;
            self.drag_active = false;
        }
        if self.resizing == idx as i32 {
            self.resizing = -1;
            self.resize_active = false;
        }
        self.announce(b"min", idx);
        self.dirty = true;
    }

    fn minimize_all(&mut self) {
        for i in 0..MAX_WIN {
            if self.wins[i].used && self.wins[i].ws == self.cur_ws {
                self.wins[i].minimized = true;
            }
        }
        self.dragging = -1;
        self.resizing = -1;
        let mut b = Buf::<48>::new();
        b.push_str("[guiwin] minall ws ");
        b.u64(self.cur_ws as u64);
        b.push(b'\n');
        crate::write_all(1, b.as_bytes());
        self.dirty = true;
    }

    fn toggle_max(&mut self, idx: usize) {
        if idx >= MAX_WIN || !self.wins[idx].used {
            return;
        }
        let sw = gfx::width();
        let sh = gfx::height();
        let mut w = self.wins[idx];
        if w.maximized {
            w.x = w.rx;
            w.y = w.ry;
            w.w = w.rw;
            w.h = w.rh;
            w.maximized = false;
        } else {
            w.rx = w.x;
            w.ry = w.y;
            w.rw = w.w;
            w.rh = w.h;
            w.x = 0;
            w.y = theme::TOPBAR_H;
            w.w = sw;
            w.h = sh - theme::TOPBAR_H - theme::TASKBAR_H;
            w.maximized = true;
        }
        self.wins[idx] = w;
        self.dragging = -1;
        self.resizing = -1;
        self.announce(if w.maximized { b"max" } else { b"unmax" }, idx);
        self.dirty = true;
    }

    fn open_app(&mut self, app: u8) {
        let idx = self.find(app);
        if idx >= 0 {
            let mut w = self.wins[idx as usize];
            let was_min = w.minimized;
            w.minimized = false;
            self.wins[idx as usize] = w;
            self.cur_ws = w.ws;
            self.raise(idx as usize);
            self.announce(if was_min { b"unmin" } else { b"focus" }, idx as usize);
            self.dirty = true;
            return;
        }
        let sw = gfx::width();
        let sh = gfx::height();
        let bh = sh - theme::TASKBAR_H;
        let slot = match app {
            APP_TERM => {
                let w = (sw * 56 / 100).clamp(460, 800);
                let h = (bh * 58 / 100).clamp(300, 520);
                self.place(app, (sw - w) / 2 - sw / 16, theme::TOPBAR_H + 28, w, h)
            }
            APP_FILES => {
                let w = (sw * 38 / 100).clamp(340, 560);
                let h = (bh * 50 / 100).clamp(300, 460);
                self.place(app, (sw - w) / 2 + sw / 16, theme::TOPBAR_H + 52, w, h)
            }
            APP_MON => {
                let w = (sw * 44 / 100).clamp(420, 640);
                let h = (bh * 58 / 100).clamp(340, 560);
                self.place(app, (sw - w) / 2, (bh - h) / 2 + theme::TOPBAR_H / 2, w, h)
            }
            APP_ABOUT => {
                let w = 520.min(sw - 80);
                let h = 366.min(sh - 140);
                self.place(app, (sw - w) / 2, (bh - h) / 2, w, h)
            }
            _ => -1,
        };
        if slot >= 0 {
            self.raise(slot as usize);
            self.announce(b"open", slot as usize);
        }
        self.dirty = true;
    }

    fn announce(&self, action: &[u8], idx: usize) {
        if idx >= MAX_WIN {
            return;
        }
        let w = self.wins[idx];
        let mut b = Buf::<144>::new();
        b.push_str("[guiwin] ");
        b.push_bytes(action);
        b.push(b' ');
        b.push_bytes(app_name(w.app));
        b.push_str(" x=");
        b.i64(w.x as i64);
        b.push_str(" y=");
        b.i64(w.y as i64);
        b.push_str(" w=");
        b.i64(w.w as i64);
        b.push_str(" h=");
        b.i64(w.h as i64);
        b.push_str(" ws=");
        b.u64(w.ws as u64);
        b.push_str(" min=");
        b.u64(w.minimized as u64);
        b.push_str(" max=");
        b.u64(w.maximized as u64);
        b.push(b'\n');
        crate::write_all(1, b.as_bytes());
    }

    fn announce_ws(&self) {
        let mut b = Buf::<32>::new();
        b.push_str("[guiwin] ws ");
        b.u64(self.cur_ws as u64);
        b.push(b'\n');
        crate::write_all(1, b.as_bytes());
    }

    // -----------------------------------------------------------------------
    // system state polling
    // -----------------------------------------------------------------------

    fn poll_time(&mut self, force: bool) {
        let now = crate::uptime();
        if !force && now.saturating_sub(self.last_time_poll) < 250 {
            return;
        }
        self.last_time_poll = now;
        let mut buf = [0u8; 64];
        let n = crate::time(&mut buf);
        if n >= 19 {
            let n = n as usize;
            let mut new_clock = [0u8; 19];
            new_clock.copy_from_slice(&buf[..19]);
            if new_clock != self.clock {
                self.clock = new_clock;
                self.dirty = true;
            }
            if n >= 10 {
                let mut d = [0u8; 10];
                d.copy_from_slice(&buf[..10]);
                if d != self.date {
                    self.date = d;
                    self.dirty = true;
                }
            }
        }
        if now.saturating_sub(self.blink_ms) >= 500 {
            self.blink_ms = now;
            self.blink_on = !self.blink_on;
            if self.focused_app() == APP_TERM as i32 {
                self.dirty = true;
            }
        }
        self.clock_ms = now;
    }

    fn poll_sys(&mut self, force: bool) {
        let now = crate::uptime();
        if !force && now.saturating_sub(self.sys_ms) < 900 {
            return;
        }
        self.sys_ms = now;
        let old_used = self.sys.used_mem;
        let old_free = self.sys.free_mem;
        let old_tasks = self.sys.tasks;
        let old_uptime = self.sys.uptime_ms / 10_000;
        if crate::info(&mut self.sys) >= 0 {
            // Only repaint when a value the bar actually shows has changed.
            if self.sys.used_mem != old_used
                || self.sys.free_mem != old_free
                || self.sys.tasks != old_tasks
                || self.sys.uptime_ms / 10_000 != old_uptime
            {
                self.dirty = true;
            }
        }
    }

    pub fn clock_text(&self) -> &[u8] {
        // SYS_TIME returns "YYYY-MM-DD HH:MM:SS\n": the clock starts at 11.
        &self.clock[11..19]
    }

    pub fn date_text(&self) -> &[u8] {
        &self.date[..10]
    }

    // -----------------------------------------------------------------------
    // input
    // -----------------------------------------------------------------------

    pub fn handle(&mut self, ev: &InputEvent) {
        if ev.kind == crate::EV_MOUSE {
            self.mouse_move(ev.dx as i32, ev.dy as i32);
            self.mouse_buttons(ev.buttons);
            self.dirty = true;
        } else if ev.kind == crate::EV_MOUSE_ABS {
            self.mouse_abs(ev.dx as i32, ev.dy as i32);
            self.mouse_buttons(ev.buttons);
            self.dirty = true;
        } else if ev.kind == crate::EV_KEY && ev.pressed != 0 {
            self.key(ev.code, ev.scancode);
        }
    }

    fn mouse_move(&mut self, dx: i32, dy: i32) {
        let sw = gfx::width();
        let sh = gfx::height();
        self.cx = (self.cx + dx).clamp(0, sw - 1);
        // PS/2 dy is positive up; screen y grows down.
        self.cy = (self.cy - dy).clamp(0, sh - 1);
        self.after_move();
    }

    fn mouse_abs(&mut self, x: i32, y: i32) {
        let sw = gfx::width();
        let sh = gfx::height();
        self.cx = x.clamp(0, sw - 1);
        self.cy = y.clamp(0, sh - 1);
        self.after_move();
    }

    fn after_move(&mut self) {
        let sw = gfx::width();
        let tby = taskbar_rect().1;

        if self.dragging >= 0 {
            let idx = self.dragging as usize;
            if self.wins[idx].used {
                if !self.drag_active {
                    let dx = self.cx - self.drag_anchor_x;
                    let dy = self.cy - self.drag_anchor_y;
                    if dx * dx + dy * dy >= 16 {
                        self.drag_active = true;
                    }
                }
                if self.drag_active {
                    let w = self.wins[idx].w;
                    let nx = self.cx - self.drag_dx;
                    let ny = self.cy - self.drag_dy;
                    self.wins[idx].x = nx.clamp(-w + 90, sw - 90);
                    self.wins[idx].y = ny.clamp(theme::TOPBAR_H, tby - 40);
                }
            }
        } else if self.resizing >= 0 {
            let idx = self.resizing as usize;
            if self.wins[idx].used {
                if !self.resize_active {
                    let dx = self.cx - self.resize_anchor_x;
                    let dy = self.cy - self.resize_anchor_y;
                    if dx * dx + dy * dy >= 9 {
                        self.resize_active = true;
                    }
                }
                if self.resize_active {
                    let w = self.wins[idx];
                    let mut nw = w.w;
                    let mut nh = w.h;
                    if self.resize_mode & 1 != 0 {
                        nw = self.resize_start_w + (self.cx - self.resize_anchor_x);
                    }
                    if self.resize_mode & 2 != 0 {
                        nh = self.resize_start_h + (self.cy - self.resize_anchor_y);
                    }
                    let maxw = (sw - w.x).max(MIN_W);
                    let maxh = (tby - w.y - 2).max(MIN_H);
                    self.wins[idx].w = nw.clamp(MIN_W, maxw);
                    self.wins[idx].h = nh.clamp(MIN_H, maxh);
                    self.wins[idx].maximized = false;
                }
            }
        }
    }

    fn mouse_buttons(&mut self, buttons: u8) {
        let left = buttons & 1 != 0;
        // QEMU's PS/2 emulation maps the right button to bit 2.
        let right = buttons & 4 != 0;
        let was_left = self.prev_buttons & 1 != 0;
        let was_right = self.prev_buttons & 4 != 0;

        // Middle-button press is a diagnostic cursor probe.  It travels on the
        // same PS/2 mouse stream as movement, so reporting here proves every
        // earlier relative delta has been applied.  It has no UI effect.
        if buttons & 2 != 0 && self.prev_buttons & 2 == 0 {
            let mut b = Buf::<40>::new();
            b.push_str("[guicursor] x=");
            b.i64(self.cx as i64);
            b.push_str(" y=");
            b.i64(self.cy as i64);
            b.push(b'\n');
            crate::write_all(1, b.as_bytes());
            self.dirty = true;
        }

        if left && !was_left {
            self.press();
        } else if right && !was_right {
            self.right_press();
        }

        if !left && was_left {
            if self.dragging >= 0 {
                let idx = self.dragging as usize;
                if self.drag_active && self.wins[idx].used {
                    self.announce(b"move", idx);
                }
                self.dragging = -1;
                self.drag_active = false;
                self.dirty = true;
            }
            if self.resizing >= 0 {
                let idx = self.resizing as usize;
                if self.resize_active && self.wins[idx].used {
                    self.announce(b"resize", idx);
                }
                self.resizing = -1;
                self.resize_active = false;
                self.dirty = true;
            }
        }
        self.prev_buttons = buttons;
    }

    fn right_press(&mut self) {
        if self.menu != MENU_NONE {
            self.menu = MENU_NONE;
            self.dirty = true;
            return;
        }
        let my = self.cy;
        let tby = taskbar_rect().1;
        if my < theme::TOPBAR_H || my >= tby {
            return;
        }
        if self.window_at(self.cx, self.cy).is_some() {
            return;
        }
        self.open_menu(MENU_DESKTOP, self.cx, self.cy);
    }

    fn press(&mut self) {
        let mx = self.cx;
        let my = self.cy;

        // Menus swallow the first click: either activate an item or dismiss.
        if self.menu != MENU_NONE {
            let kind = self.menu;
            let hit = self.menu_item_at(mx, my);
            self.menu = MENU_NONE;
            self.dirty = true;
            if hit >= 0 {
                self.menu_action(kind, hit as usize);
            }
            return;
        }

        // Top bar: workspace switcher (the whole chip column is clickable).
        if my < theme::TOPBAR_H {
            for i in 0..WS_N {
                let r = workspace_rect(i as i32);
                if mx >= r.0 && mx < r.0 + r.2 {
                    self.switch_ws(i);
                    return;
                }
            }
            return;
        }

        // Taskbar: launcher, window list, exit.  Hit testing uses the full
        // bar height so a click near the screen edge still activates an item.
        let tb = taskbar_rect();
        if my >= tb.1 {
            let lr = launch_rect();
            if mx >= lr.0 && mx < lr.0 + lr.2 {
                let h = menu_height(MENU_LAUNCH);
                let (lx, _, _, _) = launch_rect();
                let x = lx.clamp(6, (gfx::width() - MENU_W - 6).max(6));
                let y = (tb.1 - h - 6).max(theme::TOPBAR_H + 6);
                self.open_menu(MENU_LAUNCH, x, y);
                return;
            }
            let er = exit_rect();
            if mx >= er.0 && mx < er.0 + er.2 {
                self.quit = true;
                return;
            }
            let n = self.count_ws(self.cur_ws);
            for i in 0..n {
                let r = task_item_rect(i as i32);
                if mx >= r.0 && mx < r.0 + r.2 {
                    self.taskbar_activate(i);
                    return;
                }
            }
            return;
        }

        // Windows, topmost first.
        let mut i = self.norder;
        while i > 0 {
            i -= 1;
            let idx = self.order[i] as usize;
            let w = self.wins[idx];
            if !w.used || w.ws != self.cur_ws || w.minimized {
                continue;
            }
            if !rect_contains((w.x, w.y, w.w, w.h), mx, my) {
                continue;
            }
            self.press_window(idx, mx, my);
            return;
        }
    }

    fn press_window(&mut self, idx: usize, mx: i32, my: i32) {
        let w = self.wins[idx];
        let (minr, maxr, closer) = chrome_rects(&w);

        if rect_contains(closer, mx, my) {
            self.raise(idx);
            self.close_win(idx);
            return;
        }
        if rect_contains(maxr, mx, my) {
            self.raise(idx);
            self.toggle_max(idx);
            return;
        }
        if rect_contains(minr, mx, my) {
            self.raise(idx);
            self.minimize_win(idx);
            return;
        }
        self.raise(idx);

        // Title bar drag (maximized windows stay put; restore first).
        if my < w.y + theme::TITLE_H {
            if !w.maximized {
                self.dragging = idx as i32;
                self.drag_active = false;
                self.drag_anchor_x = mx;
                self.drag_anchor_y = my;
                self.drag_dx = mx - w.x;
                self.drag_dy = my - w.y;
            }
            self.dirty = true;
            return;
        }

        // Resize from the bottom-right grip or the right/bottom edges.
        if !w.maximized {
            let right = w.x + w.w;
            let bottom = w.y + w.h;
            let mut mode = 0u8;
            if mx >= right - GRIP && my >= bottom - GRIP {
                mode = 3;
            } else if mx >= right - 5 && my >= w.y + theme::TITLE_H && my < bottom - 5 {
                mode = 1;
            } else if my >= bottom - 5 && mx >= w.x + 5 && mx < right - 5 {
                mode = 2;
            }
            if mode != 0 {
                self.resizing = idx as i32;
                self.resize_mode = mode;
                self.resize_active = false;
                self.resize_anchor_x = mx;
                self.resize_anchor_y = my;
                self.resize_start_w = w.w;
                self.resize_start_h = w.h;
                self.dirty = true;
                return;
            }
        }

        // Content click.
        let cx = mx - w.x - 1;
        let cy = my - w.y - theme::TITLE_H - 2;
        match w.app {
            APP_TERM => {
                let _ = self.term.click(cx, cy, w.w - 2, w.h - theme::TITLE_H - 3);
            }
            APP_FILES => {
                self.files.click(cx, cy, w.w - 2, w.h - theme::TITLE_H - 3);
            }
            APP_MON => self.mon.click(cx, cy),
            APP_ABOUT => {}
            _ => {}
        }
        self.dirty = true;
    }

    fn taskbar_activate(&mut self, n: usize) {
        let idx = self.visible_nth(n);
        if idx < 0 {
            return;
        }
        let was_min = self.wins[idx as usize].minimized;
        self.wins[idx as usize].minimized = false;
        self.raise(idx as usize);
        self.announce(if was_min { b"unmin" } else { b"focus" }, idx as usize);
        self.dirty = true;
    }

    fn window_at(&self, mx: i32, my: i32) -> Option<usize> {
        let mut i = self.norder;
        while i > 0 {
            i -= 1;
            let idx = self.order[i] as usize;
            let w = self.wins[idx];
            if w.used
                && w.ws == self.cur_ws
                && !w.minimized
                && rect_contains((w.x, w.y, w.w, w.h), mx, my)
            {
                return Some(idx);
            }
        }
        None
    }

    fn switch_ws(&mut self, ws: usize) {
        if ws >= WS_N {
            return;
        }
        self.menu = MENU_NONE;
        self.cur_ws = ws as u8;
        self.dragging = -1;
        self.resizing = -1;
        self.announce_ws();
        self.dirty = true;
    }

    // -----------------------------------------------------------------------
    // menus
    // -----------------------------------------------------------------------

    fn open_menu(&mut self, kind: u8, x: i32, y: i32) {
        let sw = gfx::width();
        let mw = MENU_W;
        let mh = menu_height(kind);
        self.menu = kind;
        self.menu_x = x.clamp(6, (sw - mw - 6).max(6));
        self.menu_y = y.clamp(theme::TOPBAR_H + 4, (taskbar_rect().1 - mh - 4).max(theme::TOPBAR_H + 4));
        let mut b = Buf::<96>::new();
        b.push_str("[guimenu] ");
        b.push_bytes(if kind == MENU_LAUNCH { b"launch" } else { b"desktop" });
        b.push_str(" x=");
        b.i64(self.menu_x as i64);
        b.push_str(" y=");
        b.i64(self.menu_y as i64);
        b.push_str(" w=");
        b.i64(MENU_W as i64);
        b.push_str(" h=");
        b.i64(mh as i64);
        b.push_str(" head=");
        b.i64(MENU_HEADER as i64);
        b.push_str(" item=");
        b.i64(MENU_ITEM_H as i64);
        b.push(b'\n');
        crate::write_all(1, b.as_bytes());
        self.dirty = true;
    }

    fn menu_rect(&self) -> (i32, i32, i32, i32) {
        (self.menu_x, self.menu_y, MENU_W, menu_height(self.menu))
    }

    fn menu_item_at(&self, mx: i32, my: i32) -> i32 {
        if self.menu == MENU_NONE {
            return -1;
        }
        let (x, y, w, _h) = self.menu_rect();
        if mx < x || mx >= x + w {
            return -1;
        }
        let rel = my - (y + MENU_HEADER);
        if rel < 0 {
            return -1;
        }
        let i = rel / MENU_ITEM_H;
        if i >= menu_count(self.menu) as i32 {
            return -1;
        }
        i
    }

    fn menu_action(&mut self, kind: u8, item: usize) {
        if item < 4 {
            self.open_app(item as u8);
            return;
        }
        if kind == MENU_LAUNCH {
            if item == 4 {
                self.quit = true;
            }
        } else if kind == MENU_DESKTOP {
            if item == 4 {
                self.minimize_all();
            } else if item == 5 {
                self.quit = true;
            }
        }
    }

    // -----------------------------------------------------------------------
    // keyboard
    // -----------------------------------------------------------------------

    fn key(&mut self, code: u8, scancode: u8) {
        // Test/diagnostic probe: report the settled pointer position.  COM1
        // input shares the GUI event queue with the mouse, so receiving this
        // key proves every earlier pointer event has been applied.
        if code == 0x1e {
            let mut b = Buf::<40>::new();
            b.push_str("[guicursor] x=");
            b.i64(self.cx as i64);
            b.push_str(" y=");
            b.i64(self.cy as i64);
            b.push(b'\n');
            crate::write_all(1, b.as_bytes());
            // The write above goes through the kernel console and leaves a
            // diagnostic line in the framebuffer until the next repaint.
            self.dirty = true;
            return;
        }
        // Ctrl+Q (the PS/2 layer maps it to 0x11) closes the focused window;
        // with no focused window it leaves the desktop, preserving the old
        // way to get back to the text shell.
        if code == 0x11 {
            let idx = self.focused_win();
            if idx >= 0 {
                self.close_win(idx as usize);
            } else {
                self.quit = true;
            }
            return;
        }
        if self.menu != MENU_NONE && code == 0x1b {
            self.menu = MENU_NONE;
            self.dirty = true;
            return;
        }
        // Normalise the raw make codes for enter/backspace/tab in case the
        // keymap layer reported them with a different ASCII byte.
        let mut code = code;
        match scancode {
            0x1c => code = 0x0d,
            0x0e => code = 0x08,
            0x0f => code = 0x09,
            _ => {}
        }
        if code == 0x09 {
            self.cycle_focus();
            return;
        }
        if code == 0x1b {
            let idx = self.focused_win();
            if idx >= 0 {
                self.close_win(idx as usize);
            }
            return;
        }
        let focus = self.focused_app();
        match focus {
            x if x == APP_TERM as i32 => {
                match self.term.key(code) {
                    Action::Close => {
                        let idx = self.focused_win();
                        if idx >= 0 {
                            self.close_win(idx as usize);
                        }
                    }
                    Action::Quit => self.quit = true,
                    Action::None => {}
                }
                self.dirty = true;
            }
            x if x == APP_FILES as i32 => {
                if self.files.key(code) {
                    self.dirty = true;
                }
            }
            _ => {
                // keyboard pointer fallback: move the cursor, space/enter click
                let step = 14;
                match code {
                    0x80 => {
                        self.cy = (self.cy - step).max(0);
                        self.dirty = true;
                    }
                    0x81 => {
                        self.cy = (self.cy + step).min(gfx::height() - 1);
                        self.dirty = true;
                    }
                    0x82 => {
                        self.cx = (self.cx - step).max(0);
                        self.dirty = true;
                    }
                    0x83 => {
                        self.cx = (self.cx + step).min(gfx::width() - 1);
                        self.dirty = true;
                    }
                    b' ' | 0x0d => self.press(),
                    _ => {}
                }
            }
        }
    }

    fn cycle_focus(&mut self) {
        // Focus the next top-level window on this workspace.
        let mut first = -1;
        let mut second = -1;
        let mut k = self.norder;
        while k > 0 {
            k -= 1;
            let idx = self.order[k] as usize;
            let w = self.wins[idx];
            if w.used && w.ws == self.cur_ws && !w.minimized {
                if first < 0 {
                    first = idx as i32;
                } else if second < 0 {
                    second = idx as i32;
                }
            }
        }
        if first >= 0 && second >= 0 {
            self.raise(second as usize);
            self.dirty = true;
        }
    }

    // -----------------------------------------------------------------------
    // frame
    // -----------------------------------------------------------------------

    pub fn tick(&mut self) -> bool {
        self.poll_time(false);
        self.poll_sys(false);
        let midx = self.find(APP_MON);
        if midx >= 0 {
            let mw = self.wins[midx as usize];
            if mw.used && mw.ws == self.cur_ws && !mw.minimized {
                self.mon.refresh();
                if self.mon.dirty {
                    self.dirty = true;
                }
            }
        }
        if self.term.dirty {
            self.term.dirty = false;
            self.dirty = true;
        }
        if self.files.dirty {
            self.files.dirty = false;
            self.dirty = true;
        }
        self.dirty
    }

    pub fn draw(&mut self) {
        if !self.started {
            return;
        }
        gfx::clear_to_wallpaper();
        self.draw_wallpaper_hint();
        self.draw_topbar();

        // Windows are painted below the chrome bars.  The taskbar is drawn
        // afterwards so window shadows can never cover the window list.
        for k in 0..self.norder {
            let idx = self.order[k] as usize;
            let w = self.wins[idx];
            if !w.used || w.ws != self.cur_ws || w.minimized {
                continue;
            }
            let focused = self.focused_win() == idx as i32;
            self.draw_window(idx, focused);
        }

        self.draw_taskbar();
        self.draw_menu();
        gfx::cursor(self.cx, self.cy);
        gfx::blit();
        self.dirty = false;
    }

    fn draw_wallpaper_hint(&mut self) {
        let (_, tby, _, _) = taskbar_rect();
        let hint: &[u8] = b"Right-click desktop for the app menu  |  Apps button in the taskbar";
        let w = gfx::text_len(hint, 1);
        if w + 20 < gfx::width() {
            gfx::text((gfx::width() - w) / 2, tby - 26, hint, gfx::pack(theme::INK_DIM), 1);
        }
        // A restrained desktop watermark, kept in the wallpaper palette.
        let mark: &[u8] = b"FerrumOS 0.1";
        let mw = gfx::text_len(mark, 2);
        let sw = gfx::width();
        if mw + 40 < sw {
            gfx::text(sw - mw - 24, tby - 66, mark, gfx::pack(0x252d3c), 2);
        }
    }

    fn draw_topbar(&mut self) {
        let sw = gfx::width();
        let h = theme::TOPBAR_H;
        gfx::fill_rect(0, 0, sw, h, gfx::pack(theme::TOPBAR));
        gfx::grad_v(0, 0, sw, h - 1, 0x171c26, theme::TOPBAR);
        gfx::hline(0, h - 1, sw, gfx::pack(theme::TOPBAR_LINE));

        icons::logo(18, h / 2, 11);
        gfx::text(32, 11, b"FerrumOS", gfx::pack(theme::INK), 1);
        gfx::text(32 + 9 * 8, 11, b"0.1", gfx::pack(theme::ACCENT), 1);

        // Workspace switcher.
        gfx::vline(148, 11, 18, gfx::pack(0x2c3340));
        gfx::text(156, 11, b"WS", gfx::pack(theme::INK_FAINT), 1);
        for i in 0..WS_N {
            let r = workspace_rect(i as i32);
            let on = i == self.cur_ws as usize;
            let hov = rect_contains(r, self.cx, self.cy);
            let bg = if on {
                theme::WS_ON
            } else if hov {
                theme::WS_HOVER
            } else {
                theme::WS_OFF
            };
            gfx::fill_round(r.0, r.1, r.2, r.3, 5, gfx::pack(bg));
            let label: [u8; 1] = [b'1' + i as u8];
            let col = if on { 0x16120a } else { theme::INK_MUTED };
            gfx::text(r.0 + 8, r.1 + 3, &label, gfx::pack(col), 1);
            if self.ws_has_windows(i as u8) {
                let dot = if on { 0x5a3d12 } else { theme::ACCENT };
                gfx::fill_round(r.0 + r.2 - 7, r.1 + r.3 - 6, 4, 4, 2, gfx::pack(dot));
            }
        }

        // Focused application indicator.
        let fa = self.focused_app();
        if fa >= 0 && sw >= 900 {
            let app = fa as u8;
            let name = app_label(app);
            gfx::circle(268, h / 2, 4, gfx::pack(app_color(app)));
            gfx::text(278, 11, name, gfx::pack(theme::INK_MUTED), 1);
        }

        // Right side chips: clock/date, open count, uptime, memory.
        let mut rx = sw - 10;
        let cw = 96;
        let cyy = 3;
        let clock_x = rx - cw;
        gfx::fill_round(clock_x, cyy, cw, 34, 8, gfx::pack(theme::CHIP));
        gfx::fill_round(clock_x + 2, cyy + 8, 3, 18, 1, gfx::pack(theme::ACCENT));
        gfx::text(clock_x + 10, cyy + 1, self.clock_text(), gfx::pack(theme::INK), 1);
        gfx::text(clock_x + 8, cyy + 18, self.date_text(), gfx::pack(theme::INK_FAINT), 1);
        rx = clock_x - 8;

        let mut cnt = Buf::<16>::new();
        cnt.u64(self.count_ws(self.cur_ws) as u64);
        cnt.push_str(" open");
        let cwid = gfx::text_len(cnt.as_bytes(), 1) + 22;
        let cxx = rx - cwid;
        gfx::fill_round(cxx, 7, cwid, 26, 7, gfx::pack(theme::CHIP));
        gfx::circle(cxx + 9, 20, 3, gfx::pack(theme::GREEN));
        gfx::text(cxx + 17, 12, cnt.as_bytes(), gfx::pack(theme::INK_MUTED), 1);
        rx = cxx - 8;

        let mut up = Buf::<48>::new();
        up.push_str("up ");
        let u = util::uptime_str(self.sys.uptime_ms);
        up.push_str(u.as_str());
        let uw = gfx::text_len(up.as_bytes(), 1) + 16;
        let ux = rx - uw;
        if ux > 330 {
            gfx::fill_round(ux, 7, uw, 26, 7, gfx::pack(theme::CHIP));
            gfx::text(ux + 8, 12, up.as_bytes(), gfx::pack(theme::INK_MUTED), 1);
            rx = ux - 8;

            let mut mem = Buf::<56>::new();
            mem.push_str("RAM ");
            let used = util::size_str(self.sys.used_mem);
            let total = util::size_str(self.sys.total_mem);
            mem.push_str(used.as_str());
            mem.push_str(" / ");
            mem.push_str(total.as_str());
            let meter_w = 56;
            let mw = gfx::text_len(mem.as_bytes(), 1) + 16 + meter_w + 10;
            let mx = rx - mw;
            if mx > 360 {
                gfx::fill_round(mx, 7, mw, 26, 7, gfx::pack(theme::CHIP));
                gfx::text(mx + 8, 12, mem.as_bytes(), gfx::pack(theme::INK_MUTED), 1);
                let bx = mx + mw - meter_w - 8;
                gfx::fill_round(bx, 13, meter_w, 8, 4, gfx::pack(0x222938));
                let total_m = self.sys.total_mem.max(1);
                let fw = (meter_w as i64 * self.sys.used_mem as i64 / total_m as i64) as i32;
                if fw > 2 {
                    gfx::fill_round(bx, 13, fw.max(6).min(meter_w), 8, 4, gfx::pack(theme::ACCENT));
                }
            }
        }
    }

    fn draw_taskbar(&mut self) {
        let (x, y, w, h) = taskbar_rect();
        // A thin shadow above the bar reads as a physical edge.
        gfx::hline(x, y - 3, w, gfx::pack(0x070a10));
        gfx::hline(x, y - 2, w, gfx::pack(0x0a0d14));
        gfx::hline(x, y - 1, w, gfx::pack(0x0d1118));
        gfx::grad_v(x, y, w, h, theme::TASKBAR_TOP, theme::TASKBAR_BOT);
        gfx::hline(x, y, w, gfx::pack(theme::TASKBAR_LINE));

        // Launcher button.
        let lr = launch_rect();
        let lhov = rect_contains(lr, self.cx, self.cy);
        let lbg = if self.menu == MENU_LAUNCH {
            theme::ACCENT
        } else if lhov {
            theme::TASKBAR_HOVER
        } else {
            theme::TASKBAR_ITEM
        };
        gfx::fill_round(lr.0, lr.1, lr.2, lr.3, 7, gfx::pack(lbg));
        let lic = if self.menu == MENU_LAUNCH { 0x171207 } else { theme::ACCENT };
        icons::icon_apps(lr.0 + 10, lr.1 + 8, 16, lic);
        gfx::text(lr.0 + 34, lr.1 + 8, b"Apps", gfx::pack(if self.menu == MENU_LAUNCH { 0x171207 } else { theme::INK }), 1);

        // Live window list.
        let n = self.count_ws(self.cur_ws);
        let focus = self.focused_win();
        for i in 0..n {
            let idx = self.visible_nth(i);
            if idx < 0 {
                continue;
            }
            let wi = self.wins[idx as usize];
            let r = task_item_rect(i as i32);
            let active = focus == idx;
            let hov = rect_contains(r, self.cx, self.cy);
            let bg = if active {
                theme::TASKBAR_ITEM_ON
            } else if hov {
                theme::TASKBAR_HOVER
            } else {
                theme::TASKBAR_ITEM
            };
            gfx::fill_round(r.0, r.1, r.2, r.3, 6, gfx::pack(bg));
            if active {
                gfx::fill_rect(r.0 + 5, r.1 + r.3 - 2, r.2 - 10, 2, gfx::pack(theme::ACCENT));
                gfx::fill_rect(r.0, r.1 + 6, 2, r.3 - 12, gfx::pack(theme::ACCENT));
            }
            let icon_col = if wi.minimized { theme::INK_DIM } else { app_color(wi.app) };
            draw_app_icon(wi.app, r.0 + 8, r.1 + 7, 16, icon_col);
            let name = app_label(wi.app);
            let label_col = if wi.minimized {
                theme::INK_FAINT
            } else if active {
                theme::INK
            } else {
                theme::INK_MUTED
            };
            gfx::text_clip(r.0 + 30, r.1 + 7, name, gfx::pack(label_col), r.2 - 40, 1);
            if wi.minimized {
                gfx::fill_rect(r.0 + r.2 - 13, r.1 + r.3 / 2, 5, 2, gfx::pack(theme::INK_DIM));
            }
        }
        if n == 0 {
            let msg: &[u8] = b"No windows - click Apps to launch one";
            let tw = gfx::text_len(msg, 1);
            let (lx, _, lw, _) = launch_rect();
            let (ex, _, _, _) = exit_rect();
            let free_l = lx + lw + 16;
            let free_r = ex - 16;
            if tw < free_r - free_l {
                gfx::text((free_l + free_r - tw) / 2, y + 16, msg, gfx::pack(theme::INK_DIM), 1);
            }
        }

        // Exit button.
        let er = exit_rect();
        let ehov = rect_contains(er, self.cx, self.cy);
        if ehov {
            gfx::fill_round(er.0, er.1, er.2, er.3, 6, gfx::pack(0x3a2224));
        }
        icons::icon_exit(er.0 + 9, er.1 + 7, 16, if ehov { theme::RED } else { theme::INK_MUTED });
    }

    fn draw_menu(&mut self) {
        if self.menu == MENU_NONE {
            return;
        }
        let kind = self.menu;
        let (x, y, w, h) = self.menu_rect();

        // shadow
        gfx::fill_round(x + 4, y + 7, w, h, 9, gfx::pack(0x04060a));
        gfx::fill_round(x + 2, y + 4, w, h, 9, gfx::pack(0x080b11));
        gfx::panel(x, y, w, h, 9, theme::MENU_BG, 0x11151d, theme::MENU_LINE);
        gfx::fill_rect(x + 1, y + 1, w - 2, MENU_HEADER - 1, gfx::pack(theme::MENU_HEAD));
        gfx::text(x + 12, y + 5, menu_title(kind), gfx::pack(theme::INK_MUTED), 1);
        let hint: &[u8] = b"Esc";
        gfx::text(x + w - 12 - gfx::text_len(hint, 1), y + 5, hint, gfx::pack(theme::INK_DIM), 1);
        gfx::hline(x + 1, y + MENU_HEADER - 1, w - 2, gfx::pack(theme::MENU_LINE));

        let n = menu_count(kind);
        for i in 0..n {
            let iy = y + MENU_HEADER + i as i32 * MENU_ITEM_H;
            let r = (x + 6, iy + 2, w - 12, MENU_ITEM_H - 4);
            let hov = rect_contains(r, self.cx, self.cy);
            if hov {
                gfx::fill_round(r.0, r.1, r.2, r.3, 5, gfx::pack(theme::MENU_HOVER));
                gfx::fill_rect(r.0, r.1 + 4, 2, r.3 - 8, gfx::pack(theme::ACCENT));
            }
            draw_menu_icon(kind, i, x + 16, iy + 9, 16);
            let label = menu_label(kind, i);
            gfx::text(x + 40, iy + 9, label, gfx::pack(if hov { theme::INK } else { theme::INK_MUTED }), 1);
            if i < 4 {
                if let Some(idx) = option_idx(self.find(i as u8)) {
                    let ww = self.wins[idx];
                    let tag: &[u8] = if ww.minimized { b"min" } else { b"open" };
                    gfx::text(x + w - 12 - gfx::text_len(tag, 1), iy + 9, tag, gfx::pack(theme::INK_DIM), 1);
                }
            }
        }
    }

    fn draw_window(&mut self, idx: usize, focused: bool) {
        let w = self.wins[idx];
        let x = w.x;
        let y = w.y;
        let ww = w.w;
        let wh = w.h;
        let th = theme::TITLE_H;
        let maxed = w.maximized;
        let radius = if maxed { 0 } else { 10 };

        // Soft drop shadow (two cheap layers; skipped when maximized).
        if !maxed {
            gfx::fill_round(x + 4, y + 7, ww, wh, radius, gfx::pack(0x05070b));
            gfx::fill_round(x + 2, y + 4, ww, wh, radius, gfx::pack(0x090c12));
        }

        // Frame + title bar.
        let border = if focused { theme::ACCENT } else { theme::PANEL_LINE };
        gfx::fill_round(x, y, ww, wh, radius, gfx::pack(border));
        if focused {
            gfx::grad_v(x + 1, y + 1, ww - 2, th - 1, theme::TITLE_ON, theme::TITLE_ON_LO);
        } else {
            gfx::fill_rect(x + 1, y + 1, ww - 2, th - 1, gfx::pack(theme::TITLE_OFF));
        }
        gfx::fill_rect(x + 1, y + th / 2, ww - 2, th / 2, gfx::pack(if focused { theme::TITLE_ON_LO } else { theme::TITLE_OFF }));
        gfx::hline(x + 1, y + th, ww - 2, gfx::pack(if focused { theme::ACCENT_LO } else { theme::TITLE_LINE }));
        if focused {
            gfx::fill_rect(x + 2, y + th - 2, ww - 4, 2, gfx::pack(theme::ACCENT));
            gfx::hline(x + 2, y + 1, ww - 4, gfx::pack(0x3a4356));
        }

        // Icon + title.
        let tx = x + 12;
        let ty = y + 8;
        let label = app_title(w.app);
        match w.app {
            APP_TERM => icons::icon_terminal(tx, ty, 15, theme::ACCENT),
            APP_FILES => icons::icon_files(tx, ty, 15, theme::BLUE),
            APP_MON => icons::icon_monitor(tx, ty, 15, theme::GREEN),
            APP_ABOUT => icons::icon_about(tx, ty, 15, theme::INK_MUTED),
            _ => {}
        }
        let name_color = if focused { theme::INK } else { theme::INK_MUTED };
        gfx::text_clip(tx + 22, ty, label, gfx::pack(name_color), ww - 120, 1);
        if w.app == APP_FILES {
            let mut pb = Buf::<96>::new();
            pb.push_str("  ");
            pb.push_bytes(&self.files_path());
            gfx::text_clip(tx + 22 + gfx::text_len(label, 1), ty, pb.as_bytes(), gfx::pack(theme::INK_FAINT), ww - 150, 1);
        }

        // Title-bar buttons.
        let (minr, maxr, closer) = chrome_rects(&w);
        let fg = if focused { theme::INK_MUTED } else { theme::INK_FAINT };
        icons::minimize_button(minr.0, minr.1, CHROME_S, fg, rect_contains(minr, self.cx, self.cy));
        if maxed {
            icons::restore_button(maxr.0, maxr.1, CHROME_S, fg, rect_contains(maxr, self.cx, self.cy));
        } else {
            icons::maximize_button(maxr.0, maxr.1, CHROME_S, fg, rect_contains(maxr, self.cx, self.cy));
        }
        icons::close_button(closer.0, closer.1, CHROME_S, fg, rect_contains(closer, self.cx, self.cy));

        // Content.
        let cxx = x + 1;
        let cyy = y + th + 1;
        let cww = ww - 2;
        let chh = wh - th - 2;
        gfx::fill_rect(cxx, cyy, cww, chh, gfx::pack(theme::WINDOW_BG));
        if w.app != APP_TERM {
            gfx::vline(cxx, cyy, chh, gfx::pack(0x1b212d));
        }
        match w.app {
            APP_TERM => {
                self.term.draw(cxx, cyy, cww, chh, focused, self.blink_on);
            }
            APP_FILES => {
                self.files.draw(cxx, cyy, cww, chh, focused, self.cx, self.cy);
            }
            APP_MON => self.mon.draw(cxx, cyy, cww, chh),
            APP_ABOUT => crate::about::draw(cxx, cyy, cww, chh),
            _ => {}
        }

        // Resize grip: three diagonal ticks in the bottom-right corner.
        if !maxed {
            let gx = x + ww - 17;
            let gy = y + wh - 15;
            let hot = self.cx >= x + ww - GRIP && self.cy >= y + wh - GRIP;
            let gc = gfx::pack(if hot { theme::ACCENT } else { theme::INK_DIM });
            for k in 0..3 {
                let off = k * 5;
                for i in 0..7 {
                    gfx::fill_rect(gx + 8 - i + off, gy + i, 1, 1, gc);
                }
            }
        }
    }

    fn files_path(&self) -> [u8; 128] {
        let mut p = [0u8; 128];
        let s = self.files.path_bytes();
        let n = s.len().min(128);
        p[..n].copy_from_slice(&s[..n]);
        p
    }
}

// ---------------------------------------------------------------------------
// palette / label helpers
// ---------------------------------------------------------------------------

fn app_name(app: u8) -> &'static [u8] {
    match app {
        APP_TERM => b"terminal",
        APP_FILES => b"files",
        APP_MON => b"monitor",
        APP_ABOUT => b"about",
        _ => b"window",
    }
}

fn app_label(app: u8) -> &'static [u8] {
    match app {
        APP_TERM => b"Terminal",
        APP_FILES => b"Files",
        APP_MON => b"Monitor",
        APP_ABOUT => b"About",
        _ => b"Window",
    }
}

fn app_title(app: u8) -> &'static [u8] {
    match app {
        APP_TERM => b"Terminal",
        APP_FILES => b"Files",
        APP_MON => b"Monitor",
        APP_ABOUT => b"About FerrumOS",
        _ => b"Window",
    }
}

fn app_color(app: u8) -> u32 {
    match app {
        APP_TERM => theme::ACCENT,
        APP_FILES => theme::BLUE,
        APP_MON => theme::GREEN,
        APP_ABOUT => theme::INK_MUTED,
        _ => theme::INK_MUTED,
    }
}

fn draw_app_icon(app: u8, x: i32, y: i32, s: i32, color: u32) {
    match app {
        APP_TERM => icons::icon_terminal(x, y, s, color),
        APP_FILES => icons::icon_files(x, y, s, color),
        APP_MON => icons::icon_monitor(x, y, s, color),
        APP_ABOUT => icons::icon_about(x, y, s, color),
        _ => {}
    }
}

fn draw_menu_icon(kind: u8, i: usize, x: i32, y: i32, s: i32) {
    if i < 4 {
        draw_app_icon(i as u8, x, y, s, app_color(i as u8));
    } else if kind == MENU_DESKTOP && i == 4 {
        icons::icon_minimize_all(x, y, s, theme::INK_MUTED);
    } else {
        icons::icon_exit(x, y, s, theme::RED);
    }
}

fn menu_title(kind: u8) -> &'static [u8] {
    if kind == MENU_LAUNCH {
        b"Applications"
    } else {
        b"Desktop"
    }
}

fn menu_count(kind: u8) -> usize {
    if kind == MENU_DESKTOP {
        6
    } else {
        5
    }
}

fn menu_height(kind: u8) -> i32 {
    MENU_HEADER + menu_count(kind) as i32 * MENU_ITEM_H + MENU_PAD_B
}

fn menu_label(kind: u8, i: usize) -> &'static [u8] {
    const LAUNCH: [&[u8]; 5] = [
        b"Terminal",
        b"Files",
        b"Monitor",
        b"About FerrumOS",
        b"Exit desktop",
    ];
    const DESKTOP: [&[u8]; 6] = [
        b"Terminal",
        b"Files",
        b"Monitor",
        b"About FerrumOS",
        b"Minimize all windows",
        b"Exit desktop",
    ];
    if kind == MENU_DESKTOP {
        DESKTOP[i]
    } else {
        LAUNCH[i]
    }
}

// ---------------------------------------------------------------------------
// rectangles / public layout
// ---------------------------------------------------------------------------

#[inline]
fn rect_contains(r: (i32, i32, i32, i32), x: i32, y: i32) -> bool {
    x >= r.0 && y >= r.1 && x < r.0 + r.2 && y < r.1 + r.3
}

fn option_idx(v: i32) -> Option<usize> {
    if v >= 0 {
        Some(v as usize)
    } else {
        None
    }
}

/// Title-bar button rects: (minimize, maximize/restore, close).
fn chrome_rects(w: &Win) -> ((i32, i32, i32, i32), (i32, i32, i32, i32), (i32, i32, i32, i32)) {
    let by = w.y + (theme::TITLE_H - CHROME_S) / 2;
    let close_x = w.x + w.w - CHROME_RIGHT - CHROME_S;
    let max_x = close_x - CHROME_S - CHROME_GAP;
    let min_x = max_x - CHROME_S - CHROME_GAP;
    (
        (min_x, by, CHROME_S, CHROME_S),
        (max_x, by, CHROME_S, CHROME_S),
        (close_x, by, CHROME_S, CHROME_S),
    )
}

pub fn taskbar_rect() -> (i32, i32, i32, i32) {
    let sh = gfx::height();
    (0, sh - theme::TASKBAR_H, gfx::width(), theme::TASKBAR_H)
}

pub fn launch_rect() -> (i32, i32, i32, i32) {
    let (_, ty, _, th) = taskbar_rect();
    (8, ty + (th - 32) / 2, 84, 32)
}

pub fn exit_rect() -> (i32, i32, i32, i32) {
    let (_, ty, sw, th) = taskbar_rect();
    (sw - 8 - 36, ty + (th - 30) / 2, 36, 30)
}

fn task_item_width() -> i32 {
    let (lx, _, lw, _) = launch_rect();
    let (ex, _, _, _) = exit_rect();
    let start = lx + lw + 10;
    let avail = ex - 8 - start;
    ((avail - 4 * (MAX_WIN as i32 - 1)) / MAX_WIN as i32).clamp(82, 168)
}

pub fn task_item_pitch() -> i32 {
    task_item_width() + 4
}

pub fn task_item_rect(i: i32) -> (i32, i32, i32, i32) {
    let (_, ty, _, th) = taskbar_rect();
    let (lx, _, lw, _) = launch_rect();
    let x = lx + lw + 10 + i * (task_item_width() + 4);
    (x, ty + (th - 30) / 2, task_item_width(), 30)
}

pub fn workspace_rect(i: i32) -> (i32, i32, i32, i32) {
    (172 + i * 28, 9, 24, 22)
}

/// Window-control layout: x offsets from the right edge for the close,
/// maximize and minimize button centres, their y centre, and their size.
pub fn window_control_layout() -> (i32, i32, i32, i32, i32) {
    let y = (theme::TITLE_H - CHROME_S) / 2 + CHROME_S / 2;
    (
        CHROME_RIGHT + CHROME_S / 2,
        CHROME_RIGHT + CHROME_S + CHROME_GAP + CHROME_S / 2,
        CHROME_RIGHT + 2 * (CHROME_S + CHROME_GAP) + CHROME_S / 2,
        y,
        CHROME_S,
    )
}

// ---------------------------------------------------------------------------
// initial placement
// ---------------------------------------------------------------------------

pub fn initial_term_rect(sw: i32, sh: i32) -> (i32, i32, i32, i32) {
    let margin = (sw / 40).clamp(16, 32);
    let gap = 16;
    let fw = (sw * 34 / 100).clamp(330, 520);
    let tw = (sw - fw - margin * 2 - gap).clamp(420, 820);
    let th = (sh * 58 / 100).clamp(320, 580);
    (margin, theme::TOPBAR_H + 24, tw, th)
}

pub fn initial_files_rect(sw: i32, sh: i32) -> (i32, i32, i32, i32) {
    let margin = (sw / 40).clamp(16, 32);
    let gap = 16;
    let fw = (sw * 34 / 100).clamp(330, 520);
    let tw = (sw - fw - margin * 2 - gap).clamp(420, 820);
    let th = (sh * 58 / 100).clamp(320, 580);
    let _ = sh;
    (margin + tw + gap, theme::TOPBAR_H + 48, fw, th - 40)
}
