//! FerrumOS native Wayland desktop shell (M1).
//!
//! The shell is a normal native-ABI Wayland client: a full-screen wallpaper
//! layer, a top panel layer (live RTC clock, launcher and taskbar) and real
//! xdg toplevels for the demo applications.  It never opens `/dev/fb0`,
//! `/dev/dri/card0` or the GUI syscall; all pixels reach the compositor
//! through `wl_shm` buffers and all input arrives through `wl_seat`.
//!
//! The demo windows are intentionally real content, not screenshots: the
//! clock reads `SYS_TIME`, the text window reads `/etc/motd`, the About window
//! reads `/etc/version` and live `SYS_INFO` counters, and typing into the
//! text window edits an input line.

#![allow(dead_code)]

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::toolkit::{
    theme, Desktop, Event, FORMAT_XRGB8888, TITLE_H,
};
use crate::ui::{with_alpha, Canvas, Rect};

const PANEL_H: i32 = 32;
const LAUNCHER: Rect = Rect::new(6, 4, 72, 24);
const MENU: Rect = Rect::new(6, 36, 224, 126);
const MENU_ITEM_H: i32 = 32;

const KEY_ESC: u32 = 1;
const KEY_BACKSPACE: u32 = 14;
const KEY_TAB: u32 = 15;
const KEY_Q: u32 = 16;
const KEY_W: u32 = 17;
const KEY_T: u32 = 20;
const KEY_ENTER: u32 = 28;
const KEY_A: u32 = 30;
const KEY_C: u32 = 46;
const KEY_SPACE: u32 = 57;
const KEY_F1: u32 = 59;
const KEY_M: u32 = 50;
const KEY_DOT: u32 = 52;

const MOD_SHIFT: u32 = 1;
const MOD_CTRL: u32 = 4;
const MOD_ALT: u32 = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Clock,
    Text,
    About,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Clock => "clock",
            Kind::Text => "text",
            Kind::About => "about",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Kind::Clock => "Clock",
            Kind::Text => "Ferrum Text Console",
            Kind::About => "About FerrumOS",
        }
    }

    fn app_id(self) -> &'static str {
        match self {
            Kind::Clock => "ferrum.clock",
            Kind::Text => "ferrum.text",
            Kind::About => "ferrum.about",
        }
    }

    fn size(self) -> (i32, i32) {
        match self {
            Kind::Clock => (300, 200),
            Kind::Text => (460, 300),
            Kind::About => (380, 250),
        }
    }
}

struct Model {
    id: usize,
    kind: Kind,
    input: String,
    lines: Vec<String>,
}

pub struct Shell {
    desktop: Desktop,
    models: Vec<Model>,
    panel_hits: Vec<(usize, Rect)>,
    last_clock: String,
    last_uptime_s: u64,
    quit: bool,
    quit_reason: &'static str,
    self_test: bool,
}

fn read_file(path: &[u8], max: usize) -> Option<String> {
    let fd = crate::open(path, 0);
    if fd < 0 {
        return None;
    }
    let fd = fd as usize;
    let mut out: Vec<u8> = Vec::new();
    let mut buf = [0u8; 512];
    loop {
        if out.len() >= max {
            break;
        }
        let n = crate::read(fd, &mut buf);
        if n <= 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    let _ = crate::close(fd);
    while out.last().copied() == Some(b'\n') || out.last().copied() == Some(b'\r') {
        out.pop();
    }
    core::str::from_utf8(&out).ok().map(|s| s.to_string())
}

fn split_lines(s: &str, max: usize) -> Vec<String> {
    let mut v = Vec::new();
    for line in s.lines() {
        if v.len() >= max {
            break;
        }
        v.push(line.to_string());
    }
    v
}

fn clock_parts() -> (String, String) {
    let mut buf = [0u8; 64];
    let n = crate::time(&mut buf);
    if n < 19 {
        return (String::from("--:--:--"), String::from("RTC unavailable"));
    }
    let s = core::str::from_utf8(&buf[..n as usize]).unwrap_or("");
    let hhmmss = s.get(11..19).unwrap_or("--:--:--").to_string();
    let date = s.get(0..10).unwrap_or("---- -- --").to_string();
    (hhmmss, date)
}

fn draw_lines(canvas: &mut Canvas, x: i32, y: i32, line_h: i32, lines: &[String], color: u32) {
    let mut cy = y;
    for line in lines {
        canvas.text_clipped(x, cy, line, canvas.clip().w - 8, color, 1);
        cy += line_h;
    }
}

impl Shell {
    fn new(path: &[u8], self_test: bool) -> Option<Shell> {
        let mut desktop = Desktop::new(path)?;
        if !desktop.create_background(FORMAT_XRGB8888) {
            crate::dlog!("DESKTOP-FAIL background");
            return None;
        }
        draw_wallpaper(&mut desktop);
        if !desktop.create_panel(PANEL_H, FORMAT_XRGB8888) {
            crate::dlog!("DESKTOP-FAIL panel");
            return None;
        }
        let mut shell = Shell {
            desktop,
            models: Vec::new(),
            panel_hits: Vec::new(),
            last_clock: String::new(),
            last_uptime_s: u64::MAX,
            quit: false,
            quit_reason: "",
            self_test,
        };
        shell.render_panel();
        // Create the larger text console first, then the Clock on top: both
        // demo windows stay visibly readable in the initial cascade.
        shell.open_model(Kind::Text);
        shell.open_model(Kind::Clock);
        // Apply the focus/output events generated while the initial toplevels
        // configured and mapped.  Without this the first frame can show the
        // last-mapped window with an inactive titlebar until the main loop
        // wakes up.
        for _ in 0..3 {
            let _ = shell.desktop.pump(20);
            let evs = shell.desktop.take_events();
            for ev in evs {
                shell.handle(ev);
            }
        }
        shell.tick(true);
        crate::dlog!(
            "DESKTOP-LAYOUT w={} h={} panel_h={} launcher={},{},{},{} menu={},{},{},{}",
            shell.desktop.width,
            shell.desktop.height,
            PANEL_H,
            LAUNCHER.x,
            LAUNCHER.y,
            LAUNCHER.w,
            LAUNCHER.h,
            MENU.x,
            MENU.y,
            MENU.w,
            MENU.h
        );
        crate::dlog!(
            "DESKTOP-READY w={} h={} windows={} abi=native protocol=xdg-shell+wl_shm",
            shell.desktop.width,
            shell.desktop.height,
            shell.models.len()
        );
        Some(shell)
    }

    fn model(&self, id: usize) -> Option<&Model> {
        self.models.iter().find(|m| m.id == id)
    }

    fn model_mut(&mut self, id: usize) -> Option<&mut Model> {
        self.models.iter_mut().find(|m| m.id == id)
    }

    fn model_for_kind(&self, kind: Kind) -> Option<&Model> {
        self.models.iter().find(|m| m.kind == kind)
    }

    fn focused_model(&self) -> Option<&Model> {
        let fid = self.desktop.focused_window()?;
        self.model(fid)
    }

    fn open_model(&mut self, kind: Kind) {
        if let Some(existing) = self.model_for_kind(kind) {
            let id = existing.id;
            let name = kind.name();
            if self.desktop.raise_window(id) {
                crate::dlog!("DESKTOP-RAISE name={} id={} via=remap", name, id);
            } else {
                crate::dlog!("DESKTOP-FAIL raise name={}", name);
            }
            return;
        }
        let (w, h) = kind.size();
        let Some(id) = self.desktop.new_window(kind.title(), kind.app_id(), w, h) else {
            crate::dlog!("DESKTOP-FAIL launch name={}", kind.name());
            return;
        };
        let lines = match kind {
            Kind::Text => read_file(b"/etc/motd", 4096)
                .map(|s| split_lines(&s, 10))
                .unwrap_or_else(|| {
                    let mut v = Vec::new();
                    v.push(String::from("FerrumOS native text console"));
                    v.push(String::from("no /etc/motd available"));
                    v
                }),
            _ => Vec::new(),
        };
        self.models.push(Model {
            id,
            kind,
            input: String::new(),
            lines,
        });
        self.render_window(id);
        self.render_panel();
        self.log_taskbar();
        crate::dlog!(
            "DESKTOP-LAUNCH name={} id={} windows={}",
            kind.name(),
            id,
            self.models.len()
        );
    }

    fn close_model(&mut self, id: usize) {
        let Some(pos) = self.models.iter().position(|m| m.id == id) else {
            return;
        };
        let kind = self.models[pos].kind;
        if !self.desktop.close_window(id) {
            crate::dlog!("DESKTOP-FAIL close id={}", id);
            return;
        }
        self.models.remove(pos);
        self.render_panel();
        self.log_taskbar();
        crate::dlog!(
            "DESKTOP-CLOSE name={} id={} windows={}",
            kind.name(),
            id,
            self.models.len()
        );
    }

    fn render_window(&mut self, id: usize) {
        let Some(pos) = self.models.iter().position(|m| m.id == id) else {
            return;
        };
        let kind = self.models[pos].kind;
        let input = self.models[pos].input.clone();
        let lines = self.models[pos].lines.clone();
        let (clock, date) = clock_parts();
        let mut info = crate::SysInfo::zeroed();
        let _ = crate::info(&mut info);
        let version = read_file(b"/etc/version", 256).unwrap_or_else(|| String::from("FerrumOS"));
        let uptime = info.uptime_ms / 1000;
        let out_w = self.desktop.width;
        let out_h = self.desktop.height;
        self.desktop.render_window(id, |c| {
            match kind {
                Kind::Clock => {
                    c.fill(c.clip(), theme::CLOCK_BG);
                    c.fill(Rect::new(c.clip().x, c.clip().y, c.clip().w, 3), theme::ACCENT);
                    c.text_centered(
                        c.clip().x + c.clip().w / 2,
                        c.clip().y + 36,
                        &clock,
                        theme::INK,
                        2,
                    );
                    c.text_centered(
                        c.clip().x + c.clip().w / 2,
                        c.clip().y + 80,
                        &date,
                        theme::INK_MUTED,
                        1,
                    );
                    c.text_centered(
                        c.clip().x + c.clip().w / 2,
                        c.clip().y + 112,
                        "FerrumOS native desktop",
                        theme::INK_FAINT,
                        1,
                    );
                    let up = format!("uptime {}s  tasks {}", uptime, info.tasks);
                    c.text_centered(
                        c.clip().x + c.clip().w / 2,
                        c.clip().y + 136,
                        &up,
                        theme::INK_FAINT,
                        1,
                    );
                }
                Kind::Text => {
                    c.fill(c.clip(), theme::TEXT_BG);
                    let mut y = c.clip().y + 8;
                    c.text(c.clip().x + 8, y, "ferrum:/# cat /etc/motd", theme::TEXT_PROMPT, 1);
                    y += 20;
                    draw_lines(c, c.clip().x + 8, y, 18, &lines, theme::TEXT_FG);
                    // Bottom console status strip.  Its solid colour is part
                    // of the desktop test's pixel contract for z-order.
                    let status = Rect::new(
                        c.clip().x,
                        c.clip().bottom() - 22,
                        c.clip().w,
                        22,
                    );
                    c.fill(status, 0x17352a);
                    c.fill(Rect::new(status.x, status.y, status.w, 1), theme::TEXT_OK);
                    c.text(status.x + 8, status.y + 4, "native ABI  M1", theme::TEXT_OK, 1);
                    let y = status.y - 24;
                    c.fill(Rect::new(c.clip().x, y + 20, c.clip().w, 1), theme::TITLE_LINE);
                    c.text(c.clip().x + 8, y, "ferrum:/#", theme::TEXT_PROMPT, 1);
                    let x = c.clip().x + 8 + 10 * 8;
                    c.text_clipped(x, y, &input, status.w - 110, theme::TEXT_OK, 1);
                    let caret = x + input.len() as i32 * 8;
                    c.fill(Rect::new(caret + 1, y, 2, 16), theme::ACCENT);
                }
                Kind::About => {
                    c.fill(c.clip(), theme::ABOUT_BG);
                    c.text(c.clip().x + 12, c.clip().y + 10, &version, theme::ACCENT, 1);
                    let rows = [
                        format!("ABI      native (int 0x80 / syscall)"),
                        format!("Wayland  xdg-shell + wl_shm"),
                        format!("Display  {}x{} CPU composite", out_w, out_h),
                        format!("Tasks    {}", info.tasks),
                        format!("Memory   {} MiB free / {} MiB", info.free_mem / (1024 * 1024), info.total_mem / (1024 * 1024)),
                        format!("Uptime   {} s", uptime),
                        format!("Clock    {} {}", date, clock),
                        String::from("No GPU/EGL, clipboard or X11."),
                    ];
                    let mut y = c.clip().y + 34;
                    for row in rows.iter() {
                        c.text_clipped(c.clip().x + 12, y, row, c.clip().w - 20, theme::INK, 1);
                        y += 18;
                    }
                }
            }
        });
    }

    fn render_panel(&mut self) {
        let width = self.desktop.width;
        let focused = self.desktop.focused_window();
        let clock = clock_parts().0;
        let menu_open = self.desktop.menu_open();
        let models: Vec<(usize, Kind, bool)> = self
            .models
            .iter()
            .map(|m| (m.id, m.kind, Some(m.id) == focused))
            .collect();
        let mut layout: Vec<(usize, Rect)> = Vec::new();
        let mut x = 196i32;
        for (id, kind, _active) in models.iter() {
            let tw = Canvas::text_width(kind.title(), 1);
            let w = (tw + 24).clamp(64, 150);
            if x + w > width - 120 {
                break;
            }
            layout.push((*id, Rect::new(x, 4, w, 24)));
            x += w + 6;
        }
        self.desktop.render_panel(|c| {
            c.clear(theme::PANEL);
            c.fill(Rect::new(0, PANEL_H - 2, width, 1), theme::PANEL_LINE);
            c.fill(Rect::new(0, 0, 5, PANEL_H), theme::ACCENT);
            c.round_rect(
                LAUNCHER,
                6,
                if menu_open { theme::ACCENT } else { theme::TASKBAR_ITEM },
            );
            c.text(
                LAUNCHER.x + 10,
                LAUNCHER.y + 4,
                "MENU",
                if menu_open { 0x1a1408 } else { theme::PANEL_TEXT },
                1,
            );
            c.text(88, 8, "FERRUM", theme::ACCENT_HI, 1);
            for (id, r) in layout.iter() {
                let (_, kind, active) = models
                    .iter()
                    .find(|(mid, _, _)| mid == id)
                    .copied()
                    .unwrap_or((*id, Kind::Clock, false));
                c.round_rect(
                    *r,
                    4,
                    if active { theme::TASKBAR_ACTIVE } else { theme::TASKBAR_ITEM },
                );
                if active {
                    c.fill(Rect::new(r.x + 4, r.y + r.h - 3, r.w - 8, 2), theme::ACCENT);
                }
                c.text_clipped(
                    r.x + 10,
                    r.y + 4,
                    kind.title(),
                    r.w - 16,
                    if active { theme::ACCENT_HI } else { theme::PANEL_TEXT },
                    1,
                );
            }
            let cw = Canvas::text_width(&clock, 1);
            c.text(
                width - cw - 14,
                8,
                &clock,
                theme::PANEL_TEXT,
                1,
            );
        });
        self.panel_hits = layout;
    }

    fn log_taskbar(&self) {
        for (id, r) in self.panel_hits.iter() {
            if let Some(m) = self.model(*id) {
                crate::dlog!(
                    "DESKTOP-TASKBAR name={} x={} y={} w={} h={}",
                    m.kind.name(),
                    r.x,
                    r.y,
                    r.w,
                    r.h
                );
            }
        }
    }

    fn open_menu(&mut self) {
        if self.desktop.open_menu(MENU) {
            let item_ids = [Kind::Clock, Kind::Text, Kind::About];
            self.desktop.render_menu(|c| {
                c.clear(0);
                c.blend(
                    Rect::new(MENU.x + 4, MENU.y + 4, MENU.w, MENU.h),
                    0x000000,
                    110,
                );
                c.round_rect(
                    MENU,
                    6,
                    with_alpha(theme::MENU_BG, 255),
                );
                c.stroke(MENU, with_alpha(theme::BORDER, 255), 1);
                c.text(
                    MENU.x + 12,
                    MENU.y + 7,
                    "APPLICATIONS",
                    with_alpha(theme::PANEL_MUTED, 255),
                    1,
                );
                for (i, kind) in item_ids.iter().enumerate() {
                    let r = Rect::new(
                        MENU.x + 6,
                        MENU.y + 26 + i as i32 * MENU_ITEM_H,
                        MENU.w - 12,
                        MENU_ITEM_H - 4,
                    );
                    c.round_rect(r, 4, with_alpha(theme::MENU_ITEM, 255));
                    c.fill(
                        Rect::new(r.x + 8, r.y + 8, 14, 14),
                        with_alpha(theme::ACCENT, 255),
                    );
                    c.text(
                        r.x + 30,
                        r.y + 6,
                        kind.title(),
                        with_alpha(theme::MENU_TEXT, 255),
                        1,
                    );
                }
            });
            crate::dlog!(
                "DESKTOP-MENU open=1 surface={} rect={},{},{},{}",
                self.desktop.menu.as_ref().map(|l| l.surface).unwrap_or(0),
                MENU.x,
                MENU.y,
                MENU.w,
                MENU.h
            );
        } else {
            crate::dlog!("DESKTOP-FAIL menu-open");
        }
    }

    fn close_menu(&mut self) {
        if self.desktop.menu_open() {
            self.desktop.close_menu();
            self.render_panel();
            crate::dlog!("DESKTOP-MENU open=0");
        }
    }

    fn toggle_menu(&mut self) {
        if self.desktop.menu_open() {
            self.close_menu();
        } else {
            self.open_menu();
        }
    }

    fn menu_item_at(&self, x: i32, y: i32) -> Option<Kind> {
        if !MENU.contains(x, y) {
            return None;
        }
        let items = [Kind::Clock, Kind::Text, Kind::About];
        for (i, kind) in items.iter().enumerate() {
            let r = Rect::new(
                MENU.x + 6,
                MENU.y + 26 + i as i32 * MENU_ITEM_H,
                MENU.w - 12,
                MENU_ITEM_H - 4,
            );
            if r.contains(x, y) {
                return Some(*kind);
            }
        }
        None
    }

    fn taskbar_at(&self, x: i32, y: i32) -> Option<usize> {
        self.panel_hits
            .iter()
            .find(|(_, r)| r.contains(x, y))
            .map(|(id, _)| *id)
    }

    fn cycle_focus(&mut self) {
        if self.models.is_empty() {
            return;
        }
        let focused = self.desktop.focused_window();
        let pos = self
            .models
            .iter()
            .position(|m| Some(m.id) == focused)
            .map(|p| (p + 1) % self.models.len())
            .unwrap_or(0);
        let (id, name) = (self.models[pos].id, self.models[pos].kind.name());
        if self.desktop.raise_window(id) {
            crate::dlog!("DESKTOP-RAISE name={} id={} via=cycle", name, id);
        }
    }

    fn text_key(&mut self, id: usize, key: u32, mods: u32) -> bool {
        let shift = mods & MOD_SHIFT != 0;
        let ch = match key {
            2 => Some('1'), 3 => Some('2'), 4 => Some('3'), 5 => Some('4'),
            6 => Some('5'), 7 => Some('6'), 8 => Some('7'), 9 => Some('8'),
            10 => Some('9'), 11 => Some('0'),
            16 => Some('q'), 17 => Some('w'), 18 => Some('e'), 19 => Some('r'),
            20 => Some('t'), 21 => Some('y'), 22 => Some('u'), 23 => Some('i'),
            24 => Some('o'), 25 => Some('p'),
            30 => Some('a'), 31 => Some('s'), 32 => Some('d'), 33 => Some('f'),
            34 => Some('g'), 35 => Some('h'), 36 => Some('j'), 37 => Some('k'),
            38 => Some('l'),
            44 => Some('z'), 45 => Some('x'), 46 => Some('c'), 47 => Some('v'),
            48 => Some('b'), 49 => Some('n'), 50 => Some('m'),
            52 => Some('.'),
            57 => Some(' '),
            _ => None,
        };
        let Some(mut ch) = ch else { return false };
        if shift {
            ch = ch.to_ascii_uppercase();
        }
        let Some(model) = self.model_mut(id) else { return false };
        if model.input.len() < 48 {
            model.input.push(ch);
        }
        true
    }

    fn text_enter(&mut self, id: usize) -> bool {
        let Some(model) = self.model_mut(id) else { return false };
        let line = core::mem::take(&mut model.input);
        if model.lines.len() >= 10 {
            model.lines.remove(0);
        }
        model.lines.push(format!("ferrum:/# {}", line));
        if model.lines.len() >= 10 {
            model.lines.remove(0);
        }
        model.lines.push(String::from("ok: native ABI command queue is M1"));
        crate::dlog!("DESKTOP-TEXT-LINE id={} text=\"{}\"", id, line);
        true
    }

    fn text_backspace(&mut self, id: usize) -> bool {
        let Some(model) = self.model_mut(id) else { return false };
        model.input.pop();
        true
    }

    fn handle(&mut self, ev: Event) {
        match ev {
            Event::Output { width, height } => {
                // No output hotplug/scale in M1; record and keep the layers
                // at their initial size.
                crate::dlog!("DESKTOP-OUTPUT-CHANGE {}x{} (ignored)", width, height);
            }
            Event::PointerEnter { window, x, y } => {
                if let Some(id) = window {
                    if let Some(m) = self.model(id) {
                        crate::dlog!("DESKTOP-POINTER-ENTER name={} x={} y={}", m.kind.name(), x, y);
                    }
                }
            }
            Event::PanelButton { x, y, pressed } => {
                if !pressed {
                    return;
                }
                if LAUNCHER.contains(x, y) {
                    self.toggle_menu();
                    return;
                }
                if self.desktop.menu_open() {
                    self.close_menu();
                }
                if let Some(id) = self.taskbar_at(x, y) {
                    if let Some(m) = self.model(id) {
                        let name = m.kind.name();
                        if self.desktop.raise_window(id) {
                            crate::dlog!("DESKTOP-RAISE name={} id={} via=taskbar", name, id);
                        }
                    }
                }
            }
            Event::MenuButton { x, y, pressed } => {
                if !pressed {
                    return;
                }
                if let Some(kind) = self.menu_item_at(x, y) {
                    crate::dlog!("DESKTOP-MENU-CLICK item={}", kind.name());
                    self.close_menu();
                    self.open_model(kind);
                }
            }
            Event::BackgroundButton { pressed, .. } => {
                if pressed && self.desktop.menu_open() {
                    self.close_menu();
                }
            }
            Event::Button { window, pressed, .. } => {
                if pressed {
                    if self.desktop.menu_open() {
                        self.close_menu();
                    }
                    let _ = window;
                }
            }
            Event::Key { key, pressed, mods } => {
                if !pressed {
                    return;
                }
                let ctrl = mods & MOD_CTRL != 0;
                let alt = mods & MOD_ALT != 0;
                let meta = mods & 64 != 0;
                if key == KEY_F1 && !ctrl && !alt {
                    self.toggle_menu();
                    return;
                }
                if key == KEY_ESC {
                    self.close_menu();
                    return;
                }
                if meta && !ctrl {
                    match key {
                        2 => {
                            self.close_menu();
                            self.open_model(Kind::Clock);
                            crate::dlog!("DESKTOP-SHORTCUT key=meta-1 action=clock");
                            return;
                        }
                        3 => {
                            self.close_menu();
                            self.open_model(Kind::Text);
                            crate::dlog!("DESKTOP-SHORTCUT key=meta-2 action=text");
                            return;
                        }
                        4 => {
                            self.close_menu();
                            self.open_model(Kind::About);
                            crate::dlog!("DESKTOP-SHORTCUT key=meta-3 action=about");
                            return;
                        }
                        KEY_W => {
                            if let Some(id) = self.desktop.focused_window() {
                                self.close_model(id);
                                crate::dlog!("DESKTOP-SHORTCUT key=meta-w action=close");
                            }
                            return;
                        }
                        KEY_Q => {
                            self.quit = true;
                            self.quit_reason = "meta-q";
                            crate::dlog!("DESKTOP-SHORTCUT key=meta-q action=quit");
                            return;
                        }
                        KEY_TAB => {
                            self.cycle_focus();
                            crate::dlog!("DESKTOP-SHORTCUT key=meta-tab action=cycle");
                            return;
                        }
                        KEY_M => {
                            if let Some(id) = self.desktop.focused_window() {
                                if self.desktop.toggle_maximize(id) {
                                    crate::dlog!("DESKTOP-SHORTCUT key=meta-m action=maximize id={}", id);
                                }
                            }
                            return;
                        }
                        _ => {}
                    }
                }
                if let Some(id) = self.desktop.focused_window() {
                    if let Some(model) = self.model(id) {
                        if model.kind == Kind::Text && !ctrl && !alt && !meta {
                            let handled = match key {
                                KEY_ENTER => self.text_enter(id),
                                KEY_BACKSPACE => self.text_backspace(id),
                                KEY_SPACE => self.text_key(id, key, mods),
                                _ => self.text_key(id, key, mods),
                            };
                            if handled {
                                self.render_window(id);
                            }
                        }
                    }
                }
            }
            Event::Focus { window } => {
                self.render_panel();
                let ids: Vec<usize> = self.models.iter().map(|m| m.id).collect();
                for id in ids {
                    self.render_window(id);
                }
                if let Some(id) = window {
                    if let Some(m) = self.model(id) {
                        crate::dlog!("DESKTOP-FOCUS name={} id={}", m.kind.name(), id);
                    }
                } else {
                    crate::dlog!("DESKTOP-FOCUS name=none");
                }
            }
            Event::Configure { window, width, height, states } => {
                let name = self.model(window).map(|m| m.kind.name()).unwrap_or("?");
                crate::dlog!(
                    "DESKTOP-CONFIGURE id={} name={} w={} h={} states={}",
                    window, name, width, height, states
                );
                if self.desktop.resize_window(window, width, height) {
                    self.render_window(window);
                    self.render_panel();
                }
            }
            Event::Close { window } => {
                self.close_model(window);
            }
            Event::Drag { window } => {
                if let Some(m) = self.model(window) {
                    crate::dlog!("DESKTOP-DRAG name={} id={} phase=start", m.kind.name(), window);
                }
            }
            Event::DragEnd { window } => {
                if let Some(m) = self.model(window) {
                    crate::dlog!("DESKTOP-DRAG name={} id={} phase=end", m.kind.name(), window);
                }
            }
            Event::Motion { .. } => {}
            Event::Error => {
                self.quit = true;
                self.quit_reason = "protocol-error";
            }
        }
    }

    fn tick(&mut self, force: bool) {
        let now = (crate::uptime() / 1000) as u64;
        let (clock, _) = clock_parts();
        if force || clock != self.last_clock {
            self.last_clock = clock;
            self.render_panel();
            let ids: Vec<(usize, Kind)> =
                self.models.iter().map(|m| (m.id, m.kind)).collect();
            for (id, kind) in ids {
                if kind == Kind::Clock || kind == Kind::About {
                    self.render_window(id);
                }
            }
        }
        if force || now != self.last_uptime_s {
            self.last_uptime_s = now;
            if let Some(model) = self.model_for_kind(Kind::About) {
                let id = model.id;
                self.render_window(id);
            }
        }
    }

    fn self_test(&mut self) -> i32 {
        // Wait until every window has received its first wl_buffer.release,
        // which proves the compositor consumed a shm buffer.  The headless
        // compositor path still releases buffers (there is no scanout).
        let deadline = (crate::uptime() + 8000) as u64;
        loop {
            let done = self
                .desktop
                .windows
                .iter()
                .all(|w| w.ready && w.released_once);
            if done {
                break;
            }
            if crate::uptime() > deadline {
                for w in self.desktop.windows.iter() {
                    crate::dlog!(
                        "DESKTOP-SELFTEST-DBG id={} ready={} released={} once={}",
                        w.id,
                        w.ready as u8,
                        w.released as u8,
                        w.released_once as u8
                    );
                }
                crate::dlog!("DESKTOP-FAIL selftest-timeout");
                return 1;
            }
            if !self.desktop.pump(50) {
                crate::dlog!("DESKTOP-FAIL selftest-pump");
                return 1;
            }
            let evs = self.desktop.take_events();
            for ev in evs {
                self.handle(ev);
            }
        }
        let (wins, bg, panel) = self.desktop.layering_stats();
        crate::dlog!(
            "DESKTOP-SELFTEST-OK windows={} background={} panel={} abi=native",
            wins, bg, panel
        );
        self.desktop.quit();
        0
    }

    fn run(&mut self) -> i32 {
        if self.self_test {
            return self.self_test();
        }
        loop {
            if !self.desktop.pump(100) {
                crate::dlog!("DESKTOP-FAIL pump");
                return 1;
            }
            let events = self.desktop.take_events();
            for ev in events {
                self.handle(ev);
                if self.quit {
                    break;
                }
            }
            if self.quit {
                break;
            }
            self.tick(false);
        }
        self.desktop.quit();
        crate::dlog!("DESKTOP-QUIT reason={} windows=0", self.quit_reason);
        0
    }
}

// ---------------------------------------------------------------------------
// wallpaper / panel content
// ---------------------------------------------------------------------------

fn draw_wallpaper(desktop: &mut Desktop) {
    let width = desktop.width;
    let height = desktop.height;
    desktop.render_background(|c| {
        // Vertical two-colour gradient with a subtle iron grid.  This is the
        // wallpaper layer itself, not the compositor's fallback background.
        for y in 0..height {
            let t = (y * 255 / height.max(1)) as u32;
            let r = 10 + t * 10 / 255;
            let g = 16 + t * 16 / 255;
            let b = 30 + t * 22 / 255;
            let base = (r << 16) | (g << 8) | b;
            c.fill(Rect::new(0, y, width, 1), base);
        }
        let mut x = 0;
        while x < width {
            c.fill(Rect::new(x, 0, 1, height), 0x1b2740);
            x += 64;
        }
        let mut y = 32;
        while y < height {
            c.fill(Rect::new(0, y, width, 1), 0x1a2438);
            y += 64;
        }
        // A large, low-contrast wordmark and an amber horizon line.
        c.text(
            width / 2 - Canvas::text_width("FERRUM", 3) / 2,
            height / 2 - 60,
            "FERRUM",
            0x2b3e60,
            3,
        );
        c.text_centered(
            width / 2,
            height / 2 + 10,
            "native ABI  |  wl_shm  |  xdg-shell",
            0x4b5f83,
            1,
        );
        c.fill(Rect::new(0, height - 56, width, 2), theme::ACCENT);
        c.fill(Rect::new(0, height - 54, width, 1), 0x6c4f22);
    });
}

// `TITLE_H` is re-exported for the test/doc layout contract.
pub const WINDOW_TITLE_H: i32 = TITLE_H;

pub fn run(path: &[u8], self_test: bool) -> i32 {
    let Some(mut shell) = Shell::new(path, self_test) else {
        return 1;
    };
    shell.run()
}
