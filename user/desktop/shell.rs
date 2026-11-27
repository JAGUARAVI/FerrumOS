//! FerrumOS native Wayland desktop shell — **Ferrum Nocturne**.
//!
//! The shell is a normal native-ABI Wayland client: a full-screen wallpaper
//! layer, a floating ARGB top bar, a floating bottom dock, a centred launcher
//! grid and real xdg toplevels for the demo applications.  It never opens
//! `/dev/fb0`, `/dev/dri/card0` or the GUI syscall; all pixels reach the
//! compositor through `wl_shm` buffers and all input arrives through
//! `wl_seat`.
//!
//! Everything visible is real content: the clock reads `SYS_TIME`, the
//! terminal is a real PTY running `/bin/sh`, About reads `/etc/version`, the
//! system monitor reads live `SYS_INFO` counters, and the cheatsheet documents
//! the actual key bindings handled below.  Workspaces are a bounded
//! client-side model: switching unmaps/remaps this client's xdg toplevels (no
//! workspace protocol exists).

#![allow(dead_code)]

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::term;
use crate::theme::{self, color, layout, radius, space};
use crate::toolkit::{Desktop, Event, FORMAT_ARGB8888, FORMAT_XRGB8888, TITLE_H};
use crate::ui::{Canvas, Rect};
use crate::widgets::{self, Icon};
use crate::settings;

const PANEL_H: i32 = layout::PANEL_H;
const BAR_H: i32 = layout::BAR_H;
const DOCK_H: i32 = layout::DOCK_LAYER_H;
const DOCK_BAR_H: i32 = layout::DOCK_BAR_H;
const DOCK_TILE: i32 = layout::DOCK_TILE;
const DOCK_GAP: i32 = layout::DOCK_GAP;

const LAUNCHER: Rect = Rect::new(10, 9, 34, 26);
const PILL_X0: i32 = 126;
const PILL_W: i32 = 26;
const PILL_GAP: i32 = 4;
const PILL_Y: i32 = 10;
const PILL_H: i32 = 24;
const TASKBAR_X0: i32 = 284;

const KEY_ESC: u32 = 1;
const KEY_BACKSPACE: u32 = 14;
const KEY_TAB: u32 = 15;
const KEY_Q: u32 = 16;
const KEY_W: u32 = 17;
const KEY_T: u32 = 20;
const KEY_ENTER: u32 = 28;
const KEY_A: u32 = 30;
const KEY_S: u32 = 31;
const KEY_B: u32 = 48;
const KEY_C: u32 = 46;
const KEY_X: u32 = 45;
const KEY_N: u32 = 49;
const KEY_V: u32 = 47;
const KEY_M: u32 = 50;
const KEY_COMMA: u32 = 51;
const KEY_SLASH: u32 = 53;
const KEY_SPACE: u32 = 57;
const KEY_F1: u32 = 59;
/// Super+F opens Firefox.  The keybind sheet and the tile already advertised
/// it, but no arm handled the key, so pressing it did nothing.
const KEY_F: u32 = 33;
const KEY_HOME: u32 = 102;
const KEY_UP: u32 = 103;
const KEY_PAGEUP: u32 = 104;
const KEY_LEFT: u32 = 105;
const KEY_RIGHT: u32 = 106;
const KEY_END: u32 = 107;
const KEY_DOWN: u32 = 108;
const KEY_PAGEDOWN: u32 = 109;
const KEY_INSERT: u32 = 110;
const KEY_DELETE: u32 = 111;

const MOD_SHIFT: u32 = 1;
const MOD_CTRL: u32 = 4;
const MOD_ALT: u32 = 8;
const MOD_META: u32 = 64;

const WORKSPACES: u8 = 5;
const MAX_NOTE_TEXT: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Clock,
    Text,
    About,
    System,
    Cheats,
    Notes,
    Settings,
    Browser,
    /// Real Firefox through the Linux ABI; only offered when installed.
    Firefox,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Clock => "clock",
            Kind::Text => "text",
            Kind::About => "about",
            Kind::System => "system",
            Kind::Cheats => "cheats",
            Kind::Notes => "notes",
            Kind::Settings => "settings",
            Kind::Browser => "browser",
            Kind::Firefox => "firefox",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Kind::Clock => "Clock",
            Kind::Text => "Ferrum Terminal",
            Kind::About => "About FerrumOS",
            Kind::System => "System Monitor",
            Kind::Cheats => "Keybindings",
            Kind::Notes => "Clipboard Notes",
            Kind::Settings => settings::TITLE,
            Kind::Browser => "Ferrum Browser",
            Kind::Firefox => "Firefox 160 (Linux ABI)",
        }
    }

    fn short(self) -> &'static str {
        match self {
            Kind::Clock => "CLOCK",
            Kind::Text => "TERM",
            Kind::About => "ABOUT",
            Kind::System => "SYSTEM",
            Kind::Cheats => "KEYS",
            Kind::Notes => "NOTES",
            Kind::Settings => "SET",
            Kind::Browser => "WEB",
            Kind::Firefox => "FF",
        }
    }

    fn app_id(self) -> &'static str {
        match self {
            Kind::Clock => "ferrum.clock",
            Kind::Text => "ferrum.text",
            Kind::About => "ferrum.about",
            Kind::System => "ferrum.system",
            Kind::Cheats => "ferrum.cheats",
            Kind::Notes => "ferrum.notes",
            Kind::Settings => settings::APP_ID,
            Kind::Browser => "ferrum.browser",
            Kind::Firefox => "firefox",
        }
    }

    fn size(self) -> (i32, i32) {
        match self {
            Kind::Clock => (320, 214),
            Kind::Text => (520, 330),
            Kind::About => (430, 286),
            Kind::System => (450, 300),
            Kind::Cheats => (520, 510),
            Kind::Notes => (500, 230),
            Kind::Settings => (settings::BODY_W, settings::BODY_H),
            // The browser is an external xdg toplevel on the same compositor.
            Kind::Browser => (960, 640),
            Kind::Firefox => (1100, 800),
        }
    }

    fn icon(self) -> Icon {
        match self {
            Kind::Clock => Icon::Clock,
            Kind::Text => Icon::Terminal,
            Kind::About => Icon::Info,
            Kind::System => Icon::Monitor,
            Kind::Cheats => Icon::Keyboard,
            Kind::Notes => Icon::Info,
            Kind::Settings => Icon::Settings,
            Kind::Browser => Icon::Browser,
            Kind::Firefox => Icon::Browser,
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Kind::Clock => "Super C",
            Kind::Text => "Super Return",
            Kind::About => "Super A",
            Kind::System => "Super S",
            Kind::Cheats => "Super /",
            Kind::Notes => "Super N",
            Kind::Settings => "Super ,",
            Kind::Browser => "Super B",
            Kind::Firefox => "Super F",
        }
    }

    fn menu_title(self) -> &'static str {
        match self {
            Kind::Clock => "Clock",
            Kind::Text => "Terminal",
            Kind::About => "About",
            Kind::System => "System",
            Kind::Cheats => "Keybindings",
            Kind::Notes => "Notes",
            Kind::Settings => "Settings",
            Kind::Browser => "Browser",
            Kind::Firefox => "Firefox",
        }
    }

    fn accent(self) -> u32 {
        theme::app_accent(self.app_id())
    }
}

const MENU_APPS: [Kind; 8] = [
    Kind::Clock,
    Kind::Text,
    Kind::About,
    Kind::System,
    Kind::Cheats,
    Kind::Notes,
    Kind::Settings,
    Kind::Browser,
];

/// Launcher tiles in draw order.  Firefox is appended only when the bundle is
/// installed, so the base desktop keeps its exact eight-tile pixel contract.
fn menu_apps() -> Vec<Kind> {
    let mut apps = MENU_APPS.to_vec();
    if Shell::firefox_installed() {
        apps.push(Kind::Firefox);
    }
    apps
}
const DOCK_APPS: [Kind; 7] = [
    Kind::Text,
    Kind::Clock,
    Kind::About,
    Kind::System,
    Kind::Cheats,
    Kind::Notes,
    Kind::Browser,
];

struct Model {
    id: usize,
    kind: Kind,
    workspace: u8,
    input: String,
    lines: Vec<String>,
    /// Real PTY-backed shell for `Kind::Text`; `None` for the other widgets.
    term: Option<term::Term>,
    /// Single-line text buffer, caret and selection anchor for `Kind::Notes`.
    /// The clipboard is exchanged through wl_data_device, not this state.
    note: String,
    note_caret: usize,
    note_anchor: Option<usize>,
    note_status: String,
}

pub struct Shell {
    desktop: Desktop,
    models: Vec<Model>,
    panel_hits: Vec<(usize, Rect)>,
    dock_hits: Vec<(Kind, Rect)>,
    workspace_hits: Vec<(u8, Rect)>,
    workspace: u8,
    last_clock: String,
    last_uptime_s: u64,
    menu_rect: Rect,
    focus_dirty: bool,
    last_focus: Option<usize>,
    quit: bool,
    quit_reason: &'static str,
    self_test: bool,
    /// Compositor socket passed to the external browser client.
    socket: Vec<u8>,
    /// External `/bin/browser` child (not a shell-owned Model).
    browser_pid: Option<u32>,
    firefox_pid: Option<u32>,
    /// Text window that received a mouse press for an app that enabled
    /// pointer reporting; drag motion is forwarded only while it is set.
    term_mouse_down: Option<usize>,
    /// Stateful Settings application; at most one Settings window exists.
    settings: Option<settings::SettingsApp>,
    /// Theme value read from the shared store at startup (for the log).
    stored_theme: String,
    theme_mapped: bool,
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

fn info_or_zero() -> crate::SysInfo {
    let mut info = crate::SysInfo::zeroed();
    let _ = crate::info(&mut info);
    info
}

fn human_uptime(ms: u64) -> String {
    let s = ms / 1000;
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let sec = s % 60;
    if h > 0 {
        format!("{}h {:02}m", h, m)
    } else if m > 0 {
        format!("{}m {:02}s", m, sec)
    } else {
        format!("{}s", sec)
    }
    .to_string()
}

fn draw_lines(canvas: &mut Canvas, x: i32, y: i32, line_h: i32, lines: &[String], color: u32) {
    let mut cy = y;
    for line in lines {
        canvas.text_clipped(x, cy, line, canvas.clip().w - 8, color, 1);
        cy += line_h;
    }
}

fn bar_rect(width: i32) -> Rect {
    Rect::new(layout::BAR_X, layout::BAR_Y, width - layout::BAR_X * 2, BAR_H)
}

fn pill_rect(n: u8) -> Rect {
    Rect::new(
        PILL_X0 + (n as i32 - 1) * (PILL_W + PILL_GAP),
        PILL_Y,
        PILL_W,
        PILL_H,
    )
}

fn menu_rect(width: i32, height: i32) -> Rect {
    let mw = layout::MENU_W.min(width - 48);
    let mh = layout::MENU_H.min(height - 96);
    Rect::new((width - mw) / 2, (height - mh) / 2, mw, mh)
}

fn menu_item_rect(menu: Rect, idx: usize) -> Rect {
    Rect::new(
        menu.x + 20 + (idx as i32 % 3) * (layout::MENU_TILE_W + layout::MENU_GAP),
        menu.y + 66 + (idx as i32 / 3) * (layout::MENU_TILE_H + layout::MENU_GAP),
        layout::MENU_TILE_W,
        layout::MENU_TILE_H,
    )
}

fn dock_bar(width: i32) -> Rect {
    let w = DOCK_APPS.len() as i32 * DOCK_TILE
        + (DOCK_APPS.len() as i32 - 1) * DOCK_GAP
        + 24;
    Rect::new((width - w) / 2, layout::DOCK_BAR_Y, w, DOCK_BAR_H)
}

fn dock_tile_rects(width: i32) -> [Rect; 7] {
    let bar = dock_bar(width);
    let mut out = [Rect::empty(); 7];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = Rect::new(
            bar.x + 12 + i as i32 * (DOCK_TILE + DOCK_GAP),
            bar.y + 6,
            DOCK_TILE,
            DOCK_TILE,
        );
    }
    out
}

/// Encode one evdev key for the PTY.  `buf` must be at least 8 bytes; returns
/// the number of bytes written, or 0 for a key we do not send.
pub(crate) fn term_key_bytes(key: u32, mods: u32, buf: &mut [u8; 8]) -> usize {
    let shift = mods & MOD_SHIFT != 0;
    let ctrl = mods & MOD_CTRL != 0;
    let alt = mods & MOD_ALT != 0;
    let seq: &[u8] = match key {
        KEY_ENTER => b"\r",
        KEY_BACKSPACE => b"\x7f",
        KEY_TAB => if shift { b"\x1b[Z" } else { b"\t" },
        KEY_ESC => b"\x1b",
        KEY_UP => b"\x1b[A",
        KEY_DOWN => b"\x1b[B",
        KEY_RIGHT => b"\x1b[C",
        KEY_LEFT => b"\x1b[D",
        KEY_HOME => b"\x1b[H",
        KEY_END => b"\x1b[F",
        KEY_INSERT => b"\x1b[2~",
        KEY_DELETE => b"\x1b[3~",
        KEY_PAGEUP => b"\x1b[5~",
        KEY_PAGEDOWN => b"\x1b[6~",
        _ => {
            // Printable map by evdev code; Ctrl folds letters to 0x01..0x1a.
            let (plain, shifted) = match key {
                2 => ('1', '!'), 3 => ('2', '@'), 4 => ('3', '#'), 5 => ('4', '$'),
                6 => ('5', '%'), 7 => ('6', '^'), 8 => ('7', '&'), 9 => ('8', '*'),
                10 => ('9', '('), 11 => ('0', ')'),
                12 => ('-', '_'), 13 => ('=', '+'),
                16 => ('q', 'Q'), 17 => ('w', 'W'), 18 => ('e', 'E'), 19 => ('r', 'R'),
                20 => ('t', 'T'), 21 => ('y', 'Y'), 22 => ('u', 'U'), 23 => ('i', 'I'),
                24 => ('o', 'O'), 25 => ('p', 'P'),
                26 => ('[', '{'), 27 => (']', '}'),
                30 => ('a', 'A'), 31 => ('s', 'S'), 32 => ('d', 'D'), 33 => ('f', 'F'),
                34 => ('g', 'G'), 35 => ('h', 'H'), 36 => ('j', 'J'), 37 => ('k', 'K'),
                38 => ('l', 'L'), 39 => (';', ':'), 40 => ('\'', '"'),
                41 => ('`', '~'), 43 => ('\\', '|'),
                44 => ('z', 'Z'), 45 => ('x', 'X'), 46 => ('c', 'C'), 47 => ('v', 'V'),
                48 => ('b', 'B'), 49 => ('n', 'N'), 50 => ('m', 'M'),
                51 => (',', '<'), 52 => ('.', '>'), 53 => ('/', '?'),
                57 => (' ', ' '),
                _ => return 0,
            };
            let ch = if shift { shifted } else { plain };
            if ctrl && ch.is_ascii_alphabetic() {
                buf[0] = (ch.to_ascii_lowercase() as u8) & 0x1f;
                return 1;
            }
            if ctrl && ch == ' ' {
                buf[0] = 0;
                return 1;
            }
            if alt {
                buf[0] = 0x1b;
                buf[1] = ch as u8;
                return 2;
            }
            buf[0] = ch as u8;
            return 1;
        }
    };
    let mut n = seq.len().min(buf.len());
    buf[..n].copy_from_slice(&seq[..n]);
    if alt && n + 1 < buf.len() {
        // Alt+special sends ESC ESC <seq>, matching xterm's metaSendsEscape.
        for i in (0..n).rev() {
            buf[i + 1] = buf[i];
        }
        buf[0] = 0x1b;
        n += 1;
    }
    n
}

fn note_selection(caret: usize, anchor: Option<usize>) -> (usize, usize) {
    match anchor {
        Some(a) if a != caret => (a.min(caret), a.max(caret)),
        _ => (caret, caret),
    }
}

fn note_escape(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push('?'),
            c => out.push(c),
        }
    }
    out
}

impl Shell {
    fn new(path: &[u8], self_test: bool) -> Option<Shell> {
        // Load the persisted theme and palette before the wallpaper, bar and
        // dock are first painted.  Unknown store values are kept verbatim in
        // the log but fall back to the default palette explicitly.
        let load = crate::load_settings();
        let stored_theme = core::str::from_utf8(load.settings.theme())
            .unwrap_or("?")
            .to_string();
        let mapped = theme::variant_for(load.settings.theme());
        theme::set_variant(mapped.unwrap_or(0));
        let mut desktop = Desktop::new(path)?;
        if !desktop.create_background(FORMAT_XRGB8888) {
            crate::dlog!("DESKTOP-FAIL background");
            return None;
        }
        draw_wallpaper(&mut desktop);
        // The bar and dock are ARGB role-less layers: transparent outside
        // their floating rounded bodies, so the wallpaper shows through.
        if !desktop.create_panel(PANEL_H, FORMAT_ARGB8888) {
            crate::dlog!("DESKTOP-FAIL panel");
            return None;
        }
        if !desktop.create_dock(DOCK_H, FORMAT_ARGB8888) {
            crate::dlog!("DESKTOP-FAIL dock");
            return None;
        }
        let mut shell = Shell {
            desktop,
            models: Vec::new(),
            panel_hits: Vec::new(),
            dock_hits: Vec::new(),
            workspace_hits: Vec::new(),
            workspace: 1,
            last_clock: String::new(),
            last_uptime_s: u64::MAX,
            menu_rect: Rect::empty(),
            focus_dirty: false,
            last_focus: None,
            quit: false,
            quit_reason: "",
            self_test,
            socket: path.to_vec(),
            browser_pid: None,
            firefox_pid: None,
            term_mouse_down: None,
            settings: None,
            stored_theme,
            theme_mapped: mapped.is_some(),
        };
        shell.render_panel();
        shell.render_dock();
        // Create the larger terminal first, then the Clock on top: both demo
        // windows stay readable in the initial cascade.
        shell.open_model(Kind::Text);
        shell.open_model(Kind::Clock);
        // Process the configure/focus events generated while the initial
        // toplevels mapped, so the first screenshot has the right highlights.
        for _ in 0..3 {
            let _ = shell.desktop.pump(20);
            let evs = shell.desktop.take_events();
            for ev in evs {
                shell.handle(ev);
            }
        }
        shell.flush_focus();
        shell.tick(true);
        shell.log_layout();
        crate::dlog!(
            "DESKTOP-THEME name={} accent=0x{:06x} surface=0x{:06x} text=0x{:06x} radius={} spacing={} stored=\"{}\" mapped={}",
            theme::name(),
            theme::accent(),
            theme::surface0(),
            color::TEXT,
            radius::MD,
            space::MD,
            shell.stored_theme,
            shell.theme_mapped as u8
        );
        crate::dlog!(
            "DESKTOP-LAYOUT w={} h={} panel_h={} bar={},{},{},{} dock={},{},{},{} menu={},{},{},{}",
            shell.desktop.width,
            shell.desktop.height,
            PANEL_H,
            layout::BAR_X,
            layout::BAR_Y,
            shell.desktop.width - layout::BAR_X * 2,
            BAR_H,
            0,
            shell.desktop.height - DOCK_H,
            shell.desktop.width,
            DOCK_H,
            shell.menu_rect.x,
            shell.menu_rect.y,
            shell.menu_rect.w,
            shell.menu_rect.h
        );
        crate::dlog!(
            "DESKTOP-READY w={} h={} windows={} workspace={} theme={} abi=native protocol=xdg-shell+wl_shm",
            shell.desktop.width,
            shell.desktop.height,
            shell.models.len(),
            shell.workspace,
            theme::name()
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

    fn kind_open(&self, kind: Kind) -> bool {
        self.models.iter().any(|m| m.kind == kind)
    }

    fn workspace_occupied(&self, n: u8) -> bool {
        self.models.iter().any(|m| m.workspace == n)
    }

    fn focused_visible_model(&self) -> Option<&Model> {
        let fid = self.desktop.focused_window()?;
        self.models
            .iter()
            .find(|m| m.id == fid && m.workspace == self.workspace && m.id != usize::MAX)
            .filter(|m| self.desktop.window_mapped(m.id))
    }

    fn open_model(&mut self, kind: Kind) {
        if kind == Kind::Browser {
            self.launch_browser();
            return;
        }
        if kind == Kind::Firefox {
            self.launch_firefox();
            return;
        }
        if let Some(existing) = self.model_for_kind(kind) {
            let (id, ws) = (existing.id, existing.workspace);
            if ws != self.workspace {
                self.last_focus = Some(id);
                self.switch_workspace(ws);
            } else if self.desktop.raise_window(id) {
                self.last_focus = Some(id);
                crate::dlog!("DESKTOP-RAISE name={} id={} via=remap", kind.name(), id);
            }
            return;
        }
        let (w, h) = kind.size();
        let Some(id) = self.desktop.new_window(kind.title(), kind.app_id(), w, h) else {
            crate::dlog!("DESKTOP-FAIL launch name={}", kind.name());
            return;
        };
        let mut term = None;
        if kind == Kind::Text {
            let (cols, rows) = term::geometry(w, h);
            term = term::Term::spawn(cols, rows);
            if term.is_none() {
                crate::dlog!("DESKTOP-TERM-FAIL launch name={}", kind.name());
            }
        }
        if kind == Kind::Settings {
            self.settings = Some(settings::SettingsApp::new());
        }
        self.models.push(Model {
            id,
            kind,
            workspace: self.workspace,
            input: String::new(),
            lines: Vec::new(),
            term,
            note: String::new(),
            note_caret: 0,
            note_anchor: None,
            note_status: String::from("empty"),
        });
        self.last_focus = Some(id);
        self.render_window(id);
        self.render_panel();
        self.render_dock();
        self.log_taskbar();
        crate::dlog!(
            "DESKTOP-LAUNCH name={} id={} windows={} workspace={}",
            kind.name(),
            id,
            self.models.len(),
            self.workspace
        );
        if kind == Kind::Settings {
            if let Some(app) = self.settings.as_mut() {
                app.log_open(id);
            }
        }
    }

    /// Launch the native browser as an external xdg toplevel on the same
    /// compositor.  It is not a shell Model: the shell has no foreign-toplevel
    /// protocol, so the browser owns its window, input and close lifecycle.
    /// The child is reaped non-blocking and its exit is logged.
    fn launch_browser(&mut self) {
        if let Some(pid) = self.browser_pid {
            crate::dlog!("DESKTOP-BROWSER-FOCUS pid={} already-running=1", pid);
            return;
        }
        let sock = self.socket.clone();
        let mut env = Vec::new();
        env.extend_from_slice(b"FERRUM_WAYLAND=");
        env.extend_from_slice(&sock);
        let envs: [&[u8]; 1] = [&env];
        let argv: [&[u8]; 4] = [b"browser", b"--wayland", &sock, b"about:ferrum"];
        // The Boa-linked browser is part of the embedded initrd; there is no
        // staged /disk variant and no Linux/ld.so fallback.
        let pid = crate::spawn_ex(b"/bin/browser", &argv, &envs, -1, -1, -1);
        if pid > 0 {
            self.browser_pid = Some(pid as u32);
            crate::dlog!(
                "DESKTOP-BROWSER-SPAWN pid={} path=/bin/browser socket={} app_id=ferrum.browser",
                pid,
                core::str::from_utf8(&sock).unwrap_or("")
            );
        } else {
            crate::dlog!("DESKTOP-FAIL browser-spawn errno={}", pid);
        }
    }

    /// True when the real Firefox bundle is staged at `/disk/firefox`.
    fn firefox_installed() -> bool {
        let mut meta = crate::FsMeta::zeroed();
        // SYS_STAT_META kind: 0 file, 1 directory, 2 symlink, 3 other.
        // Testing `== 1` matched a *directory*, so this was false on every
        // image and the launcher tile never appeared.
        crate::stat_meta(b"/disk/firefox/firefox-bin", &mut meta) >= 0
            && meta.kind == 0
            && meta.size > 0
    }

    /// Launch the real Firefox as an external Linux-ABI xdg toplevel.
    ///
    /// `moz-launch` sets the Wayland environment and execs `firefox-bin`; it
    /// deliberately does not contain "firefox" in its own path so the kernel's
    /// `firefox_env()` headless override does not match it.  Only offered on
    /// images that actually carry the bundle (the combined desktop image).
    fn launch_firefox(&mut self) {
        if let Some(pid) = self.firefox_pid {
            crate::dlog!("DESKTOP-FIREFOX-FOCUS pid={} already-running=1", pid);
            return;
        }
        let sock = self.socket.clone();
        let mut env: Vec<u8> = Vec::new();
        env.extend_from_slice(b"XDG_RUNTIME_DIR=");
        env.extend_from_slice(&sock);
        let args: [&[u8]; 9] = [
            b"moz-launch",
            b"/disk/firefox/firefox-bin",
            b"--no-remote",
            b"--width",
            b"1024",
            b"--height",
            b"720",
            b"--profile",
            b"/disk/firefox-profile/default",
        ];
        let argv: Vec<crate::ExecString> = args
            .iter()
            .map(|a| crate::ExecString { ptr: a.as_ptr() as usize, len: a.len() })
            .collect();
        let envs: [crate::ExecString; 1] = [crate::ExecString {
            ptr: env.as_ptr() as usize,
            len: env.len(),
        }];
        // /bin/moz-launch does not exist: the initrd carries only the
        // freestanding native programs.  moz-launch is injected into FFS2 by
        // the image builder, so the guest path is /disk/bin/moz-launch.
        let pid = crate::spawn_linux(b"/disk/bin/moz-launch", &argv, &envs, -1, -1, -1);
        if pid > 0 {
            self.firefox_pid = Some(pid as u32);
            crate::dlog!(
                "DESKTOP-FIREFOX-SPAWN pid={} path=/disk/bin/moz-launch socket={} app_id=firefox",
                pid,
                core::str::from_utf8(&sock).unwrap_or("")
            );
        } else {
            crate::dlog!("DESKTOP-FAIL firefox-spawn errno={}", pid);
        }
    }

    fn activate_model(&mut self, kind: Kind) {
        if let Some(existing) = self.model_for_kind(kind) {
            let (id, ws) = (existing.id, existing.workspace);
            if ws != self.workspace {
                self.last_focus = Some(id);
                self.switch_workspace(ws);
            } else if !self.desktop.raise_window(id) {
                crate::dlog!("DESKTOP-FAIL raise name={}", kind.name());
            } else {
                self.last_focus = Some(id);
                crate::dlog!("DESKTOP-RAISE name={} id={} via=activate", kind.name(), id);
            }
            self.render_dock();
        } else {
            self.open_model(kind);
        }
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
        if let Some(t) = self.models[pos].term.as_mut() {
            t.close();
        }
        self.models.remove(pos);
        if kind == Kind::Settings {
            self.settings = None;
        }
        self.render_panel();
        self.render_dock();
        self.log_taskbar();
        crate::dlog!(
            "DESKTOP-CLOSE name={} id={} windows={}",
            kind.name(),
            id,
            self.models.len()
        );
    }

    fn switch_workspace(&mut self, n: u8) {
        if n == 0 || n > WORKSPACES || n == self.workspace {
            return;
        }
        self.close_menu();
        self.workspace = n;
        let mut hidden = 0;
        let mut to_map: Vec<usize> = Vec::new();
        let ids: Vec<(usize, u8)> = self.models.iter().map(|m| (m.id, m.workspace)).collect();
        for (id, ws) in ids.iter() {
            if *ws != n {
                if self.desktop.window_mapped(*id) && self.desktop.unmap_window(*id) {
                    hidden += 1;
                }
            } else {
                to_map.push(*id);
            }
        }
        // Map the window that had keyboard focus last, so it gets focus and
        // the highest z within the remapped set.  Clicking a workspace pill
        // moves compositor keyboard focus to the role-less panel first; track
        // the last *window* focus separately instead of trusting the focus at
        // the instant of the click.
        let target = self
            .last_focus
            .filter(|id| to_map.iter().any(|m| m == id))
            .or_else(|| to_map.last().copied());
        if let Some(f) = target {
            self.last_focus = Some(f);
            if let Some(pos) = to_map.iter().position(|id| *id == f) {
                let id = to_map.remove(pos);
                to_map.push(id);
            }
        }
        let mut mapped = 0;
        for id in to_map.iter() {
            if self.desktop.map_window(*id) {
                mapped += 1;
            }
        }
        // Let the compositor deliver the focus burst caused by the panel
        // click and the remap, then do one protocol-clean remap raise of the
        // remembered window.  A workspace pill click focuses the role-less
        // panel before the windows exist, so without this final raise the
        // restored workspace can end with an inactive titlebar even though
        // its windows are mapped.
        if let Some(target) = target {
            if self.desktop.window_mapped(target) && self.desktop.raise_window(target) {
                if let Some(m) = self.model(target) {
                    crate::dlog!(
                        "DESKTOP-RAISE name={} id={} via=workspace",
                        m.kind.name(),
                        target
                    );
                }
            }
        }
        let visible_ids: Vec<usize> = self
            .models
            .iter()
            .filter(|m| m.workspace == n)
            .map(|m| m.id)
            .collect();
        for id in visible_ids {
            self.render_window(id);
        }
        self.render_panel();
        self.render_dock();
        self.log_layout();
        crate::dlog!(
            "DESKTOP-WORKSPACE n={} visible={} hidden={} windows={} target={}",
            n,
            mapped,
            hidden,
            self.models.len(),
            target
                .and_then(|id| self.model(id).map(|m| m.kind.name()))
                .unwrap_or("none")
        );
    }

    fn render_window(&mut self, id: usize) {
        let Some(pos) = self.models.iter().position(|m| m.id == id) else {
            return;
        };
        let kind = self.models[pos].kind;
        let input = self.models[pos].input.clone();
        let lines = self.models[pos].lines.clone();
        let note = self.models[pos].note.clone();
        let note_caret = self.models[pos].note_caret;
        let note_anchor = self.models[pos].note_anchor;
        let note_status = self.models[pos].note_status.clone();
        let term_view = self.models[pos].term.as_ref().map(|t| {
            (
                t.visible(),
                t.cursor(),
                t.cursor_visible,
                t.exited,
                t.at_bottom(),
                t.cols,
                t.rows,
                t.pid(),
                t.scroll_indicator(),
                t.scrolled(),
            )
        });
        let (clock, date) = clock_parts();
        let info = info_or_zero();
        let version = read_file(b"/etc/version", 256).unwrap_or_else(|| String::from("FerrumOS"));
        let uptime = info.uptime_ms / 1000;
        let out_w = self.desktop.width;
        let out_h = self.desktop.height;
        self.desktop.render_window(id, |c| {
            let clip = c.clip();
            match kind {
                Kind::Clock => {
                    c.fill(clip, color::CLOCK_BG);
                    c.text_centered(
                        clip.x + clip.w / 2,
                        clip.y + 18,
                        &clock,
                        color::TEXT,
                        theme::type_scale::DISPLAY,
                    );
                    c.text_centered(
                        clip.x + clip.w / 2,
                        clip.y + 78,
                        &date,
                        color::SUBTEXT,
                        theme::type_scale::BODY,
                    );
                    widgets::separator(c, clip.x + 20, clip.y + 104, clip.w - 40);
                    let stats = format!(
                        "uptime {}   tasks {}   {} MiB free",
                        human_uptime(info.uptime_ms),
                        info.tasks,
                        info.free_mem / (1024 * 1024)
                    );
                    c.text_centered(
                        clip.x + clip.w / 2,
                        clip.y + 118,
                        &stats,
                        color::MUTED,
                        1,
                    );
                    c.text_centered(
                        clip.x + clip.w / 2,
                        clip.y + 142,
                        "native ABI  |  wl_shm  |  xdg-shell",
                        color::FAINT,
                        1,
                    );
                }
                Kind::Text => {
                    c.fill(clip, color::TEXT_BG);
                    let status = Rect::new(clip.x, clip.bottom() - 24, clip.w, 24);
                    match term_view.as_ref() {
                        Some((rows, (cx, cy), cur_vis, exited, at_bottom, cols, nrows, pid, indicator, scrolled)) => {
                            let x0 = clip.x + 8;
                            let y0 = clip.y + 8;
                            for (ry, row) in rows.iter().enumerate() {
                                let py = y0 + ry as i32 * term::CELL_H;
                                if py + term::CELL_H > status.y {
                                    break;
                                }
                                let mut run = 0usize;
                                while run < row.len() {
                                    let bg = row[run].bg;
                                    let mut end = run + 1;
                                    while end < row.len() && row[end].bg == bg {
                                        end += 1;
                                    }
                                    if let Some(col) = term::bg_color(&row[run]) {
                                        c.fill(
                                            Rect::new(
                                                x0 + run as i32 * term::CELL_W,
                                                py,
                                                (end - run) as i32 * term::CELL_W,
                                                term::CELL_H,
                                            ),
                                            col,
                                        );
                                    }
                                    run = end;
                                }
                                for (rx, cell) in row.iter().enumerate() {
                                    let px = x0 + rx as i32 * term::CELL_W;
                                    if px + term::CELL_W > clip.right() - 4 {
                                        break;
                                    }
                                    if cell.ch == b' ' && cell.bg == term::BG_DEFAULT {
                                        continue;
                                    }
                                    c.glyph(px, py, cell.ch, term::fg_color(cell), 1);
                                }
                            }
                            if *cur_vis && *at_bottom && exited.is_none() {
                                let px = x0 + *cx as i32 * term::CELL_W;
                                let py = y0 + *cy as i32 * term::CELL_H;
                                if py + term::CELL_H <= status.y {
                                    c.fill(Rect::new(px, py, term::CELL_W, term::CELL_H), color::ACCENT);
                                    if let Some(cell) = rows.get(*cy).and_then(|r| r.get(*cx)) {
                                        c.glyph(px, py, cell.ch, color::TEXT_BG, 1);
                                    }
                                }
                            }
                            c.fill(status, color::STATUS_BG);
                            c.fill(Rect::new(status.x, status.y, status.w, 1), color::GREEN);
                            let label = match exited {
                                Some(st) => format!("sh exited status={}  |  Enter respawns", st),
                                None => format!("sh pid={}  |  {}x{}  |  native PTY", pid, cols, nrows),
                            };
                            c.text_clipped(status.x + 10, status.y + 4, &label, status.w - 190, color::GREEN, 1);
                            // The position indicator is the only cue that the
                            // viewport has left the prompt; draw it in the
                            // accent colour so a scrolled-back terminal is
                            // unmistakable next to the live screen.
                            if *scrolled {
                                c.text(
                                    status.right() - 168,
                                    status.y + 4,
                                    indicator,
                                    color::ACCENT,
                                    1,
                                );
                            }
                            c.text(
                                status.right() - 52,
                                status.y + 4,
                                if *at_bottom { "live" } else { "history" },
                                color::MUTED,
                                1,
                            );
                        }
                        None => {
                            c.text(clip.x + 8, clip.y + 8, "terminal unavailable: PTY spawn failed", color::TEXT, 1);
                            c.text(clip.x + 8, clip.y + 28, "see DESKTOP-TERM-FAIL on the serial log", color::MUTED, 1);
                            c.fill(status, color::STATUS_BG);
                        }
                    }
                }
                Kind::About => {
                    c.fill(clip, color::ABOUT_BG);
                    let logo = Rect::new(clip.x + 16, clip.y + 16, 42, 42);
                    c.round_rect(logo, 12, color::SURFACE2);
                    widgets::icon(
                        c,
                        logo.x + logo.w / 2,
                        logo.y + logo.h / 2,
                        24,
                        Icon::Info,
                        color::LAVENDER,
                    );
                    c.text(clip.x + 70, clip.y + 18, "FERRUM OS", color::TEXT, 1);
                    c.text(clip.x + 70, clip.y + 38, &version, color::LAVENDER, 1);
                    widgets::separator(c, clip.x + 16, clip.y + 72, clip.w - 32);
                    let rows = [
                        ("ABI", String::from("native / int 0x80")),
                        ("Compositor", String::from("wl_shm + xdg-shell")),
                        ("Display", format!("{}x{} CPU composite", out_w, out_h)),
                        ("Tasks", format!("{}", info.tasks)),
                        (
                            "Memory",
                            format!(
                                "{} / {} MiB",
                                info.used_mem / (1024 * 1024),
                                info.total_mem / (1024 * 1024)
                            ),
                        ),
                        ("Uptime", human_uptime(info.uptime_ms)),
                        ("Clock", format!("{} {}", date, clock)),
                    ];
                    let mut y = clip.y + 84;
                    for (k, v) in rows.iter() {
                        widgets::row(c, clip.x + 16, y, clip.w - 32, k, v, color::TEXT);
                        y += 20;
                    }
                    c.text(
                        clip.x + 16,
                        clip.bottom() - 24,
                        "CPU-only | no GPU/EGL | text clipboard M1",
                        color::FAINT,
                        1,
                    );
                }
                Kind::System => {
                    c.fill(clip, color::SYSTEM_BG);
                    c.text_tracked(
                        clip.x + 16,
                        clip.y + 14,
                        "SYSTEM MONITOR",
                        color::CYAN,
                        1,
                        1,
                    );
                    c.text(
                        clip.x + 16,
                        clip.y + 34,
                        "live SYS_INFO counters",
                        color::MUTED,
                        1,
                    );
                    let pct = if info.total_mem > 0 {
                        ((info.used_mem * 100) / info.total_mem) as u32
                    } else {
                        0
                    };
                    let label = format!(
                        "Memory   {} / {} MiB   {}%",
                        info.used_mem / (1024 * 1024),
                        info.total_mem / (1024 * 1024),
                        pct
                    );
                    c.text(clip.x + 16, clip.y + 62, &label, color::TEXT, 1);
                    let meter = Rect::new(clip.x + 16, clip.y + 82, clip.w - 32, 12);
                    widgets::meter(c, meter, pct, color::CYAN, color::SURFACE1);
                    let rows = [
                        ("Tasks", format!("{}", info.tasks)),
                        ("CPUs", format!("{}", info.cpu_count)),
                        ("Uptime", human_uptime(info.uptime_ms)),
                        ("Display", format!("{}x{}", out_w, out_h)),
                        ("TSC", format!("{} MHz", info.tsc_hz / 1_000_000)),
                        ("ABI", String::from("native int 0x80")),
                        ("Renderer", String::from("CPU XRGB/ARGB, no GPU")),
                    ];
                    let mut y = clip.y + 108;
                    for (k, v) in rows.iter() {
                        widgets::row(c, clip.x + 16, y, clip.w - 32, k, v, color::TEXT);
                        y += 20;
                    }
                    crate::dlog!(
                        "DESKTOP-SYSMON tasks={} mem_used_mib={} mem_total_mib={} cpu={} uptime_s={} meter={},{},{},{}",
                        info.tasks,
                        info.used_mem / (1024 * 1024),
                        info.total_mem / (1024 * 1024),
                        info.cpu_count,
                        uptime,
                        meter.x,
                        meter.y,
                        meter.w,
                        meter.h
                    );
                }
                Kind::Cheats => {
                    c.fill(clip, color::CHEAT_BG);
                    c.text_tracked(
                        clip.x + 16,
                        clip.y + 14,
                        "KEYBINDINGS",
                        color::YELLOW,
                        1,
                        1,
                    );
                    c.text(
                        clip.x + 16,
                        clip.y + 34,
                        "Super = Meta. Notes: Ctrl+A/C/V select/copy/paste.",
                        color::MUTED,
                        1,
                    );
                    widgets::separator(c, clip.x + 16, clip.y + 56, clip.w - 32);
                    let rows: [(&str, &str); 17] = [
                        ("Super 1..5", "switch workspace"),
                        ("Super Return", "terminal"),
                        ("Super Space", "launcher grid"),
                        ("Super C", "clock"),
                        ("Super A", "about this system"),
                        ("Super S", "system monitor"),
                        ("Super ,", "settings"),
                        ("Super N", "clipboard notes"),
                        ("Super B", "native browser"),
                        ("Super /", "this cheatsheet"),
                        ("Super Tab", "cycle focus"),
                        ("Super Left", "snap left half"),
                        ("Super Right", "snap right half"),
                        ("Super Up", "maximize"),
                        ("Super Down", "restore floating"),
                        ("Super M", "maximize / restore"),
                        ("Super W/Q", "close / quit"),
                    ];
                    let mut y = clip.y + 66;
                    let mut first_key: Option<Rect> = None;
                    for (i, (key, desc)) in rows.iter().enumerate() {
                        let cap = Rect::new(clip.x + 16, y, 112, 20);
                        widgets::keycap(c, cap, key);
                        c.text(clip.x + 142, y + 2, desc, color::SUBTEXT, 1);
                        if i == 0 {
                            first_key = Some(cap);
                        }
                        y += 23;
                    }
                    if let Some(cap) = first_key {
                        crate::dlog!(
                            "DESKTOP-CHEAT rows={} keycap={},{},{},{}",
                            rows.len(),
                            cap.x,
                            cap.y,
                            cap.w,
                            cap.h
                        );
                    }
                }
                Kind::Browser => {
                    // Never a shell-owned window: the browser is an external
                    // xdg toplevel.  This arm only keeps the enum total.
                }
                Kind::Firefox => {
                    // External Linux-ABI toplevel; never shell-owned.
                }
                Kind::Settings => {
                    if let Some(app) = self.settings.as_mut() {
                        app.render(c);
                    }
                }
                Kind::Notes => {
                    c.fill(clip, color::NOTES_BG);
                    c.text_tracked(
                        clip.x + 16,
                        clip.y + 14,
                        "CLIPBOARD NOTES",
                        color::GREEN,
                        1,
                        1,
                    );
                    c.text(
                        clip.x + 16,
                        clip.y + 34,
                        "wl_data_device text selection | no DnD/images",
                        color::MUTED,
                        1,
                    );
                    widgets::separator(c, clip.x + 16, clip.y + 56, clip.w - 32);
                    let field = Rect::new(clip.x + 16, clip.y + 70, clip.w - 32, 40);
                    c.round_rect(field, radius::SM, color::SURFACE0);
                    c.stroke(field, color::BORDER_SOFT, 1);
                    let tx = field.x + 10;
                    let ty = field.y + 12;
                    let visible = ((field.w - 20) / 8).max(1) as usize;
                    let (sel_start, sel_end) = note_selection(note_caret, note_anchor);
                    let start = if note_caret >= visible { note_caret + 1 - visible } else { 0 };
                    let bytes = note.as_bytes();
                    for (i, &ch) in bytes.iter().enumerate().skip(start).take(visible) {
                        let gx = tx + (i - start) as i32 * 8;
                        if i >= sel_start && i < sel_end {
                            c.fill(
                                Rect::new(gx, ty - 1, 8, 18),
                                color::ACCENT_DIM,
                            );
                        }
                        if ch >= 0x20 && ch < 0x7f {
                            c.glyph(gx, ty, ch, color::TEXT, 1);
                        } else {
                            c.glyph(gx, ty, b'?', color::MUTED, 1);
                        }
                    }
                    if note_caret >= start && note_caret - start < visible {
                        let cx = tx + (note_caret - start) as i32 * 8;
                        c.fill(Rect::new(cx, ty - 1, 2, 18), color::GREEN);
                    }
                    c.text(
                        clip.x + 16,
                        field.bottom() + 16,
                        "Ctrl+A select all   Ctrl+C copy   Ctrl+V paste",
                        color::SUBTEXT,
                        1,
                    );
                    let status = if note_status.is_empty() {
                        String::from("clipboard: empty")
                    } else {
                        format!("clipboard: {}  |  {} chars", note_status, note.len())
                    };
                    c.text(clip.x + 16, field.bottom() + 38, &status, color::MUTED, 1);
                    let preview = if note.is_empty() {
                        String::from("type here; Super+N reopens this window")
                    } else {
                        format!("buffer=\"{}\"", note)
                    };
                    c.text_clipped(
                        clip.x + 16,
                        field.bottom() + 62,
                        &preview,
                        clip.w - 32,
                        color::FAINT,
                        1,
                    );
                    crate::dlog!(
                        "DESKTOP-NOTES-GEOM field={},{},{},{} caret={} sel={},{}",
                        field.x,
                        field.y,
                        field.w,
                        field.h,
                        note_caret,
                        sel_start,
                        sel_end
                    );
                }
            }
        });
    }

    fn taskbar_layout(&self, width: i32) -> Vec<(usize, Rect)> {
        let mut layout = Vec::new();
        let mut x = TASKBAR_X0;
        let max_x = width / 2 - 50;
        for m in self.models.iter().filter(|m| m.workspace == self.workspace) {
            let w = (Canvas::text_width(m.kind.short(), 1) + 18).clamp(44, 72);
            if x + w > max_x {
                break;
            }
            layout.push((m.id, Rect::new(x, 9, w, 26)));
            x += w + 4;
        }
        layout
    }

    fn render_panel(&mut self) {
        let width = self.desktop.width;
        let focused = self.desktop.focused_window();
        let (clock, date) = clock_parts();
        let hhmm = clock.get(0..5).unwrap_or("--:--").to_string();
        let info = info_or_zero();
        let menu_open = self.desktop.menu_open();
        let ws = self.workspace;
        let models: Vec<(usize, Kind, bool, u8)> = self
            .models
            .iter()
            .map(|m| (m.id, m.kind, Some(m.id) == focused, m.workspace))
            .collect();
        let layout_hits = self.taskbar_layout(width);
        let occupied: Vec<bool> = (1..=WORKSPACES)
            .map(|n| self.models.iter().any(|m| m.workspace == n))
            .collect();
        let mem_pct = if info.total_mem > 0 {
            ((info.used_mem * 100) / info.total_mem) as u32
        } else {
            0
        };
        let pill_hits: Vec<(u8, Rect)> = (1..=WORKSPACES).map(|n| (n, pill_rect(n))).collect();
        let tw = Canvas::text_width(&hhmm, theme::type_scale::LARGE);
        let chips = [
            (date.clone(), color::SUBTEXT, color::SURFACE1),
            (
                format!("MEM {:>2}%", mem_pct),
                if mem_pct > 80 { color::YELLOW } else { color::CYAN },
                color::SURFACE1,
            ),
            (format!("T {:>2}", info.tasks), color::GREEN, color::SURFACE1),
            (
                format!("UP {}", human_uptime(info.uptime_ms)),
                color::SUBTEXT,
                color::SURFACE1,
            ),
        ];
        // Status chip positions are needed both to draw and to keep the
        // right edge from colliding with the centred clock.
        let mut chip_rects: Vec<Rect> = Vec::new();
        let mut cx = width - 16;
        for (label, _, _) in chips.iter().rev() {
            let w = Canvas::text_width(label, 1) + 16;
            let r = Rect::new(cx - w, 10, w, 24);
            if r.x < width / 2 + 80 {
                break;
            }
            chip_rects.push(r);
            cx -= w + 6;
        }
        chip_rects.reverse();
        self.workspace_hits = pill_hits.clone();
        self.desktop.render_panel(|c| {
            c.clear(0);
            let bar = bar_rect(width);
            widgets::floating(c, bar, layout::BAR_RADIUS, theme::surface0(), color::BORDER);
            c.fill(
                Rect::new(
                    bar.x + layout::BAR_RADIUS,
                    bar.bottom() - 1,
                    bar.w - layout::BAR_RADIUS * 2,
                    1,
                ),
                theme::accent_dim(),
            );
            let btn = LAUNCHER;
            c.round_rect(
                btn,
                radius::SM,
                if menu_open { theme::accent() } else { color::SURFACE1 },
            );
            if !menu_open {
                c.stroke(btn, color::BORDER_SOFT, 1);
            }
            widgets::launcher_glyph(
                c,
                btn.x + 8,
                btn.y + 7,
                if menu_open { color::BASE } else { theme::accent() },
            );
            c.text_tracked(52, 8, "FERRUM", color::TEXT, 1, 1);
            c.text(53, 22, "NOCTURNE", color::MUTED, 1);
            for (n, r) in pill_hits.iter() {
                widgets::workspace_pill(
                    c,
                    *r,
                    *n as u32,
                    *n == ws,
                    occupied[(*n - 1) as usize],
                );
            }
            for (id, r) in layout_hits.iter() {
                let (_, kind, active, _) = models
                    .iter()
                    .find(|(mid, _, _, _)| mid == id)
                    .copied()
                    .unwrap_or((*id, Kind::Clock, false, ws));
                c.round_rect(
                    *r,
                    radius::SM,
                    if active { color::SURFACE2 } else { color::SURFACE1 },
                );
                c.circle(r.x + 8, r.y + r.h / 2, 2, kind.accent());
                c.text_clipped(
                    r.x + 14,
                    r.y + 5,
                    kind.short(),
                    r.w - 16,
                    if active { color::TEXT } else { color::SUBTEXT },
                    1,
                );
                if active {
                    c.fill(Rect::new(r.x + 6, r.bottom() - 3, r.w - 12, 2), kind.accent());
                }
            }
            // Centred clock: larger type, precise centre of the output.
            c.text(
                width / 2 - tw / 2,
                bar.y + 2,
                &hhmm,
                color::TEXT,
                theme::type_scale::LARGE,
            );
            c.circle(width / 2 - tw / 2 - 10, bar.y + 17, 2, color::ACCENT);
            c.circle(width / 2 + tw / 2 + 9, bar.y + 17, 2, color::ACCENT);
            for (r, (label, ink, fill)) in chip_rects.iter().zip(chips.iter()) {
                widgets::chip(c, *r, *fill, color::BORDER_SOFT);
                c.text(r.x + 8, r.y + 4, label, *ink, 1);
            }
            widgets::status_dot(c, cx - 6, 22, color::GREEN);
        });
        self.panel_hits = layout_hits;
    }

    fn render_dock(&mut self) {
        let width = self.desktop.width;
        let height = self.desktop.height;
        let tile_rects = dock_tile_rects(width);
        let bar = dock_bar(width);
        self.dock_hits = DOCK_APPS
            .iter()
            .enumerate()
            .map(|(i, k)| {
                (
                    *k,
                    tile_rects[i].translate(0, height - DOCK_H),
                )
            })
            .collect();
        let open: Vec<Kind> = self.models.iter().map(|m| m.kind).collect();
        self.desktop.render_dock(|c| {
            c.clear(0);
            widgets::floating(c, bar, radius::XL, theme::surface0(), color::BORDER);
            c.fill(
                Rect::new(bar.x + radius::XL, bar.y, bar.w - radius::XL * 2, 1),
                theme::accent_dim(),
            );
            for (i, kind) in DOCK_APPS.iter().enumerate() {
                let r = tile_rects[i];
                let active = open.iter().any(|k| *k == *kind);
                widgets::dock_tile(
                    c,
                    r,
                    kind.icon(),
                    kind.short(),
                    kind.accent(),
                    active,
                );
            }
        });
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

    fn log_layout(&self) {
        let width = self.desktop.width;
        let bar = bar_rect(width);
        crate::dlog!(
            "DESKTOP-BAR x={} y={} w={} h={}",
            bar.x,
            bar.y,
            bar.w,
            bar.h
        );
        for n in 1..=WORKSPACES {
            let r = pill_rect(n);
            crate::dlog!(
                "DESKTOP-PILL n={} x={} y={} w={} h={} active={}",
                n,
                r.x,
                r.y,
                r.w,
                r.h,
                (n == self.workspace) as u8
            );
        }
        let bar = dock_bar(width);
        crate::dlog!(
            "DESKTOP-DOCK x={} y={} w={} h={}",
            bar.x,
            bar.y + self.desktop.height - DOCK_H,
            bar.w,
            bar.h
        );
        for (i, kind) in DOCK_APPS.iter().enumerate() {
            let r = dock_tile_rects(width)[i].translate(0, self.desktop.height - DOCK_H);
            crate::dlog!(
                "DESKTOP-DOCK-ITEM name={} x={} y={} w={} h={}",
                kind.name(),
                r.x,
                r.y,
                r.w,
                r.h
            );
        }
        crate::dlog!(
            "DESKTOP-WORKSPACE-PILLS count={} x0={} y={} w={} h={} gap={}",
            WORKSPACES,
            PILL_X0,
            PILL_Y,
            PILL_W,
            PILL_H,
            PILL_GAP
        );
        crate::dlog!(
            "DESKTOP-LAUNCHER x={} y={} w={} h={}",
            LAUNCHER.x,
            LAUNCHER.y,
            LAUNCHER.w,
            LAUNCHER.h
        );
        self.log_taskbar();
    }

    fn open_menu(&mut self) {
        let rect = menu_rect(self.desktop.width, self.desktop.height);
        if self.desktop.open_menu(rect) {
            self.menu_rect = rect;
            let width = self.desktop.width;
            let height = self.desktop.height;
            let apps = menu_apps();
            self.desktop.render_menu(|c| {
                c.clear(0);
                // Dim the desktop behind the launcher; the input region is
                // restricted to the launcher panel, so outside clicks still
                // reach the shell/windows to dismiss it.
                c.blend(Rect::new(0, 0, width, height), 0x000000, 116);
                widgets::floating(c, rect, radius::XL, color::MENU_BG, color::BORDER);
                c.text_tracked(
                    rect.x + 20,
                    rect.y + 16,
                    "APPLICATIONS",
                    color::ACCENT_HI,
                    1,
                    1,
                );
                c.text(
                    rect.x + 20,
                    rect.y + 36,
                    "Ferrum Nocturne | native wl_shm/xdg-shell",
                    color::MUTED,
                    1,
                );
                c.text(
                    rect.right() - 96,
                    rect.y + 16,
                    "SUPER+SPACE",
                    color::FAINT,
                    1,
                );
                widgets::separator(c, rect.x + 20, rect.y + 56, rect.w - 40);
                for (i, kind) in apps.iter().enumerate() {
                    let r = menu_item_rect(rect, i);
                    widgets::menu_tile(
                        c,
                        r,
                        kind.icon(),
                        kind.menu_title(),
                        kind.hint(),
                        kind.accent(),
                    );
                }
                c.text(
                    rect.x + 20,
                    rect.bottom() - 26,
                    "F1 / Super+Space  toggle    Esc  close",
                    color::MUTED,
                    1,
                );
                c.text(
                    rect.right() - 132,
                    rect.bottom() - 26,
                    "8 apps | native ABI",
                    color::FAINT,
                    1,
                );
            });
            self.render_panel();
            self.render_dock();
            crate::dlog!(
                "DESKTOP-MENU open=1 surface={} rect={},{},{},{}",
                self.desktop.menu.as_ref().map(|l| l.surface).unwrap_or(0),
                rect.x,
                rect.y,
                rect.w,
                rect.h
            );
            for (i, kind) in apps.iter().enumerate() {
                let r = menu_item_rect(rect, i);
                crate::dlog!(
                    "DESKTOP-MENU-ITEM name={} x={} y={} w={} h={}",
                    kind.name(),
                    r.x,
                    r.y,
                    r.w,
                    r.h
                );
            }
        } else {
            crate::dlog!("DESKTOP-FAIL menu-open");
        }
    }

    fn close_menu(&mut self) {
        if self.desktop.menu_open() {
            self.desktop.close_menu();
            self.menu_rect = Rect::empty();
            self.render_panel();
            self.render_dock();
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
        if !self.menu_rect.contains(x, y) {
            return None;
        }
        for (i, kind) in menu_apps().iter().enumerate() {
            if menu_item_rect(self.menu_rect, i).contains(x, y) {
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

    fn workspace_at(&self, x: i32, y: i32) -> Option<u8> {
        self.workspace_hits
            .iter()
            .find(|(_, r)| r.contains(x, y))
            .map(|(n, _)| *n)
    }

    fn dock_at(&self, x: i32, y: i32) -> Option<Kind> {
        // wl_pointer coordinates are surface-local.  The dock surface is
        // attached at the bottom edge, while `dock_hits` stores screen-space
        // rectangles for the serial log.  Translate before hit testing.
        let screen_y = y + self.desktop.height - DOCK_H;
        self.dock_hits
            .iter()
            .find(|(_, r)| r.contains(x, screen_y))
            .map(|(k, _)| *k)
    }

    fn cycle_focus(&mut self) {
        let visible: Vec<usize> = self
            .models
            .iter()
            .filter(|m| m.workspace == self.workspace)
            .map(|m| m.id)
            .collect();
        if visible.is_empty() {
            return;
        }
        let focused = self.desktop.focused_window();
        let pos = visible
            .iter()
            .position(|id| Some(*id) == focused)
            .map(|p| (p + 1) % visible.len())
            .unwrap_or(0);
        let (id, name) = (
            visible[pos],
            self.model(visible[pos]).map(|m| m.kind.name()).unwrap_or("?"),
        );
        if self.desktop.raise_window(id) {
            crate::dlog!("DESKTOP-RAISE name={} id={} via=cycle", name, id);
        }
    }

    /// Route a key to the real PTY.  Returns true when the shell received
    /// bytes (so the caller repaints).  Nothing is echoed locally: the kernel
    /// PTY line discipline and the shell produce the output we parse.
    ///
    /// Scrollback keys are handled before translation:
    ///   * PageUp/PageDown scroll our history when the application has not
    ///     taken the alternate screen (a plain prompt is not a pager, so the
    ///     keys would otherwise just print `~` from `\e[5~` in `sh`);
    ///   * Shift+PageUp/Down always scrolls our history, including under a
    ///     full-screen application, so the user can reach shell output `vim`
    ///     has parked;
    ///   * any other input snaps back to the live edge first.
    fn term_key(&mut self, id: usize, key: u32, mods: u32) -> bool {
        let shift = mods & MOD_SHIFT != 0;
        let ctrl = mods & MOD_CTRL != 0;
        let alt = mods & MOD_ALT != 0;
        let plain = !shift && !ctrl && !alt;
        let is_page = key == KEY_PAGEUP || key == KEY_PAGEDOWN;
        let scroll_ours = is_page && (shift || plain);
        if scroll_ours {
            let Some(model) = self.model_mut(id) else { return false };
            let Some(t) = model.term.as_mut() else { return false };
            // Shift+PageUp/Down always belongs to the terminal's own history.
            // Plain PageUp/PageDown belongs to an application on the
            // alternate screen (`less`, `vim`); forward those to the PTY.
            if shift || !t.alt_active() {
                let step = t.rows.saturating_sub(1).max(1) as i32;
                let delta = if key == KEY_PAGEUP { step } else { -step };
                t.scroll_view(delta);
                return true;
            }
        }
        let mut buf = [0u8; 8];
        let n = term_key_bytes(key, mods, &mut buf);
        if n == 0 {
            return false;
        }
        let Some(model) = self.model_mut(id) else { return false };
        let Some(t) = model.term.as_mut() else { return false };
        if t.exited.is_some() {
            return false;
        }
        // A keystroke means the user is done reading history: snap forward
        // before the bytes reach the PTY so the echo lands on the live row
        // they can actually see.  Do this even if the write later fails;
        // the intent to type is the signal, not the write result.
        t.snap_live("input");
        crate::dlog!("DESKTOP-TERM-KEY-TRY id={} key={} mods={} n={}", id, key, mods, n);
        let ok = t.write_input(&buf[..n]);
        if !ok {
            crate::dlog!("DESKTOP-TERM-KEY-FAIL id={} key={}", id, key);
        }
        if ok && (key == KEY_ENTER || mods & MOD_CTRL != 0) {
            crate::dlog!("DESKTOP-TERM-KEY id={} key={} mods={} bytes={}", id, key, mods, n);
        }
        ok
    }

    fn note_range(&self, id: usize) -> (usize, usize) {
        self.model(id)
            .map(|m| note_selection(m.note_caret, m.note_anchor))
            .unwrap_or((0, 0))
    }

    fn note_log(&self, id: usize, action: &str) {
        let Some(m) = self.model(id) else { return };
        let (sel_start, sel_end) = note_selection(m.note_caret, m.note_anchor);
        crate::dlog!(
            "DESKTOP-NOTES-STATE action={} id={} len={} caret={} sel={},{} text=\"{}\"",
            action,
            id,
            m.note.len(),
            m.note_caret,
            sel_start,
            sel_end,
            note_escape(&m.note)
        );
    }

    fn note_replace_selection(&mut self, id: usize, text: &str) -> bool {
        let (start, end) = self.note_range(id);
        let Some(m) = self.model_mut(id) else { return false };
        if m.note.len().saturating_sub(end - start) + text.len() > MAX_NOTE_TEXT {
            m.note_status = String::from("buffer full");
            return false;
        }
        m.note.replace_range(start..end, text);
        m.note_caret = start + text.len();
        m.note_anchor = None;
        true
    }

    fn note_insert_text(&mut self, id: usize, text: &str) -> bool {
        let mut clean = String::new();
        for ch in text.chars() {
            if ch == '\n' || ch == '\r' || ch == '\t' {
                clean.push(' ');
            } else if (' '..='~').contains(&ch) {
                clean.push(ch);
            }
            if clean.len() >= MAX_NOTE_TEXT {
                break;
            }
        }
        if clean.is_empty() {
            return false;
        }
        self.note_replace_selection(id, &clean)
    }

    fn note_backspace(&mut self, id: usize) -> bool {
        let (start, end) = self.note_range(id);
        if start != end {
            return self.note_replace_selection(id, "");
        }
        let Some(m) = self.model_mut(id) else { return false };
        if m.note_caret == 0 {
            return false;
        }
        let at = m.note_caret - 1;
        m.note.remove(at);
        m.note_caret = at;
        m.note_anchor = None;
        true
    }

    fn note_delete(&mut self, id: usize) -> bool {
        let (start, end) = self.note_range(id);
        if start != end {
            return self.note_replace_selection(id, "");
        }
        let Some(m) = self.model_mut(id) else { return false };
        if m.note_caret >= m.note.len() {
            return false;
        }
        let at = m.note_caret;
        m.note.remove(at);
        m.note_anchor = None;
        true
    }

    fn note_move(&mut self, id: usize, to: usize, shift: bool) -> bool {
        let Some(m) = self.model_mut(id) else { return false };
        let old = m.note_caret;
        let target = to.min(m.note.len());
        if shift {
            if m.note_anchor.is_none() {
                m.note_anchor = Some(old);
            }
        } else {
            m.note_anchor = None;
        }
        m.note_caret = target;
        old != target
    }

    fn note_copy(&mut self, id: usize, cut: bool) -> bool {
        let (start, end) = self.note_range(id);
        let text = {
            let Some(m) = self.model(id) else { return false };
            if start != end {
                String::from(&m.note[start..end])
            } else {
                m.note.clone()
            }
        };
        if text.is_empty() {
            if let Some(m) = self.model_mut(id) {
                m.note_status = String::from("nothing to copy");
            }
            self.note_log(id, "copy-empty");
            return false;
        }
        let ok = self.desktop.copy_text(&text);
        if let Some(m) = self.model_mut(id) {
            m.note_status = if ok {
                format!("copied {} bytes", text.len())
            } else {
                String::from("copy failed")
            };
        }
        crate::dlog!(
            "DESKTOP-NOTES-COPY id={} cut={} ok={} len={} sel={},{} text=\"{}\"",
            id,
            cut as u8,
            ok as u8,
            text.len(),
            start,
            end,
            note_escape(&text)
        );
        if ok && cut {
            if start != end {
                self.note_replace_selection(id, "");
            }
        }
        true
    }

    fn note_paste(&mut self, id: usize) -> bool {
        let Some(text) = self.desktop.paste_text() else {
            if let Some(m) = self.model_mut(id) {
                m.note_status = String::from("paste failed");
            }
            self.note_log(id, "paste-fail");
            return false;
        };
        let changed = self.note_insert_text(id, &text);
        let (start, end) = self.note_range(id);
        if let Some(m) = self.model_mut(id) {
            m.note_status = if changed {
                format!("pasted {} bytes", text.len())
            } else {
                String::from("paste rejected")
            };
        }
        crate::dlog!(
            "DESKTOP-NOTES-PASTE id={} inserted={} bytes={} sel={},{} text=\"{}\"",
            id,
            changed as u8,
            text.len(),
            start,
            end,
            note_escape(&text)
        );
        // `notes_key` returns directly from its Ctrl branch, so log the full
        // buffer here as well; tests assert the exact resulting text/caret.
        self.note_log(id, if changed { "paste" } else { "paste-rejected" });
        changed
    }

    /// Edit the single-line Notes text field.  Returns true when the buffer or
    /// caret changed and the window needs a repaint.
    fn notes_key(&mut self, id: usize, key: u32, mods: u32) -> bool {
        let shift = mods & MOD_SHIFT != 0;
        let ctrl = mods & MOD_CTRL != 0;
        let alt = mods & MOD_ALT != 0;
        let meta = mods & MOD_META != 0;
        if ctrl && !alt && !meta {
            match key {
                KEY_A => {
                    let len = self.model(id).map(|m| m.note.len()).unwrap_or(0);
                    if let Some(m) = self.model_mut(id) {
                        m.note_anchor = Some(0);
                        m.note_caret = len;
                        m.note_status = String::from("selected all");
                    }
                    crate::dlog!("DESKTOP-NOTES-SELECT id={} start=0 end={}", id, len);
                    self.note_log(id, "select-all");
                    return true;
                }
                KEY_C => return self.note_copy(id, false),
                KEY_X => return self.note_copy(id, true),
                KEY_V => return self.note_paste(id),
                _ => return false,
            }
        }
        if alt || meta {
            return false;
        }
        let caret = self.model(id).map(|m| m.note_caret).unwrap_or(0);
        let len = self.model(id).map(|m| m.note.len()).unwrap_or(0);
        let (sel_start, sel_end) = self.note_range(id);
        let changed = match key {
            KEY_BACKSPACE => self.note_backspace(id),
            KEY_DELETE => self.note_delete(id),
            KEY_LEFT => {
                let to = if sel_start != sel_end && !shift {
                    sel_start
                } else {
                    caret.saturating_sub(1)
                };
                self.note_move(id, to, shift)
            }
            KEY_RIGHT => {
                let to = if sel_start != sel_end && !shift {
                    sel_end
                } else {
                    (caret + 1).min(len)
                };
                self.note_move(id, to, shift)
            }
            KEY_HOME => self.note_move(id, 0, shift),
            KEY_END => self.note_move(id, len, shift),
            _ => {
                let mut buf = [0u8; 8];
                let n = term_key_bytes(key, mods, &mut buf);
                if n == 1 && buf[0] >= 0x20 && buf[0] < 0x7f {
                    let ch = [buf[0]];
                    let s = core::str::from_utf8(&ch).unwrap_or("");
                    self.note_replace_selection(id, s)
                } else {
                    false
                }
            }
        };
        if changed {
            let action = match key {
                KEY_BACKSPACE => "backspace",
                KEY_DELETE => "delete",
                KEY_LEFT | KEY_RIGHT | KEY_HOME | KEY_END => "caret",
                _ => "type",
            };
            self.note_log(id, action);
        }
        changed
    }

    /// Restart the shell after it exited, keeping the window and geometry.
    fn respawn_term(&mut self, id: usize) -> bool {
        let Some(model) = self.model_mut(id) else { return false };
        let Some(old) = model.term.as_mut() else { return false };
        if old.exited.is_none() {
            return false;
        }
        let (cols, rows) = (old.cols, old.rows);
        old.close();
        model.term = term::Term::spawn(cols, rows);
        model.term.is_some()
    }

    fn handle_panel(&mut self, x: i32, y: i32) {
        if LAUNCHER.contains(x, y) {
            self.toggle_menu();
            return;
        }
        let menu_was_open = self.desktop.menu_open();
        if menu_was_open {
            self.close_menu();
        }
        if let Some(n) = self.workspace_at(x, y) {
            if n != self.workspace {
                self.switch_workspace(n);
            }
            return;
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

    fn handle(&mut self, ev: Event) {
        match ev {
            Event::Output { width, height } => {
                crate::dlog!("DESKTOP-OUTPUT-CHANGE {}x{} (ignored)", width, height);
            }
            Event::PointerEnter { window, x, y } => {
                if let Some(id) = window {
                    if let Some(m) = self.model(id) {
                        crate::dlog!(
                            "DESKTOP-POINTER-ENTER name={} x={} y={}",
                            m.kind.name(),
                            x,
                            y
                        );
                    }
                }
            }
            Event::PanelButton { x, y, pressed } => {
                if pressed {
                    self.handle_panel(x, y);
                }
            }
            Event::DockButton { x, y, pressed } => {
                if !pressed {
                    return;
                }
                if self.desktop.menu_open() {
                    self.close_menu();
                }
                if let Some(kind) = self.dock_at(x, y) {
                    crate::dlog!("DESKTOP-DOCK-CLICK name={}", kind.name());
                    self.activate_model(kind);
                }
            }
            Event::MenuButton { x, y, pressed } => {
                if !pressed {
                    return;
                }
                if let Some(kind) = self.menu_item_at(x, y) {
                    crate::dlog!("DESKTOP-MENU-CLICK item={}", kind.name());
                    self.close_menu();
                    self.activate_model(kind);
                }
            }
            Event::BackgroundButton { pressed, .. } => {
                if pressed && self.desktop.menu_open() {
                    self.close_menu();
                }
            }
            Event::Button { window, x, y, pressed, button } => {
                if pressed {
                    if self.desktop.menu_open() {
                        self.close_menu();
                    }
                    if let Some(id) = window {
                        let is_settings =
                            self.model(id).map(|m| m.kind) == Some(Kind::Settings);
                        if is_settings {
                            crate::dlog!(
                                "DESKTOP-SETTINGS-CLICK x={} y={} surface={}",
                                x,
                                y,
                                self.desktop.window(id).map(|w| w.surface).unwrap_or(0)
                            );
                            if let Some(app) = self.settings.as_mut() {
                                let outcome = app.handle_click(x, y);
                                self.after_settings(outcome, id);
                            }
                        } else if self.model(id).map(|m| m.kind) == Some(Kind::Text) {
                            if self.term_pointer(id, x, y, button, true) {
                                self.term_mouse_down = Some(id);
                            }
                        }
                    }
                } else if let Some(id) = window {
                    if self.model(id).map(|m| m.kind) == Some(Kind::Text) {
                        self.term_pointer(id, x, y, button, false);
                        if self.term_mouse_down == Some(id) {
                            self.term_mouse_down = None;
                        }
                    }
                }
            }
            Event::Axis { window, steps } => {
                // The wheel over a terminal scrolls its history: three rows
                // per notch, the common terminal convention.  Wayland's axis
                // sign is positive for "wheel down" (towards the live edge),
                // while `scroll_view` is positive towards older rows.  The
                // compositor encodes one notch as 15 fixed-point steps, so
                // divide before scaling and always move at least one notch.
                let Some(id) = window else { return };
                if self.model(id).map(|m| m.kind) != Some(Kind::Text) {
                    return;
                }
                let Some(model) = self.model_mut(id) else { return };
                let Some(t) = model.term.as_mut() else { return };
                let notches = (steps.abs() / 15).max(1);
                let rows = notches.saturating_mul(3);
                t.scroll_view(if steps > 0 { -rows } else { rows });
                self.render_window(id);
            }
            Event::Key { key, pressed, mods } => {
                if !pressed {
                    return;
                }
                let ctrl = mods & MOD_CTRL != 0;
                let alt = mods & MOD_ALT != 0;
                let meta = mods & MOD_META != 0;
                if key == KEY_F1 && !ctrl && !alt && !meta {
                    self.toggle_menu();
                    return;
                }
                if key == KEY_ESC && !ctrl && !alt && !meta && self.desktop.menu_open() {
                    self.close_menu();
                    return;
                }
                if meta && !ctrl {
                    // Super+1..5 select a workspace.  Unlike app shortcuts
                    // these do not open a window.
                    if (2..=6).contains(&key) {
                        let n = (key - 1) as u8;
                        self.switch_workspace(n);
                        crate::dlog!(
                            "DESKTOP-SHORTCUT key=meta-{} action=workspace n={}",
                            n,
                            n
                        );
                        return;
                    }
                    match key {
                        KEY_C => {
                            self.close_menu();
                            self.activate_model(Kind::Clock);
                            crate::dlog!("DESKTOP-SHORTCUT key=meta-c action=clock");
                            return;
                        }
                        KEY_T | KEY_ENTER => {
                            self.close_menu();
                            self.activate_model(Kind::Text);
                            crate::dlog!("DESKTOP-SHORTCUT key=meta-return action=text");
                            return;
                        }
                        KEY_A => {
                            self.close_menu();
                            self.activate_model(Kind::About);
                            crate::dlog!("DESKTOP-SHORTCUT key=meta-a action=about");
                            return;
                        }
                        KEY_S => {
                            self.close_menu();
                            self.activate_model(Kind::System);
                            crate::dlog!("DESKTOP-SHORTCUT key=meta-s action=system");
                            return;
                        }
                        KEY_COMMA => {
                            self.close_menu();
                            self.activate_model(Kind::Settings);
                            crate::dlog!("DESKTOP-SHORTCUT key=meta-comma action=settings");
                            return;
                        }
                        KEY_N => {
                            self.close_menu();
                            self.activate_model(Kind::Notes);
                            crate::dlog!("DESKTOP-SHORTCUT key=meta-n action=notes");
                            return;
                        }
                        KEY_B => {
                            self.close_menu();
                            self.activate_model(Kind::Browser);
                            crate::dlog!("DESKTOP-SHORTCUT key=meta-b action=browser");
                            return;
                        }
                        KEY_F => {
                            self.close_menu();
                            if Self::firefox_installed() {
                                self.activate_model(Kind::Firefox);
                                crate::dlog!(
                                    "DESKTOP-SHORTCUT key=meta-f action=firefox"
                                );
                            } else {
                                crate::dlog!(
                                    "DESKTOP-SHORTCUT key=meta-f action=none reason=firefox-missing"
                                );
                            }
                            return;
                        }
                        KEY_SLASH => {
                            self.close_menu();
                            self.activate_model(Kind::Cheats);
                            crate::dlog!("DESKTOP-SHORTCUT key=meta-slash action=cheats");
                            return;
                        }
                        KEY_SPACE => {
                            self.toggle_menu();
                            crate::dlog!("DESKTOP-SHORTCUT key=meta-space action=launcher");
                            return;
                        }
                        KEY_W => {
                            if let Some(id) = self
                                .focused_visible_model()
                                .map(|m| m.id)
                            {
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
                            if let Some(id) = self.focused_visible_model().map(|m| m.id) {
                                if self.desktop.toggle_maximize(id) {
                                    crate::dlog!(
                                        "DESKTOP-SHORTCUT key=meta-m action=maximize id={}",
                                        id
                                    );
                                }
                            }
                            return;
                        }
                        _ => {}
                    }
                }
                if let Some(id) = self.focused_visible_model().map(|m| m.id) {
                    let kind = self.model(id).map(|m| m.kind);
                    if kind == Some(Kind::Text) && !alt && !meta {
                        let exited = self
                            .model(id)
                            .and_then(|m| m.term.as_ref())
                            .map(|t| t.exited.is_some())
                            .unwrap_or(false);
                        if key == KEY_ENTER && exited {
                            if self.respawn_term(id) {
                                crate::dlog!("DESKTOP-TERM-RESPAWN id={}", id);
                                self.render_window(id);
                            }
                            return;
                        }
                        if self.term_key(id, key, mods) {
                            self.render_window(id);
                        }
                    } else if kind == Some(Kind::Notes) {
                        if self.notes_key(id, key, mods) {
                            self.render_window(id);
                        }
                    } else if kind == Some(Kind::Settings) {
                        if let Some(app) = self.settings.as_mut() {
                            let outcome = app.handle_key(key, mods);
                            self.after_settings(outcome, id);
                        }
                    }
                }
            }
            Event::Focus { window } => {
                // Focus changes often arrive as an enter/leave burst (for
                // example remapping several workspace windows).  Mark the
                // view dirty and render once after the whole event batch so
                // an intermediate inactive titlebar cannot overwrite the
                // final focused one.
                self.focus_dirty = true;
                if let Some(id) = window {
                    // Only a mapped window on the current workspace counts as
                    // the restore focus target.  Unmap/focus bursts can name
                    // a hidden surface; remembering that would make the next
                    // workspace switch raise the wrong window.
                    let ws_match = self
                        .model(id)
                        .map(|m| m.workspace == self.workspace)
                        .unwrap_or(false);
                    let name = self.model(id).map(|m| m.kind.name());
                    if ws_match && self.desktop.window_mapped(id) {
                        self.last_focus = Some(id);
                    }
                    if let Some(name) = name {
                        crate::dlog!("DESKTOP-FOCUS name={} id={}", name, id);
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
                    self.resize_term(window, width, height);
                    if self.model(window).map(|m| m.kind) == Some(Kind::Settings) {
                        if let Some(app) = self.settings.as_mut() {
                            app.invalidate_layout();
                        }
                    }
                    self.render_window(window);
                    self.render_panel();
                }
            }
            Event::Maximize { window } => {
                if let Some(m) = self.model(window) {
                    let name = m.kind.name();
                    if self.desktop.toggle_maximize(window) {
                        crate::dlog!("DESKTOP-MAXIMIZE name={} via=button id={}", name, window);
                    }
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
            Event::Motion { window, x, y } => {
                // Report drag motion only while the left button is held and
                // the terminal's application enabled 1002.  Hover motion is
                // not forwarded, so a plain shell does not receive bytes.
                let Some(mut id) = window else { return };
                if self.model(id).map(|m| m.kind) != Some(Kind::Text) {
                    match self.term_mouse_down {
                        Some(held) => id = held,
                        None => return,
                    }
                }
                if self.term_mouse_down != Some(id) {
                    return;
                }
                let Some(content) = self.desktop.window(id).map(|w| w.content_rect()) else {
                    return;
                };
                let Some(model) = self.models.iter_mut().find(|m| m.id == id) else {
                    return;
                };
                let Some(t) = model.term.as_mut() else { return };
                if !t.mouse_motion_wanted() {
                    return;
                }
                let (cx, cy) = t.cell_at(x - content.x - 8, y - content.y - 8);
                if t.send_mouse(0, true, true, false, cx, cy) {
                    self.render_window(id);
                }
            }
            Event::Error => {
                self.quit = true;
                self.quit_reason = "protocol-error";
            }
        }
    }

    fn render_visible(&mut self, id: usize) {
        let active = self
            .model(id)
            .map(|m| m.workspace == self.workspace)
            .unwrap_or(false);
        if active && self.desktop.window_mapped(id) {
            self.render_window(id);
        }
    }

    fn after_settings(&mut self, outcome: settings::Outcome, id: usize) {
        match outcome {
            settings::Outcome::Ignored => {}
            settings::Outcome::Repaint => {
                self.render_window(id);
            }
            settings::Outcome::ThemeChanged => {
                self.refresh_theme();
            }
            settings::Outcome::CloseWindow => {
                self.close_model(id);
            }
        }
    }

    /// Repaint every themed surface after a palette change.  Window chrome,
    /// the panel/dock and the wallpaper all read the dynamic theme tokens at
    /// paint time, so one pass makes the new palette live.
    fn refresh_theme(&mut self) {
        draw_wallpaper(&mut self.desktop);
        self.render_panel();
        self.render_dock();
        let ids: Vec<usize> = self.models.iter().map(|m| m.id).collect();
        for id in ids {
            self.render_visible(id);
        }
        crate::dlog!(
            "DESKTOP-THEME-APPLY name={} accent=0x{:06x} surface=0x{:06x} live=1",
            theme::name(),
            theme::accent(),
            theme::surface0()
        );
    }

    fn flush_focus(&mut self) {
        if !self.focus_dirty {
            return;
        }
        self.focus_dirty = false;
        self.render_panel();
        self.render_dock();
        let ids: Vec<usize> = self.models.iter().map(|m| m.id).collect();
        for id in ids {
            self.render_visible(id);
        }
        let focus = self
            .desktop
            .focused_window()
            .and_then(|id| self.model(id))
            .map(|m| m.kind.name())
            .unwrap_or("none");
        crate::dlog!("DESKTOP-FOCUS-FLUSH name={}", focus);
    }

    /// Drain every live PTY and repaint only the visible ones that changed.
    fn pump_terms(&mut self) {
        let ids: Vec<usize> = self
            .models
            .iter()
            .filter(|m| m.kind == Kind::Text)
            .map(|m| m.id)
            .collect();
        for id in ids {
            let changed = self
                .models
                .iter_mut()
                .find(|m| m.id == id)
                .and_then(|m| m.term.as_mut())
                .map(|t| t.pump())
                .unwrap_or(false);
            if changed {
                self.render_visible(id);
            }
        }
    }

    /// Match the PTY winsize to the current client area after a configure.
    fn resize_term(&mut self, id: usize, width: i32, height: i32) {
        let (cols, rows) = term::geometry(width, height);
        if let Some(model) = self.models.iter_mut().find(|m| m.id == id) {
            if let Some(t) = model.term.as_mut() {
                t.resize(cols, rows);
            }
        }
    }

    /// Forward a left-button press/release into the PTY-backed terminal's
    /// application when that application enabled mouse reporting.  Screen
    /// coordinates are surface-local; `content_rect` converts them to cells
    /// in the grid the parser paints.  No bytes are invented when the app
    /// has not asked for reports (a plain shell sees a silent click).
    fn term_pointer(&mut self, id: usize, x: i32, y: i32, button: u32, pressed: bool) -> bool {
        let Some(content) = self.desktop.window(id).map(|w| w.content_rect()) else {
            return false;
        };
        let Some(model) = self.models.iter_mut().find(|m| m.id == id) else {
            return false;
        };
        let Some(t) = model.term.as_mut() else {
            return false;
        };
        if !t.mouse_wanted() {
            return false;
        }
        let (cx, cy) = t.cell_at(x - content.x - 8, y - content.y - 8);
        let code = match button {
            0x110 => 0u8, // BTN_LEFT
            0x111 => 1u8, // BTN_MIDDLE
            0x112 => 2u8, // BTN_RIGHT
            _ => return false,
        };
        let sent = t.send_mouse(code, pressed, false, false, cx, cy);
        if sent {
            crate::dlog!(
                "DESKTOP-TERM-MOUSE id={} button={} pressed={} cell={},{}",
                id,
                code,
                pressed as u8,
                cx,
                cy
            );
            self.render_window(id);
        }
        sent
    }

    fn tick(&mut self, force: bool) {
        if let Some(pid) = self.browser_pid {
            let mut st = 0u32;
            let r = crate::wait_status(pid as usize, crate::WNOHANG, &mut st);
            if r == pid as isize {
                self.browser_pid = None;
                crate::dlog!(
                    "DESKTOP-BROWSER-EXIT pid={} status={} exited={}",
                    pid,
                    st,
                    crate::wifexited(st) as u8
                );
            }
        }
        if let Some(pid) = self.firefox_pid {
            let mut st = 0u32;
            let r = crate::wait_status(pid as usize, crate::WNOHANG, &mut st);
            if r == pid as isize {
                self.firefox_pid = None;
                crate::dlog!(
                    "DESKTOP-FIREFOX-EXIT pid={} status={} exited={}",
                    pid,
                    st,
                    crate::wifexited(st) as u8
                );
            }
        }
        let now = (crate::uptime() / 1000) as u64;
        let (clock, _) = clock_parts();
        if force || clock != self.last_clock {
            self.last_clock = clock;
            self.render_panel();
            self.render_dock();
            let ids: Vec<(usize, Kind)> =
                self.models.iter().map(|m| (m.id, m.kind)).collect();
            for (id, kind) in ids {
                if kind == Kind::Clock || kind == Kind::About || kind == Kind::System {
                    self.render_visible(id);
                }
            }
        }
        if force || now != self.last_uptime_s {
            self.last_uptime_s = now;
            if let Some(model) = self.model_for_kind(Kind::System) {
                let id = model.id;
                self.render_visible(id);
            }
            if self.settings.is_some() {
                if let Some(app) = self.settings.as_mut() {
                    app.tick_live();
                }
                if let Some(model) = self.model_for_kind(Kind::Settings) {
                    let id = model.id;
                    self.render_visible(id);
                }
            }
        }
    }

    fn self_test(&mut self) -> i32 {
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
            self.flush_focus();
        }
        let (wins, bg, panel) = self.desktop.layering_stats();
        crate::dlog!(
            "DESKTOP-SELFTEST-OK windows={} background={} panel={} dock={} theme={} abi=native",
            wins,
            bg,
            panel,
            self.desktop.has_dock() as u8,
            theme::name()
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
            self.flush_focus();
            self.tick(false);
            self.pump_terms();
        }
        if let Some(pid) = self.browser_pid {
            let _ = crate::kill(pid, 15);
            crate::dlog!("DESKTOP-BROWSER-TERM pid={} reason=desktop-quit", pid);
            self.browser_pid = None;
        }
        if let Some(pid) = self.firefox_pid {
            let _ = crate::kill(pid, 15);
            crate::dlog!("DESKTOP-FIREFOX-TERM pid={} reason=desktop-quit", pid);
            self.firefox_pid = None;
        }
        self.desktop.quit();
        crate::dlog!("DESKTOP-QUIT reason={} windows=0", self.quit_reason);
        0
    }
}

// ---------------------------------------------------------------------------
// wallpaper
// ---------------------------------------------------------------------------

fn draw_wallpaper(desktop: &mut Desktop) {
    let width = desktop.width;
    let height = desktop.height;
    desktop.render_background(|c| {
        c.fill_vgradient(
            Rect::new(0, 0, width, height),
            theme::wall_top(),
            theme::wall_bottom(),
        );
        // Aurora glows: blue from upper-left, lavender from the lower-right,
        // a faint cyan wash at the top.  Integer falloff, no GPU shader.
        widgets::glow(c, width * 24 / 100, height * 34 / 100, 360, theme::accent(), 40);
        widgets::glow(c, width * 78 / 100, height * 64 / 100, 420, color::LAVENDER, 28);
        widgets::glow(c, width * 58 / 100, height * 12 / 100, 250, color::CYAN, 18);
        // Very low-contrast dot matrix, offset per row so it does not look
        // like a debug grid.
        let mut y = 40;
        let mut row = 0;
        while y < height - DOCK_H {
            let mut x = 24 + (row % 2) * 16;
            while x < width {
                c.fill(Rect::new(x, y, 1, 1), 0x1a2338);
                c.fill(Rect::new(x + 1, y, 1, 1), 0x101724);
                x += 48;
            }
            y += 40;
            row += 1;
        }
        // A large thin ring gives the wallpaper depth behind floating windows.
        c.ring(width * 74 / 100, height * 44 / 100, 188, 1, 0x1c2741);
        c.ring(width * 74 / 100, height * 44 / 100, 189, 1, 0x101828);
        c.ring(width * 20 / 100, height * 70 / 100, 96, 1, 0x1a2440);
        // Wordmark, intentionally low contrast.
        let word = "FERRUM";
        let ww = Canvas::text_width(word, theme::type_scale::DISPLAY + 1);
        c.text(
            width / 2 - ww / 2,
            height * 26 / 100,
            word,
            0x202b46,
            theme::type_scale::DISPLAY + 1,
        );
        let sub = "N O C T U R N E";
        let sw = Canvas::text_width(sub, 1);
        c.text(
            width / 2 - sw / 2,
            height * 26 / 100 + 64,
            sub,
            0x2d3a5c,
            1,
        );
        // Thin accent horizon above the dock.
        c.fill(Rect::new(0, height - DOCK_H - 26, width, 1), 0x1b2844);
        c.fill(Rect::new(width / 2 - 90, height - DOCK_H - 27, 180, 2), theme::accent_dim());
        c.fill_vgradient(
            Rect::new(0, height - DOCK_H - 24, width, DOCK_H + 24),
            0x0a0d15,
            0x070910,
        );
    });
}

pub const WINDOW_TITLE_H: i32 = TITLE_H;

pub fn run(path: &[u8], self_test: bool) -> i32 {
    let Some(mut shell) = Shell::new(path, self_test) else {
        return 1;
    };
    shell.run()
}
