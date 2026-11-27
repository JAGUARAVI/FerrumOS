//! Native Settings application for the Ferrum Nocturne desktop shell.
//!
//! This is an ordinary shell-owned xdg toplevel drawn with the in-tree
//! software toolkit.  There is no GTK/Qt, no WebKit, no Linux ABI, no D-Bus
//! settings daemon and no policy kit.  The shared store/parser/validators are
//! `user/settings_core.rs`, included once at the desktop crate root, so the
//! GUI and `/bin/settings` cannot drift on the file format.
//!
//! Runtime application is native ABI only: `hostname_get`/`hostname_set`
//! (`SYS_HOSTNAME` 103) and `netctl_get`/`netctl_dhcp`/`netctl_set`
//! (`SYS_NETCTL` 102).  The order is deliberately **runtime first, store
//! second** for every Apply:
//!
//! * hostname: validate -> `hostname_set` -> write the store;
//! * network: validate -> `netctl_set` or bounded `netctl_dhcp` -> store;
//! * theme: set the in-process palette -> store.
//!
//! A runtime failure leaves the store untouched.  A store failure after a
//! successful runtime apply is reported as a partial failure (never silently
//! claimed as saved).
//!
//! This window is *not* a security boundary: the serial console and desktop
//! session run as uid 0 and there is no authentication, PAM, user separation
//! or settings daemon in M1.

#![allow(dead_code)]

use alloc::format;
use alloc::string::{String, ToString};

use crate::theme::{self, color, radius};
use crate::ui::{Canvas, Color, Rect};

// evdev key codes used by the window-level editor (the shell owns the
// complete map; these are the subset a text field and focus ring need).
const KEY_ESC: u32 = 1;
const KEY_BACKSPACE: u32 = 14;
const KEY_TAB: u32 = 15;
const KEY_ENTER: u32 = 28;
const KEY_U: u32 = 22;
const KEY_HOME: u32 = 102;
const KEY_LEFT: u32 = 105;
const KEY_RIGHT: u32 = 106;
const KEY_END: u32 = 107;
const KEY_DELETE: u32 = 111;

const MOD_SHIFT: u32 = 1;
const MOD_CTRL: u32 = 4;
const MOD_ALT: u32 = 8;
const MOD_META: u32 = 64;

pub const TITLE: &str = "Settings";
pub const APP_ID: &str = "ferrum.settings";
pub const BODY_W: i32 = 660;
pub const BODY_H: i32 = 480;

const OS_NAME: &str = "FerrumOS";
/// Must track `tools/alpha_release.py`'s `RELEASE_VERSION`.  This is a second
/// copy of the product version (the Settings About pane runs in the native
/// desktop, not through any build-time substitution), so a release bump has to
/// update it too — the 0.1.1 bump missed it and the Settings GUI gate failed
/// on the stale `0.1.0-alpha.1` string.
const OS_VERSION: &str = "0.1.2";
const ABI_TEXT: &str = "native ABI v2 (syscall)";
const STORE_PATH: &str = "/disk/etc/ferrum/settings.conf";

const FIELD_HOSTNAME_MAX: usize = 64;
const FIELD_ADDR_MAX: usize = 15;
const FIELD_PREFIX_MAX: usize = 2;
const STATUS_MAX: usize = 120;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    System,
    Network,
    Appearance,
    About,
}

impl Tab {
    fn name(self) -> &'static str {
        match self {
            Tab::System => "system",
            Tab::Network => "network",
            Tab::Appearance => "appearance",
            Tab::About => "about",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Tab::System => "System",
            Tab::Network => "Network",
            Tab::Appearance => "Appearance",
            Tab::About => "About",
        }
    }

    fn subtitle(self) -> &'static str {
        match self {
            Tab::System => "identity, release and link",
            Tab::Network => "DHCP or static IPv4 through SYS_NETCTL",
            Tab::Appearance => "desktop palette (stored in settings.conf)",
            Tab::About => "release, ABI and limits",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Tab(Tab),
    Hostname,
    ModeDhcp,
    ModeStatic,
    Ip,
    Prefix,
    Gw,
    Dns,
    Theme(usize),
    /// Compositor layout toggle on the Appearance pane: master/stack tiling
    /// versus floating.  Persisted to `desktop.tiling` so the compositor
    /// starts in the chosen mode without a hand-typed `--tiling`.
    Tiling,
    Apply,
    Revert,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The event did not change anything visible.
    Ignored,
    /// Repaint the Settings window.
    Repaint,
    /// The live palette changed: the shell must repaint chrome/wallpaper.
    ThemeChanged,
    /// The user asked to close the window (Esc).
    CloseWindow,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StatusKind {
    Info,
    Ok,
    Err,
}

#[derive(Clone, Copy)]
struct Field {
    buf: [u8; 64],
    len: usize,
    caret: usize,
}

impl Field {
    const fn empty() -> Field {
        Field { buf: [0; 64], len: 0, caret: 0 }
    }

    fn set(&mut self, value: &[u8]) {
        let n = value.len().min(self.buf.len());
        self.buf[..n].copy_from_slice(&value[..n]);
        self.len = n;
        self.caret = n;
    }

    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    fn text(&self) -> &str {
        core::str::from_utf8(self.as_bytes()).unwrap_or("?")
    }

    fn insert(&mut self, ch: u8, max: usize) -> bool {
        if !(0x20..0x7f).contains(&ch) || self.len >= max || self.len >= self.buf.len() {
            return false;
        }
        for i in (self.caret..self.len).rev() {
            self.buf[i + 1] = self.buf[i];
        }
        self.buf[self.caret] = ch;
        self.caret += 1;
        self.len += 1;
        true
    }

    fn backspace(&mut self) -> bool {
        if self.caret == 0 {
            return false;
        }
        let at = self.caret - 1;
        for i in at..self.len.saturating_sub(1) {
            self.buf[i] = self.buf[i + 1];
        }
        self.len -= 1;
        self.caret = at;
        true
    }

    fn delete(&mut self) -> bool {
        if self.caret >= self.len {
            return false;
        }
        for i in self.caret..self.len.saturating_sub(1) {
            self.buf[i] = self.buf[i + 1];
        }
        self.len -= 1;
        true
    }

    fn clear(&mut self) {
        self.len = 0;
        self.caret = 0;
    }

    fn move_to(&mut self, to: usize) -> bool {
        let target = to.min(self.len);
        let changed = target != self.caret;
        self.caret = target;
        changed
    }
}

struct Layout {
    left: Rect,
    tabs: [Rect; 4],
    rx: i32,
    rw: i32,
    status_y: i32,
    hostname: Rect,
    mode_dhcp: Rect,
    mode_static: Rect,
    ip: Rect,
    prefix: Rect,
    gw: Rect,
    dns: Rect,
    themes: [Rect; 2],
    /// Master/stack tiling toggle on the Appearance pane.
    tiling: Rect,
    apply: Rect,
    revert: Rect,
}

impl Layout {
    fn new(clip: Rect) -> Layout {
        let left = Rect::new(clip.x, clip.y, 152, clip.h);
        let rx = clip.x + 164;
        let rw = (clip.w - 176).max(140);
        let mut tabs = [Rect::empty(); 4];
        for (i, r) in tabs.iter_mut().enumerate() {
            *r = Rect::new(clip.x + 8, clip.y + 34 + i as i32 * 40, 136, 32);
        }
        let label_w = 92;
        let fx = rx + label_w;
        let fw = (rw - label_w).max(90);
        let btn_y = clip.bottom() - 38;
        Layout {
            left,
            tabs,
            rx,
            rw,
            status_y: clip.bottom() - 64,
            hostname: Rect::new(fx, clip.y + 70, fw, 26),
            mode_dhcp: Rect::new(rx, clip.y + 60, 104, 26),
            mode_static: Rect::new(rx + 112, clip.y + 60, 104, 26),
            ip: Rect::new(fx, clip.y + 96, fw, 26),
            prefix: Rect::new(fx, clip.y + 128, 64, 26),
            gw: Rect::new(fx, clip.y + 160, fw, 26),
            dns: Rect::new(fx, clip.y + 192, fw, 26),
            themes: [
                Rect::new(rx, clip.y + 64, rw, 56),
                Rect::new(rx, clip.y + 128, rw, 56),
            ],
            // Below the two palette cards, above the status line.
            tiling: Rect::new(rx, clip.y + 204, rw, 32),
            apply: Rect::new(rx, btn_y, 104, 26),
            revert: Rect::new(rx + 112, btn_y, 104, 26),
        }
    }
}

pub struct SettingsApp {
    tab: Tab,
    focus: Focus,
    hostname: Field,
    ip: Field,
    prefix: Field,
    gw: Field,
    dns: Field,
    mode: u8,
    store: crate::Settings,
    store_found: bool,
    store_truncated: bool,
    /// Last persisted theme value as text (it may be unknown to the palette
    /// layer, e.g. a CLI-set `ferrum-dark`).
    stored_theme: Field,
    live_hostname: Field,
    live_net: crate::NetCtlResp,
    live_err: isize,
    /// Cached `/etc/version`; re-read on open, not on every one-second tick.
    os_release: String,
    status: String,
    status_kind: StatusKind,
    clip: Rect,
    geom_dirty: bool,
    opened_logged: bool,
}

impl SettingsApp {
    pub fn new() -> SettingsApp {
        let mut app = SettingsApp {
            tab: Tab::System,
            focus: Focus::Tab(Tab::System),
            hostname: Field::empty(),
            ip: Field::empty(),
            prefix: Field::empty(),
            gw: Field::empty(),
            dns: Field::empty(),
            mode: crate::NET_MODE_DHCP,
            store: crate::Settings::defaults(),
            store_found: false,
            store_truncated: false,
            stored_theme: Field::empty(),
            live_hostname: Field::empty(),
            live_net: crate::NetCtlResp::zeroed(),
            live_err: 0,
            os_release: read_small(b"/etc/version", 80)
                .unwrap_or_else(|| String::from("FerrumOS")),
            status: String::new(),
            status_kind: StatusKind::Info,
            clip: Rect::empty(),
            geom_dirty: true,
            opened_logged: false,
        };
        app.reload_store();
        app.set_status(
            StatusKind::Info,
            "Tab edits fields, Enter applies, Esc closes",
        );
        app
    }

    pub fn invalidate_layout(&mut self) {
        self.geom_dirty = true;
    }

    /// Refresh the cached live hostname/link values for the one-second shell
    /// tick.  Cheap `SYS_HOSTNAME`/`SYS_NETCTL GET` calls only.
    pub fn tick_live(&mut self) {
        self.refresh_live();
    }

    /// Reload the store into the form and live syscall values.  This does not
    /// change runtime state.
    fn reload_store(&mut self) {
        let load = crate::load_settings();
        self.store = load.settings;
        self.store_found = load.found;
        self.store_truncated = load.truncated;
        self.load_form_from_store();
        self.refresh_live();
    }

    fn load_form_from_store(&mut self) {
        let s = self.store;
        self.hostname.set(s.hostname());
        self.mode = s.net_mode;
        let mut buf = [0u8; 16];
        let n = crate::format_ip(s.ip, &mut buf);
        self.ip.set(&buf[..n]);
        let mut pbuf = [0u8; 2];
        let pn = crate::push_dec(s.prefix as u32, &mut pbuf, 0);
        self.prefix.set(&pbuf[..pn]);
        let n = crate::format_ip(s.gw, &mut buf);
        self.gw.set(&buf[..n]);
        let n = crate::format_ip(s.dns, &mut buf);
        self.dns.set(&buf[..n]);
        self.stored_theme.set(s.theme());
    }

    fn refresh_live(&mut self) {
        let mut hn = [0u8; 64];
        match crate::hostname_get(&mut hn) {
            Ok(n) => self.live_hostname.set(&hn[..n]),
            Err(_) => {
                self.live_hostname.clear();
                self.live_hostname.set(b"?");
            }
        }
        self.live_net = crate::NetCtlResp::zeroed();
        self.live_err = crate::netctl_get(&mut self.live_net);
    }

    fn set_status(&mut self, kind: StatusKind, text: &str) {
        let mut s = String::from(text);
        if s.len() > STATUS_MAX {
            s.truncate(STATUS_MAX);
        }
        self.status = s;
        self.status_kind = kind;
    }

    pub fn log_open(&mut self, id: usize) {
        if self.opened_logged {
            return;
        }
        self.opened_logged = true;
        crate::dlog!(
            "DESKTOP-SETTINGS open=1 id={} tab={} store={} truncated={} hostname=\"{}\" mode={} theme=\"{}\" live_hostname=\"{}\" live_err={} present={} link={} ip={} source={}",
            id,
            self.tab.name(),
            if self.store_found { "loaded" } else { "defaults" },
            self.store_truncated as u8,
            self.hostname.text(),
            mode_name(self.mode),
            self.stored_theme.text(),
            self.live_hostname.text(),
            self.live_err,
            self.live_net.present,
            self.live_net.link,
            ip_text(self.live_net.ip),
            source_name(self.live_net.source)
        );
    }

    fn log_geometry(&mut self, l: &Layout) {
        if !self.geom_dirty {
            return;
        }
        self.geom_dirty = false;
        let tab = self.tab.name();
        for (i, t) in [Tab::System, Tab::Network, Tab::Appearance, Tab::About]
            .iter()
            .enumerate()
        {
            log_rect(tab, &format!("tab-{}", t.name()), l.tabs[i]);
        }
        match self.tab {
            Tab::System => {
                log_rect(tab, "field-hostname", l.hostname);
                log_rect(tab, "btn-apply", l.apply);
                log_rect(tab, "btn-revert", l.revert);
            }
            Tab::Network => {
                log_rect(tab, "mode-dhcp", l.mode_dhcp);
                log_rect(tab, "mode-static", l.mode_static);
                log_rect(tab, "field-ip", l.ip);
                log_rect(tab, "field-prefix", l.prefix);
                log_rect(tab, "field-gw", l.gw);
                log_rect(tab, "field-dns", l.dns);
                log_rect(tab, "btn-apply", l.apply);
                log_rect(tab, "btn-revert", l.revert);
            }
            Tab::Appearance => {
                log_rect(tab, "theme-ferrum", l.themes[0]);
                log_rect(tab, "theme-ember", l.themes[1]);
                log_rect(tab, "toggle-tiling", l.tiling);
            }
            Tab::About => {}
        }
    }

    fn set_tab(&mut self, tab: Tab) -> Outcome {
        if self.tab == tab {
            return Outcome::Ignored;
        }
        self.tab = tab;
        self.focus = Focus::Tab(tab);
        self.geom_dirty = true;
        // Per-tab status is cleared: an error from System must not look like a
        // Network verdict (or vice versa) after switching panes.
        self.status.clear();
        self.status_kind = StatusKind::Info;
        self.refresh_live();
        crate::dlog!("DESKTOP-SETTINGS-TAB tab={} focus=tab", tab.name());
        if tab == Tab::About {
            crate::dlog!(
                "DESKTOP-SETTINGS-ABOUT name={} version={} abi=native security=root-not-a-boundary",
                OS_NAME,
                OS_VERSION
            );
        }
        Outcome::Repaint
    }

    fn focus_order(&self) -> ([Focus; 12], usize) {
        let mut order = [Focus::Tab(Tab::System); 12];
        let static_tabs = [
            Focus::Tab(Tab::System),
            Focus::Tab(Tab::Network),
            Focus::Tab(Tab::Appearance),
            Focus::Tab(Tab::About),
        ];
        for (i, f) in static_tabs.iter().enumerate() {
            order[i] = *f;
        }
        let mut n = 4usize;
        let extra: &[Focus] = match self.tab {
            Tab::System => &[
                Focus::Hostname,
                Focus::Apply,
                Focus::Revert,
            ],
            Tab::Network => &[
                Focus::ModeDhcp,
                Focus::ModeStatic,
                Focus::Ip,
                Focus::Prefix,
                Focus::Gw,
                Focus::Dns,
                Focus::Apply,
                Focus::Revert,
            ],
            Tab::Appearance => &[
                Focus::Theme(0),
                Focus::Theme(1),
                Focus::Tiling,
                Focus::Revert,
            ],
            Tab::About => &[],
        };
        for f in extra {
            if n < order.len() {
                order[n] = *f;
                n += 1;
            }
        }
        (order, n)
    }

    fn move_focus(&mut self, forward: bool) -> Outcome {
        let (order, n) = self.focus_order();
        let pos = order[..n].iter().position(|f| *f == self.focus);
        let next = match pos {
            Some(p) => {
                if forward {
                    (p + 1) % n
                } else {
                    (p + n - 1) % n
                }
            }
            None => 0,
        };
        self.focus = order[next];
        crate::dlog!(
            "DESKTOP-SETTINGS-FOCUS tab={} item={}",
            self.tab.name(),
            focus_name(self.focus)
        );
        Outcome::Repaint
    }

    fn field_for(&mut self, focus: Focus) -> Option<(&mut Field, usize)> {
        match focus {
            Focus::Hostname => Some((&mut self.hostname, FIELD_HOSTNAME_MAX)),
            Focus::Ip => Some((&mut self.ip, FIELD_ADDR_MAX)),
            Focus::Prefix => Some((&mut self.prefix, FIELD_PREFIX_MAX)),
            Focus::Gw => Some((&mut self.gw, FIELD_ADDR_MAX)),
            Focus::Dns => Some((&mut self.dns, FIELD_ADDR_MAX)),
            _ => None,
        }
    }

    fn edit_key(&mut self, key: u32, mods: u32) -> Outcome {
        let focus = self.focus;
        let field = self.field_for(focus);
        let Some((f, max)) = field else { return Outcome::Ignored };
        let shift = mods & MOD_SHIFT != 0;
        let ctrl = mods & MOD_CTRL != 0;
        if ctrl {
            if key == KEY_U {
                f.clear();
                return Outcome::Repaint;
            }
            return Outcome::Ignored;
        }
        let changed = match key {
            KEY_BACKSPACE => f.backspace(),
            KEY_DELETE => f.delete(),
            KEY_LEFT => f.move_to(f.caret.saturating_sub(1)),
            KEY_RIGHT => f.move_to(f.caret.saturating_add(1)),
            KEY_HOME => f.move_to(0),
            KEY_END => f.move_to(f.len),
            _ => {
                let mut buf = [0u8; 8];
                let n = crate::shell::term_key_bytes(key, if shift { MOD_SHIFT } else { 0 }, &mut buf);
                if n == 1 && (0x20..0x7f).contains(&buf[0]) {
                    f.insert(buf[0], max)
                } else {
                    false
                }
            }
        };
        if changed {
            Outcome::Repaint
        } else {
            Outcome::Ignored
        }
    }

    pub fn handle_key(&mut self, key: u32, mods: u32) -> Outcome {
        if mods & MOD_META != 0 {
            return Outcome::Ignored;
        }
        if key == KEY_ESC {
            return Outcome::CloseWindow;
        }
        if mods & MOD_ALT != 0 {
            return Outcome::Ignored;
        }
        if key == KEY_TAB {
            return self.move_focus(mods & MOD_SHIFT == 0);
        }
        if key == KEY_ENTER {
            return self.activate_focus();
        }
        let focus = self.focus;
        let editing = matches!(
            focus,
            Focus::Hostname | Focus::Ip | Focus::Prefix | Focus::Gw | Focus::Dns
        );
        if editing {
            return self.edit_key(key, mods);
        }
        Outcome::Ignored
    }

    fn activate_focus(&mut self) -> Outcome {
        match self.focus {
            Focus::Tab(t) => self.set_tab(t),
            Focus::Hostname => self.apply_hostname(),
            Focus::ModeDhcp => self.set_mode(crate::NET_MODE_DHCP),
            Focus::ModeStatic => self.set_mode(crate::NET_MODE_STATIC),
            Focus::Ip | Focus::Prefix | Focus::Gw | Focus::Dns => self.apply_network(),
            Focus::Theme(i) => self.apply_theme(i),
            Focus::Tiling => self.toggle_tiling(),
            Focus::Apply => match self.tab {
                Tab::System => self.apply_hostname(),
                Tab::Network => self.apply_network(),
                _ => Outcome::Ignored,
            },
            Focus::Revert => self.revert(),
        }
    }

    fn set_mode(&mut self, mode: u8) -> Outcome {
        self.mode = mode;
        self.focus = if mode == crate::NET_MODE_STATIC {
            Focus::ModeStatic
        } else {
            Focus::ModeDhcp
        };
        crate::dlog!("DESKTOP-SETTINGS-MODE mode={} applied=0", mode_name(mode));
        Outcome::Repaint
    }

    fn focus_on(&mut self, focus: Focus) -> Outcome {
        self.focus = focus;
        crate::dlog!(
            "DESKTOP-SETTINGS-FOCUS tab={} item={}",
            self.tab.name(),
            focus_name(focus)
        );
        Outcome::Repaint
    }

    pub fn handle_click(&mut self, x: i32, y: i32) -> Outcome {
        let l = Layout::new(self.clip);
        if self.clip.is_empty() {
            return Outcome::Ignored;
        }
        for (i, t) in [Tab::System, Tab::Network, Tab::Appearance, Tab::About]
            .iter()
            .enumerate()
        {
            if l.tabs[i].contains(x, y) {
                return self.set_tab(*t);
            }
        }
        match self.tab {
            Tab::System => {
                if l.hostname.contains(x, y) {
                    return self.focus_on(Focus::Hostname);
                }
                if l.apply.contains(x, y) {
                    self.focus = Focus::Apply;
                    return self.apply_hostname();
                }
                if l.revert.contains(x, y) {
                    self.focus = Focus::Revert;
                    return self.revert();
                }
            }
            Tab::Network => {
                if l.mode_dhcp.contains(x, y) {
                    return self.set_mode(crate::NET_MODE_DHCP);
                }
                if l.mode_static.contains(x, y) {
                    return self.set_mode(crate::NET_MODE_STATIC);
                }
                if l.ip.contains(x, y) {
                    return self.focus_on(Focus::Ip);
                }
                if l.prefix.contains(x, y) {
                    return self.focus_on(Focus::Prefix);
                }
                if l.gw.contains(x, y) {
                    return self.focus_on(Focus::Gw);
                }
                if l.dns.contains(x, y) {
                    return self.focus_on(Focus::Dns);
                }
                if l.apply.contains(x, y) {
                    self.focus = Focus::Apply;
                    return self.apply_network();
                }
                if l.revert.contains(x, y) {
                    self.focus = Focus::Revert;
                    return self.revert();
                }
            }
            Tab::Appearance => {
                if l.themes[0].contains(x, y) {
                    return self.apply_theme(0);
                }
                if l.themes[1].contains(x, y) {
                    return self.apply_theme(1);
                }
                if l.tiling.contains(x, y) {
                    self.focus = Focus::Tiling;
                    return self.toggle_tiling();
                }
                if l.revert.contains(x, y) {
                    self.focus = Focus::Revert;
                    return self.revert();
                }
            }
            Tab::About => {}
        }
        Outcome::Ignored
    }

    fn apply_hostname(&mut self) -> Outcome {
        let value = self.hostname.as_bytes().to_vec();
        if !crate::valid_hostname(&value) {
            self.set_status(
                StatusKind::Err,
                "Hostname rejected: 1..64 of A-Z a-z 0-9 . _ -",
            );
            crate::dlog!(
                "DESKTOP-SETTINGS-REJECT kind=hostname reason=invalid value=\"{}\" store=unchanged",
                field_text(&value)
            );
            return Outcome::Repaint;
        }
        // Validate against the shared store *before* touching the runtime, so
        // a store-level rejection cannot leave a half-applied hostname.
        let mut cand = crate::load_settings().settings;
        if !cand.set(b"hostname", &value) {
            self.set_status(StatusKind::Err, "Hostname rejected by settings_core");
            crate::dlog!(
                "DESKTOP-SETTINGS-REJECT kind=hostname reason=settings_core value=\"{}\" store=unchanged",
                field_text(&value)
            );
            return Outcome::Repaint;
        }
        let e = crate::hostname_set(&value);
        if e < 0 {
            self.set_status(
                StatusKind::Err,
                &format!("Hostname runtime apply failed (errno {})", e),
            );
            crate::dlog!(
                "DESKTOP-SETTINGS-APPLY kind=hostname value=\"{}\" runtime=err errno={} store=unchanged",
                field_text(&value),
                e
            );
            return Outcome::Repaint;
        }
        let se = crate::save_settings(&cand);
        self.refresh_live();
        if se < 0 {
            self.set_status(
                StatusKind::Err,
                &format!(
                    "Partial: hostname applied live; store save failed (errno {})",
                    se
                ),
            );
            crate::dlog!(
                "DESKTOP-SETTINGS-APPLY kind=hostname value=\"{}\" runtime=ok store=err errno={} live_hostname=\"{}\"",
                field_text(&value),
                se,
                self.live_hostname.text()
            );
            return Outcome::Repaint;
        }
        self.store = cand;
        self.store_found = true;
        self.set_status(StatusKind::Ok, "Hostname applied and saved");
        crate::dlog!(
            "DESKTOP-SETTINGS-APPLY kind=hostname value=\"{}\" runtime=ok store=ok live_hostname=\"{}\"",
            field_text(&value),
            self.live_hostname.text()
        );
        Outcome::Repaint
    }

    fn dhcp_with_retry(out: &mut crate::NetCtlResp) -> isize {
        let mut last = 0isize;
        for _ in 0..8 {
            last = crate::netctl_dhcp(5000, out);
            if last != crate::EAGAIN {
                return last;
            }
            let _ = crate::sleep(200);
        }
        last
    }

    fn apply_network(&mut self) -> Outcome {
        let mode = self.mode;
        let mut cand = crate::load_settings().settings;
        let mut r = crate::NetCtlResp::zeroed();
        let e;
        if mode == crate::NET_MODE_STATIC {
            let Some(ip) = crate::parse_ipv4(self.ip.as_bytes()) else {
                return self.reject_net("net.ip", "invalid IPv4 address", self.ip);
            };
            let Some(prefix) = crate::parse_prefix(self.prefix.as_bytes()) else {
                return self.reject_net("net.prefix", "prefix must be 1..32", self.prefix);
            };
            let Some(gw) = crate::parse_ipv4(self.gw.as_bytes()) else {
                return self.reject_net("net.gw", "invalid IPv4 gateway", self.gw);
            };
            let Some(dns) = crate::parse_ipv4(self.dns.as_bytes()) else {
                return self.reject_net("net.dns", "invalid IPv4 DNS server", self.dns);
            };
            if !(1..=32).contains(&prefix)
                || gw == 0
                || !crate::valid_static_ipv4(ip, crate::ipv4_mask(prefix), gw, dns)
            {
                return self.reject_net(
                    "net",
                    "unicast address and contiguous mask required",
                    self.ip,
                );
            }
            let mut pbuf = [0u8; 2];
            let pn = crate::push_dec(prefix as u32, &mut pbuf, 0);
            if !cand.set(b"net.mode", b"static")
                || !cand.set(b"net.ip", self.ip.as_bytes())
                || !cand.set(b"net.prefix", &pbuf[..pn])
                || !cand.set(b"net.gw", self.gw.as_bytes())
                || !cand.set(b"net.dns", self.dns.as_bytes())
            {
                self.set_status(StatusKind::Err, "Static values rejected by settings_core");
                return Outcome::Repaint;
            }
            e = crate::netctl_set(
                ip.to_be_bytes(),
                prefix,
                gw.to_be_bytes(),
                dns.to_be_bytes(),
                &mut r,
            );
        } else {
            if !cand.set(b"net.mode", b"dhcp") {
                self.set_status(StatusKind::Err, "DHCP mode rejected by settings_core");
                return Outcome::Repaint;
            }
            e = Self::dhcp_with_retry(&mut r);
        }
        if e < 0 {
            self.refresh_live();
            self.set_status(
                StatusKind::Err,
                &format!(
                    "Network runtime apply failed (errno {}); store unchanged",
                    e
                ),
            );
            crate::dlog!(
                "DESKTOP-SETTINGS-APPLY kind=network mode={} runtime=err errno={} store=unchanged live_ip={} source={}",
                mode_name(mode),
                e,
                ip_text(self.live_net.ip),
                source_name(self.live_net.source)
            );
            return Outcome::Repaint;
        }
        self.live_net = r;
        let se = crate::save_settings(&cand);
        if se < 0 {
            self.set_status(
                StatusKind::Err,
                &format!(
                    "Partial: network applied live; store save failed (errno {})",
                    se
                ),
            );
            crate::dlog!(
                "DESKTOP-SETTINGS-APPLY kind=network mode={} runtime=ok store=err errno={} live_ip={} source={}",
                mode_name(mode),
                se,
                ip_text(r.ip),
                source_name(r.source)
            );
            return Outcome::Repaint;
        }
        self.store = cand;
        self.store_found = true;
        self.set_status(StatusKind::Ok, "Network applied and saved");
        crate::dlog!(
            "DESKTOP-SETTINGS-APPLY kind=network mode={} ip={} prefix={} gw={} dns={} runtime=ok store=ok live_ip={} source={} lease_s={}",
            mode_name(mode),
            ip_text(r.ip),
            prefix_for_mask(r.mask),
            ip_text(r.gw),
            ip_text(r.dns),
            ip_text(r.ip),
            source_name(r.source),
            r.lease_remaining_s
        );
        Outcome::Repaint
    }

    fn reject_net(&mut self, field: &str, reason: &str, value: Field) -> Outcome {
        self.set_status(StatusKind::Err, &format!("{}: {}", field, reason));
        crate::dlog!(
            "DESKTOP-SETTINGS-REJECT kind={} reason=\"{}\" value=\"{}\" store=unchanged",
            field,
            reason,
            value.text()
        );
        Outcome::Repaint
    }

    /// Flip the compositor layout between master/stack tiling and floating.
    ///
    /// The setting is persisted, not just applied: the compositor is a
    /// separate process started by the shell, so the only way this choice can
    /// survive a session is for the next `gui` to read it back.  Saving first
    /// and reporting a partial on failure matches `apply_theme` -- there is no
    /// runtime compositor to reconfigure from inside the GUI, and pretending
    /// the current session changed would be false.
    fn toggle_tiling(&mut self) -> Outcome {
        let next = !self.store.desktop_tiling;
        let mut cand = crate::load_settings().settings;
        let key: &[u8] = if next { b"on" } else { b"off" };
        if !cand.set(b"desktop.tiling", key) {
            self.set_status(StatusKind::Err, "Tiling rejected by settings_core");
            return Outcome::Repaint;
        }
        let se = crate::save_settings(&cand);
        if se < 0 {
            self.set_status(
                StatusKind::Err,
                &format!("Layout not saved (errno {}); unchanged", se),
            );
            crate::dlog!(
                "DESKTOP-SETTINGS-APPLY kind=tiling value=\"{}\" runtime=na store=err errno={}",
                if next { "on" } else { "off" },
                se
            );
            return Outcome::Repaint;
        }
        self.store = cand;
        self.store_found = true;
        self.set_status(
            StatusKind::Ok,
            if next {
                "Tiling saved: the next session starts in master/stack"
            } else {
                "Floating saved: the next session starts floating"
            },
        );
        crate::dlog!(
            "DESKTOP-SETTINGS-APPLY kind=tiling value=\"{}\" runtime=na store=ok",
            if next { "on" } else { "off" }
        );
        Outcome::Repaint
    }

    fn apply_theme(&mut self, idx: usize) -> Outcome {
        let variant = if idx == 1 { 1u8 } else { 0u8 };
        let key = theme::key_for(variant);
        let mut cand = crate::load_settings().settings;
        if !cand.set(b"theme", key) {
            self.set_status(StatusKind::Err, "Theme rejected by settings_core");
            return Outcome::Repaint;
        }
        theme::set_variant(variant);
        let se = crate::save_settings(&cand);
        self.stored_theme.set(key);
        if se < 0 {
            self.set_status(
                StatusKind::Err,
                &format!(
                    "Partial: {} palette applied; store save failed (errno {})",
                    theme::name_for(variant),
                    se
                ),
            );
            crate::dlog!(
                "DESKTOP-SETTINGS-APPLY kind=theme value=\"{}\" palette={} runtime=ok store=err errno={}",
                field_text(key),
                theme::name_for(variant),
                se
            );
            return Outcome::ThemeChanged;
        }
        self.store = cand;
        self.store_found = true;
        self.set_status(
            StatusKind::Ok,
            &format!("{} applied to the desktop and saved", theme::name_for(variant)),
        );
        crate::dlog!(
            "DESKTOP-SETTINGS-APPLY kind=theme value=\"{}\" palette={} runtime=ok store=ok",
            field_text(key),
            theme::name_for(variant)
        );
        Outcome::ThemeChanged
    }

    fn revert(&mut self) -> Outcome {
        let load = crate::load_settings();
        self.store = load.settings;
        self.store_found = load.found;
        self.store_truncated = load.truncated;
        self.load_form_from_store();
        let mut outcome = Outcome::Repaint;
        match self.tab {
            Tab::System => {
                let e = crate::hostname_set(self.store.hostname());
                if e < 0 {
                    self.set_status(
                        StatusKind::Err,
                        &format!("Revert applied store; hostname runtime failed (errno {})", e),
                    );
                } else {
                    self.set_status(StatusKind::Ok, "Reverted to saved hostname");
                }
                crate::dlog!(
                    "DESKTOP-SETTINGS-REVERT tab=system store={} runtime={} hostname=\"{}\"",
                    if load.found { "loaded" } else { "defaults" },
                    if e < 0 { "err" } else { "ok" },
                    field_text(self.store.hostname())
                );
            }
            Tab::Network => {
                let mut r = crate::NetCtlResp::zeroed();
                let e = if self.store.net_mode == crate::NET_MODE_STATIC {
                    crate::netctl_set(
                        self.store.ip.to_be_bytes(),
                        self.store.prefix,
                        self.store.gw.to_be_bytes(),
                        self.store.dns.to_be_bytes(),
                        &mut r,
                    )
                } else {
                    Self::dhcp_with_retry(&mut r)
                };
                if e >= 0 {
                    self.live_net = r;
                }
                self.refresh_live();
                if e < 0 {
                    self.set_status(
                        StatusKind::Err,
                        &format!("Reverted form; runtime apply failed (errno {})", e),
                    );
                } else {
                    self.set_status(StatusKind::Ok, "Reverted to saved network and re-applied it");
                }
                crate::dlog!(
                    "DESKTOP-SETTINGS-REVERT tab=network store={} runtime={} mode={} source={} live_ip={}",
                    if load.found { "loaded" } else { "defaults" },
                    if e < 0 { "err" } else { "ok" },
                    mode_name(self.store.net_mode),
                    source_name(self.live_net.source),
                    ip_text(self.live_net.ip)
                );
            }
            Tab::Appearance => {
                let stored_text = String::from(field_text(self.store.theme()));
                let stored_variant = theme::variant_for(stored_text.as_bytes());
                match stored_variant {
                    Some(v) => {
                        theme::set_variant(v);
                        outcome = Outcome::ThemeChanged;
                        self.set_status(
                            StatusKind::Ok,
                            &format!("Reverted to saved palette {}", theme::name_for(v)),
                        );
                        crate::dlog!(
                            "DESKTOP-SETTINGS-REVERT tab=appearance store={} runtime=ok theme=\"{}\" palette={}",
                            if load.found { "loaded" } else { "defaults" },
                            stored_text,
                            theme::name_for(v)
                        );
                    }
                    None => {
                        theme::set_variant(0);
                        outcome = Outcome::ThemeChanged;
                        self.set_status(
                            StatusKind::Err,
                            &format!(
                                "Saved theme \"{}\" has no palette; using {}",
                                stored_text,
                                theme::NAME
                            ),
                        );
                        crate::dlog!(
                            "DESKTOP-SETTINGS-REVERT tab=appearance store=loaded runtime=fallback stored=\"{}\" palette={} mapped=0",
                            stored_text,
                            theme::NAME
                        );
                    }
                }
            }
            Tab::About => {
                self.set_status(StatusKind::Info, "Reloaded saved values");
            }
        }
        self.refresh_live();
        crate::dlog!(
            "DESKTOP-SETTINGS-REVERT-DONE tab={} store={}",
            self.tab.name(),
            if load.found { "loaded" } else { "defaults" }
        );
        outcome
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn field_text(value: &[u8]) -> &str {
    core::str::from_utf8(value).unwrap_or("?")
}

fn mode_name(mode: u8) -> &'static str {
    if mode == crate::NET_MODE_STATIC {
        "static"
    } else {
        "dhcp"
    }
}

fn source_name(source: u32) -> &'static str {
    match source {
        crate::NETCTL_SOURCE_DHCP => "dhcp",
        crate::NETCTL_SOURCE_STATIC => "static",
        _ => "none",
    }
}

fn ip_text(ip: u32) -> String {
    let mut b = [0u8; 16];
    let n = crate::format_ip(ip, &mut b);
    String::from(field_text(&b[..n]))
}

fn prefix_for_mask(mask: u32) -> u8 {
    let mut p = 0u8;
    let mut m = mask;
    while m & 0x8000_0000 != 0 {
        p += 1;
        m <<= 1;
    }
    p
}

fn focus_name(f: Focus) -> &'static str {
    match f {
        Focus::Tab(Tab::System) => "tab-system",
        Focus::Tab(Tab::Network) => "tab-network",
        Focus::Tab(Tab::Appearance) => "tab-appearance",
        Focus::Tab(Tab::About) => "tab-about",
        Focus::Hostname => "field-hostname",
        Focus::ModeDhcp => "mode-dhcp",
        Focus::ModeStatic => "mode-static",
        Focus::Ip => "field-ip",
        Focus::Prefix => "field-prefix",
        Focus::Gw => "field-gw",
        Focus::Dns => "field-dns",
        Focus::Theme(0) => "theme-ferrum",
        Focus::Theme(_) => "theme-ember",
        Focus::Tiling => "tiling",
        Focus::Apply => "btn-apply",
        Focus::Revert => "btn-revert",
    }
}

fn log_rect(tab: &str, name: &str, r: Rect) {
    if r.is_empty() {
        return;
    }
    crate::dlog!(
        "DESKTOP-SETTINGS-RECT tab={} name={} x={} y={} w={} h={}",
        tab,
        name,
        r.x,
        r.y,
        r.w,
        r.h
    );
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
}

fn read_small(path: &[u8], max: usize) -> Option<String> {
    let fd = crate::open(path, 0);
    if fd < 0 {
        return None;
    }
    let fd = fd as usize;
    let mut out: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    let mut buf = [0u8; 128];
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

fn draw_tab(c: &mut Canvas, r: Rect, label: &str, active: bool, focused: bool) {
    let fill = if active {
        color::SURFACE2
    } else if focused {
        color::SURFACE1
    } else {
        theme::surface0()
    };
    c.round_rect(r, radius::SM, fill);
    if active {
        c.round_rect(Rect::new(r.x, r.y + 7, 3, r.h - 14), 2, theme::accent());
    }
    if focused && !active {
        c.stroke(r, theme::accent_dim(), 1);
    }
    c.text(
        r.x + 16,
        r.y + (r.h - 16) / 2,
        label,
        if active { color::TEXT } else { color::SUBTEXT },
        1,
    );
}

fn draw_field(c: &mut Canvas, r: Rect, f: &Field, focused: bool) {
    c.round_rect(r, radius::SM, theme::surface0());
    c.stroke(r, if focused { theme::accent() } else { color::BORDER_SOFT }, 1);
    let tx = r.x + 9;
    let ty = r.y + 5;
    let visible = (((r.w - 18) / 8).max(1)) as usize;
    let start = if f.caret >= visible {
        f.caret + 1 - visible
    } else {
        0
    };
    let end = f.len.min(start + visible);
    for (i, &ch) in f.buf[start..end].iter().enumerate() {
        let gx = tx + i as i32 * 8;
        c.glyph(gx, ty, if (0x20..0x7f).contains(&ch) { ch } else { b'?' }, color::TEXT, 1);
    }
    if focused && f.caret >= start && f.caret - start < visible {
        let cx = tx + (f.caret - start) as i32 * 8;
        c.fill(Rect::new(cx, ty - 1, 2, 18), theme::accent());
    }
}

fn draw_button(c: &mut Canvas, r: Rect, label: &str, primary: bool, focused: bool) {
    let fill = if primary {
        theme::accent()
    } else {
        color::SURFACE1
    };
    c.round_rect(r, radius::SM, fill);
    if focused {
        c.stroke(r, color::ACCENT_HI, 1);
    } else if !primary {
        c.stroke(r, color::BORDER_SOFT, 1);
    }
    let tw = Canvas::text_width(label, 1);
    c.text(
        r.x + (r.w - tw) / 2,
        r.y + (r.h - 16) / 2,
        label,
        if primary { color::BASE } else { color::TEXT },
        1,
    );
}

fn draw_mode(c: &mut Canvas, r: Rect, label: &str, active: bool, focused: bool) {
    c.round_rect(
        r,
        radius::SM,
        if active { theme::accent() } else { color::SURFACE1 },
    );
    if focused {
        c.stroke(r, color::ACCENT_HI, 1);
    } else if !active {
        c.stroke(r, color::BORDER_SOFT, 1);
    }
    let tw = Canvas::text_width(label, 1);
    c.text(
        r.x + (r.w - tw) / 2,
        r.y + (r.h - 16) / 2,
        label,
        if active { color::BASE } else { color::TEXT },
        1,
    );
}

fn draw_theme_card(c: &mut Canvas, r: Rect, idx: usize, selected: bool, focused: bool) {
    let name = if idx == 0 {
        "Ferrum Nocturne"
    } else {
        "Ferrum Ember"
    };
    let key = if idx == 0 { "ferrum" } else { "ember" };
    let v = idx as u8;
    c.round_rect(r, radius::MD, color::SURFACE1);
    if selected {
        c.round_rect(Rect::new(r.x, r.y + 8, 4, r.h - 16), 2, theme::accent());
    }
    c.stroke(
        r,
        if selected {
            theme::accent()
        } else if focused {
            theme::accent_dim()
        } else {
            color::BORDER_SOFT
        },
        1,
    );
    c.text(r.x + 16, r.y + 10, name, color::TEXT, 1);
    c.text(r.x + 16, r.y + 30, &format!("theme={}", key), color::MUTED, 1);
    // Palette preview swatches: accent, bar surface, wallpaper.
    let sx = r.right() - 78;
    let swatches = [
        theme::accent_for(v),
        theme::surface0_for(v),
        theme::wall_bottom_for(v),
    ];
    for (i, col) in swatches.iter().enumerate() {
        let sr = Rect::new(sx + i as i32 * 18, r.y + 20, 14, 14);
        c.round_rect(sr, 3, *col);
        c.stroke(sr, color::BORDER_SOFT, 1);
    }
    if selected {
        c.circle(r.right() - 16, r.y + 14, 3, theme::accent());
    }
}

fn draw_row(c: &mut Canvas, x: i32, y: i32, w: i32, label: &str, value: &str, ink: Color) {
    c.text_clipped(x, y, label, 104, color::MUTED, 1);
    c.text_clipped(x + 108, y, value, w - 108, ink, 1);
}

impl SettingsApp {
    pub fn render(&mut self, c: &mut Canvas) {
        let clip = c.clip();
        self.clip = clip;
        let l = Layout::new(clip);
        let uptime = crate::uptime();
        c.fill(clip, color::WINDOW);
        c.fill(l.left, theme::surface0());
        c.fill(Rect::new(l.left.right() - 1, l.left.y, 1, l.left.h), color::BORDER_SOFT);
        c.text_tracked(clip.x + 16, clip.y + 12, "SETTINGS", color::FAINT, 1, 1);
        for (i, tab) in [Tab::System, Tab::Network, Tab::Appearance, Tab::About]
            .iter()
            .enumerate()
        {
            draw_tab(
                c,
                l.tabs[i],
                tab.label(),
                *tab == self.tab,
                self.focus == Focus::Tab(*tab),
            );
        }
        let footer = clip.bottom() - 58;
        c.text(clip.x + 16, footer, "Tab / Shift+Tab", color::FAINT, 1);
        c.text(clip.x + 16, footer + 16, "Enter  apply", color::FAINT, 1);
        c.text(clip.x + 16, footer + 32, "Esc    close", color::FAINT, 1);

        c.text(l.rx, clip.y + 14, self.tab.label(), color::TEXT, 1);
        c.text(l.rx, clip.y + 32, self.tab.subtitle(), color::MUTED, 1);
        c.fill(Rect::new(l.rx, clip.y + 52, l.rw, 1), color::BORDER_SOFT);

        match self.tab {
            Tab::System => self.render_system(c, &l, uptime),
            Tab::Network => self.render_network(c, &l),
            Tab::Appearance => self.render_appearance(c, &l),
            Tab::About => self.render_about(c, &l),
        }

        // Status line (all tabs): green ok, red error, muted info.
        let ink = match self.status_kind {
            StatusKind::Ok => color::GREEN,
            StatusKind::Err => color::RED,
            StatusKind::Info => color::MUTED,
        };
        if !self.status.is_empty() {
            c.text_clipped(l.rx, l.status_y, &self.status, l.rw, ink, 1);
        }
        self.log_geometry(&l);
    }

    fn render_system(&mut self, c: &mut Canvas, l: &Layout, uptime: u64) {
        c.text(l.rx, l.hostname.y + 5, "Hostname", color::MUTED, 1);
        draw_field(c, l.hostname, &self.hostname, self.focus == Focus::Hostname);
        let y = l.hostname.bottom() + 16;
        draw_row(c, l.rx, y, l.rw, "Live hostname", self.live_hostname.text(), color::TEXT);
        draw_row(c, l.rx, y + 20, l.rw, "OS", &self.os_release, color::SUBTEXT);
        draw_row(c, l.rx, y + 40, l.rw, "Release", OS_VERSION, color::SUBTEXT);
        draw_row(c, l.rx, y + 60, l.rw, "Uptime", &human_uptime(uptime), color::SUBTEXT);
        draw_row(c, l.rx, y + 80, l.rw, "ABI", ABI_TEXT, color::SUBTEXT);
        let (link, addr) = if self.live_net.present == 0 || self.live_err < 0 {
            ("unavailable".to_string(), "no supported NIC".to_string())
        } else {
            (
                if self.live_net.link != 0 { "up" } else { "down" }.to_string(),
                format!(
                    "{}/{} ({})",
                    ip_text(self.live_net.ip),
                    prefix_for_mask(self.live_net.mask),
                    source_name(self.live_net.source)
                ),
            )
        };
        draw_row(c, l.rx, y + 100, l.rw, "Link", &link, color::TEXT);
        draw_row(c, l.rx, y + 120, l.rw, "Interface", &addr, color::TEXT);
        draw_button(c, l.apply, "Apply", true, self.focus == Focus::Apply);
        draw_button(c, l.revert, "Revert", false, self.focus == Focus::Revert);
    }

    fn render_network(&mut self, c: &mut Canvas, l: &Layout) {
        draw_mode(
            c,
            l.mode_dhcp,
            "DHCP",
            self.mode == crate::NET_MODE_DHCP,
            self.focus == Focus::ModeDhcp,
        );
        draw_mode(
            c,
            l.mode_static,
            "Static",
            self.mode == crate::NET_MODE_STATIC,
            self.focus == Focus::ModeStatic,
        );
        c.text(l.rx, l.ip.y + 5, "Address", color::MUTED, 1);
        draw_field(c, l.ip, &self.ip, self.focus == Focus::Ip);
        c.text(l.rx, l.prefix.y + 5, "Prefix", color::MUTED, 1);
        draw_field(c, l.prefix, &self.prefix, self.focus == Focus::Prefix);
        c.text(l.rx, l.gw.y + 5, "Gateway", color::MUTED, 1);
        draw_field(c, l.gw, &self.gw, self.focus == Focus::Gw);
        c.text(l.rx, l.dns.y + 5, "DNS", color::MUTED, 1);
        draw_field(c, l.dns, &self.dns, self.focus == Focus::Dns);
        let y = l.dns.bottom() + 18;
        if self.live_err < 0 {
            draw_row(c, l.rx, y, l.rw, "Live", "netctl GET failed", color::RED);
        } else if self.live_net.present == 0 {
            draw_row(c, l.rx, y, l.rw, "Live", "no supported NIC", color::MUTED);
        } else {
            let link = if self.live_net.link != 0 { "up" } else { "down" };
            draw_row(c, l.rx, y, l.rw, "Link", link, color::TEXT);
            draw_row(
                c,
                l.rx,
                y + 18,
                l.rw,
                "Live address",
                &format!(
                    "{}/{}",
                    ip_text(self.live_net.ip),
                    prefix_for_mask(self.live_net.mask)
                ),
                color::TEXT,
            );
            draw_row(
                c,
                l.rx,
                y + 36,
                l.rw,
                "Source",
                source_name(self.live_net.source),
                color::SUBTEXT,
            );
            let lease = if self.live_net.dhcp_leased != 0 {
                format!(
                    "{} via {}, {}s left",
                    ip_text(self.live_net.ip),
                    ip_text(self.live_net.dhcp_server),
                    self.live_net.lease_remaining_s
                )
            } else {
                String::from("none")
            };
            draw_row(c, l.rx, y + 54, l.rw, "DHCP lease", &lease, color::SUBTEXT);
            draw_row(
                c,
                l.rx,
                y + 72,
                l.rw,
                "DHCP tries",
                &format!(
                    "{} attempts, {} failures",
                    self.live_net.dhcp_attempts, self.live_net.dhcp_failures
                ),
                color::MUTED,
            );
        }
        draw_button(c, l.apply, "Apply", true, self.focus == Focus::Apply);
        draw_button(c, l.revert, "Revert", false, self.focus == Focus::Revert);
    }

    fn render_appearance(&mut self, c: &mut Canvas, l: &Layout) {
        let live = theme::variant();
        draw_theme_card(c, l.themes[0], 0, live == 0, self.focus == Focus::Theme(0));
        draw_theme_card(c, l.themes[1], 1, live == 1, self.focus == Focus::Theme(1));
        let y = l.themes[1].bottom() + 18;
        c.text(
            l.rx,
            y,
            "Click a card or press Enter on it to apply immediately.",
            color::SUBTEXT,
            1,
        );
        c.text(
            l.rx,
            y + 18,
            &format!("live palette: {}", theme::name()),
            color::MUTED,
            1,
        );
        let stored_mapped = theme::variant_for(self.store.theme()).is_some();
        let stored = if stored_mapped {
            format!(
                "store: theme={} (mapped)",
                field_text(self.store.theme())
            )
        } else {
            format!(
                "store: theme={} has no palette; live uses {}",
                field_text(self.store.theme()),
                theme::NAME
            )
        };
        c.text_clipped(l.rx, y + 36, &stored, l.rw, color::FAINT, 1);
        c.text_clipped(
            l.rx,
            y + 56,
            "Palette changes bar, dock, workspace pill, wallpaper and",
            l.rw,
            color::FAINT,
            1,
        );
        c.text_clipped(
            l.rx,
            y + 72,
            "window accents immediately. Store write follows the runtime.",
            l.rw,
            color::FAINT,
            1,
        );
        // Compositor layout toggle.  Drawn as a button whose label states the
        // action, with the stored value underneath so the file and the UI
        // cannot disagree silently.
        let on = self.store.desktop_tiling;
        draw_button(
            c,
            l.tiling,
            if on { "Tiling: on (click for floating)" } else { "Tiling: off (click for master/stack)" },
            on,
            self.focus == Focus::Tiling,
        );
        c.text_clipped(
            l.rx,
            l.tiling.bottom() + 10,
            "Master/stack layout for the next desktop session; the compositor \
reads desktop.tiling at startup.",
            l.rw,
            color::FAINT,
            1,
        );
        draw_button(c, l.revert, "Revert", false, self.focus == Focus::Revert);
    }

    fn render_about(&mut self, c: &mut Canvas, l: &Layout) {
        c.text(l.rx, l.left.y + 70, OS_NAME, color::TEXT, 2);
        c.text(l.rx, l.left.y + 108, OS_VERSION, theme::accent(), 1);
        c.fill(
            Rect::new(l.rx, l.left.y + 132, l.rw, 1),
            color::BORDER_SOFT,
        );
        let rows = [
            ("ABI", String::from(ABI_TEXT)),
            ("Compositor", String::from("wl_shm + xdg-shell (native)")),
            ("Store", String::from(STORE_PATH)),
            ("Network ABI", String::from("SYS_NETCTL 102 / SYS_HOSTNAME 103")),
            ("Desktop", String::from("Ferrum Nocturne, root session")),
        ];
        let mut y = l.left.y + 148;
        for (k, v) in rows.iter() {
            draw_row(c, l.rx, y, l.rw, k, v, color::SUBTEXT);
            y += 20;
        }
        y += 14;
        c.text_tracked(l.rx, y, "SECURITY BOUNDARY", color::RED, 1, 1);
        c.text_clipped(
            l.rx,
            y + 22,
            "None. The serial console and this desktop run as uid 0.",
            l.rw,
            color::TEXT,
            1,
        );
        c.text_clipped(
            l.rx,
            y + 38,
            "There is no authentication, PAM, user separation or settings",
            l.rw,
            color::MUTED,
            1,
        );
        c.text_clipped(
            l.rx,
            y + 54,
            "daemon. Anyone at the console can change these values.",
            l.rw,
            color::MUTED,
            1,
        );
    }
}
