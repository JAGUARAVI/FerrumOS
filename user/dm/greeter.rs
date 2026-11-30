//! `ferrum-greeter`: the native Wayland graphical login greeter.
//!
//! It is an ordinary xdg-shell client of the compositor started by `dm`.  The
//! greeter runs as the unprivileged `greeter` uid after connecting, never
//! reads `/disk/etc/shadow`, and sends the typed credentials to `dm` over the
//! inherited control socket (fd 0, a socketpair created by dm).  `dm` is the
//! PAM client and the only process that authenticates or changes credentials.
//!
//! The UI is client-drawn with the in-tree toolkit: a full-output maximized
//! toplevel, account list, masked password field, session selector, error
//! text and a Sign in button.  Real evdev key/pointer events arrive through
//! the compositor; the QMP test drives the same path.
#![no_std]
#![no_main]

extern crate alloc;

include!("../userlib.rs");

#[path = "../wayland/native_alloc.rs"]
mod native_alloc;
#[path = "../wayland/sys_native.rs"]
mod sys;
#[path = "../wayland/wire.rs"]
mod wire;
#[path = "../desktop/ui.rs"]
mod ui;
#[path = "../desktop/theme.rs"]
mod theme;
#[path = "../desktop/toolkit.rs"]
mod toolkit;

mod font {
    include!("../../kernel/src/font.rs");
}

#[macro_export]
macro_rules! dlog {
    ($($arg:tt)*) => {{
        let s = alloc::format!("{}\n", format_args!($($arg)*));
        let _ = crate::write_all(1, s.as_bytes());
    }};
}

use crate::theme::color;
use crate::toolkit::{Desktop, Event};
use crate::ui::{Canvas, Rect};

const MAX_SESSIONS: usize = 16;
const MAX_NAME: usize = 64;
const MAX_PASS: usize = 128;
const MAX_CTL: usize = 512;
const SESSION_DIRS: [&[u8]; 4] = [
    b"/disk/usr/share/wayland-sessions",
    b"/usr/share/wayland-sessions",
    b"/disk/usr/share/xsessions",
    b"/usr/share/xsessions",
];

const GK_ESC: u32 = 1;
const GK_BACKSPACE: u32 = 14;
const GK_TAB: u32 = 15;
const GK_ENTER: u32 = 28;
const GK_F10: u32 = 68;
const GK_F11: u32 = 87;
const GK_F12: u32 = 88;
const GK_UP: u32 = 103;
const GK_DOWN: u32 = 108;
const GK_LEFT: u32 = 105;
const GK_RIGHT: u32 = 106;
const MOD_SHIFT: u32 = 1;
const MOD_CTRL: u32 = 4;
const MOD_ALT: u32 = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Username,
    Password,
    Session,
    Button,
}

#[derive(Clone, Copy)]
struct SessionEntry {
    id: [u8; MAX_NAME],
    id_len: usize,
    label: [u8; MAX_NAME],
    label_len: usize,
    /// Raw `DesktopNames` value (semicolon list) or the id when absent.
    desktop: [u8; MAX_NAME],
    desktop_len: usize,
    x11: bool,
}

impl SessionEntry {
    const fn empty() -> Self {
        SessionEntry {
            id: [0; MAX_NAME],
            id_len: 0,
            label: [0; MAX_NAME],
            label_len: 0,
            desktop: [0; MAX_NAME],
            desktop_len: 0,
            x11: false,
        }
    }
    fn id(&self) -> &[u8] {
        &self.id[..self.id_len]
    }
    fn label(&self) -> &[u8] {
        &self.label[..self.label_len]
    }
    fn desktop(&self) -> &[u8] {
        &self.desktop[..self.desktop_len]
    }
}

struct Greeter {
    username: [u8; MAX_NAME],
    user_len: usize,
    sessions: [SessionEntry; MAX_SESSIONS],
    nsessions: usize,
    selected: usize,
    focus: Focus,
    password: [u8; MAX_PASS],
    pass_len: usize,
    error: [u8; 160],
    error_len: usize,
    waiting: bool,
    width: i32,
    height: i32,
    logged: bool,
    submitted: u32,
    done: bool,
    /// A POWEROFF/REBOOT request is waiting for dm/logind.  The control
    /// reply is handled in the GUI loop, never by the authentication path.
    power_pending: bool,
}

impl Greeter {
    fn new(width: i32, height: i32) -> Self {
        Greeter {
            username: [0; MAX_NAME],
            user_len: 0,
            sessions: [SessionEntry::empty(); MAX_SESSIONS],
            nsessions: 0,
            selected: 0,
            focus: Focus::Username,
            password: [0; MAX_PASS],
            pass_len: 0,
            error: [0; 160],
            error_len: 0,
            waiting: false,
            width,
            height,
            logged: false,
            submitted: 0,
            done: false,
            power_pending: false,
        }
    }
    fn username_bytes(&self) -> &[u8] {
        &self.username[..self.user_len]
    }
    fn session_entry(&self) -> Option<&SessionEntry> {
        if self.nsessions == 0 {
            None
        } else {
            Some(&self.sessions[self.selected.min(self.nsessions - 1)])
        }
    }
    fn session_name(&self) -> &[u8] {
        match self.session_entry() {
            Some(s) => s.id(),
            None => b"desktop",
        }
    }
    fn session_label(&self) -> &[u8] {
        match self.session_entry() {
            Some(s) => s.label(),
            None => b"Ferrum Desktop",
        }
    }
    fn cycle_session(&mut self, back: bool) {
        if self.nsessions == 0 {
            return;
        }
        self.selected = if back {
            (self.selected + self.nsessions - 1) % self.nsessions
        } else {
            (self.selected + 1) % self.nsessions
        };
        dlog!(
            "GREETER-SESSION-SELECT id={} label={} desktop={} n={}",
            core::str::from_utf8(self.session_name()).unwrap_or("?"),
            core::str::from_utf8(self.session_label()).unwrap_or("?"),
            core::str::from_utf8(
                self.session_entry().map(|s| s.desktop()).unwrap_or(b"?")
            ).unwrap_or("?"),
            self.selected
        );
    }
    fn set_error(&mut self, msg: &[u8]) {
        let n = msg.len().min(self.error.len() - 1);
        self.error = [0; 160];
        self.error[..n].copy_from_slice(&msg[..n]);
        self.error_len = n;
    }
    fn clear_error(&mut self) {
        self.error = [0; 160];
        self.error_len = 0;
    }
}

// ---------------------------------------------------------------------------
// installed .desktop session parser (no shadow or secret access)
// ---------------------------------------------------------------------------

fn read_file(path: &[u8], out: &mut [u8]) -> Option<usize> {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return None;
    }
    let mut n = 0usize;
    while n < out.len() {
        let r = read(fd as usize, &mut out[n..]);
        if r <= 0 {
            break;
        }
        n += r as usize;
    }
    close(fd as usize);
    if n == 0 { None } else { Some(n) }
}

fn path_exists(p: &[u8]) -> bool {
    if p.is_empty() {
        return false;
    }
    // userlib stat() returns the file size (>= 0) on success, not zero.
    stat(p) >= 0
}

fn find_in_path(name: &[u8]) -> bool {
    if name.is_empty() {
        return false;
    }
    if name[0] == b'/' {
        return path_exists(name);
    }
    for dir in [b"/disk/bin/".as_slice(), b"/bin/".as_slice(),
                b"/disk/usr/bin/".as_slice(), b"/usr/bin/".as_slice()] {
        let mut p = [0u8; 160];
        let n = dir.len() + name.len();
        if n >= p.len() {
            continue;
        }
        p[..dir.len()].copy_from_slice(dir);
        p[dir.len()..n].copy_from_slice(name);
        if path_exists(&p[..n]) {
            return true;
        }
    }
    false
}

fn trim(s: &[u8]) -> &[u8] {
    let mut a = 0usize;
    let mut b = s.len();
    while a < b && (s[a] == b' ' || s[a] == b'\t' || s[a] == b'\r') {
        a += 1;
    }
    while b > a && (s[b - 1] == b' ' || s[b - 1] == b'\t' || s[b - 1] == b'\r') {
        b -= 1;
    }
    &s[a..b]
}

fn first_token(s: &[u8]) -> &[u8] {
    let t = trim(s);
    let mut end = 0usize;
    while end < t.len() && t[end] != b' ' && t[end] != b'\t' {
        end += 1;
    }
    let mut tok = &t[..end];
    if tok.len() >= 2 && tok[0] == b'"' && tok[tok.len() - 1] == b'"' {
        tok = &tok[1..tok.len() - 1];
    }
    tok
}

fn copy_label(dst: &mut [u8; MAX_NAME], src: &[u8]) -> usize {
    let mut n = 0usize;
    for &b in src {
        if n >= MAX_NAME - 1 {
            break;
        }
        dst[n] = if b >= 0x20 && b < 0x7f { b } else { b'?' };
        n += 1;
    }
    n
}

/// Parse the freedesktop fields the greeter needs.  `id` is the file stem,
/// exactly what `ferrum-session --session ID` expects.
fn parse_session(id: &[u8], x11: bool, data: &[u8]) -> Option<SessionEntry> {
    let mut name: &[u8] = b"";
    let mut exec: &[u8] = b"";
    let mut try_exec: &[u8] = b"";
    let mut desktop_names: &[u8] = b"";
    let mut ty: &[u8] = b"Application";
    let mut hidden = false;
    let mut no_display = false;
    let mut in_entry = false;
    for raw in data.split(|&b| b == b'\n') {
        let line = trim(raw);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        if line[0] == b'[' && line[line.len() - 1] == b']' {
            in_entry = line == b"[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some(eq) = line.iter().position(|&b| b == b'=') else {
            continue;
        };
        let key = trim(&line[..eq]);
        let value = trim(&line[eq + 1..]);
        match key {
            b"Name" => name = value,
            b"Exec" => exec = value,
            b"TryExec" => try_exec = value,
            b"DesktopNames" => desktop_names = value,
            b"Type" => ty = value,
            b"Hidden" => hidden = value.eq_ignore_ascii_case(b"true"),
            b"NoDisplay" => no_display = value.eq_ignore_ascii_case(b"true"),
            _ => {}
        }
    }
    if hidden || no_display || ty != b"Application" {
        return None;
    }
    let cmd = first_token(exec);
    if cmd.is_empty() || !find_in_path(cmd) {
        return None;
    }
    if !try_exec.is_empty() && !find_in_path(first_token(try_exec)) {
        return None;
    }
    let mut s = SessionEntry::empty();
    let n = id.len().min(MAX_NAME - 1);
    s.id[..n].copy_from_slice(&id[..n]);
    s.id_len = n;
    s.label_len = copy_label(&mut s.label, if name.is_empty() { id } else { name });
    s.desktop_len = copy_label(
        &mut s.desktop,
        if desktop_names.is_empty() { id } else { desktop_names },
    );
    s.x11 = x11;
    Some(s)
}

fn scan_sessions(g: &mut Greeter) {
    dlog!("GREETER-SCAN-START");
    for (di, dir) in SESSION_DIRS.iter().enumerate() {
        let x11 = di >= 2;
        let mut ents = [Dirent::zeroed(); MAX_SESSIONS];
        let n = readdir(dir, &mut ents);
        dlog!("GREETER-SCAN-DIR n={} idx={}", n, di);
        if n <= 0 {
            continue;
        }
        for e in &ents[..(n as usize).min(ents.len())] {
            let name = e.name_bytes();
            if name.len() <= 8 || !name.ends_with(b".desktop") {
                continue;
            }
            if name == b"." || name == b".." {
                continue;
            }
            let id = &name[..name.len() - 8];
            if id.is_empty() || id.len() >= MAX_NAME || g.nsessions >= MAX_SESSIONS {
                continue;
            }
            let mut p = [0u8; 160];
            let need = dir.len() + 1 + name.len();
            if need >= p.len() {
                continue;
            }
            p[..dir.len()].copy_from_slice(dir);
            p[dir.len()] = b'/';
            p[dir.len() + 1..need].copy_from_slice(name);
            let mut buf = [0u8; 4096];
            let Some(len) = read_file(&p[..need], &mut buf) else {
                continue;
            };
            // The same stem can appear in both root and /disk; the first
            // descriptor wins (the /disk data partition is the authority).
            if g.sessions[..g.nsessions].iter().any(|s| s.id() == id) {
                continue;
            }
            dlog!("GREETER-SCAN-FILE len={}", len);
            if let Some(s) = parse_session(id, x11, &buf[..len]) {
                dlog!(
                    "GREETER-SESSION-ENTRY id={} label={} desktop={} type={}",
                    core::str::from_utf8(s.id()).unwrap_or("?"),
                    core::str::from_utf8(s.label()).unwrap_or("?"),
                    core::str::from_utf8(s.desktop()).unwrap_or("?"),
                    if s.x11 { "x11" } else { "wayland" }
                );
                g.sessions[g.nsessions] = s;
                g.nsessions += 1;
            }
        }
    }
    // Deterministic order by id, independent of directory sibling order.
    let mut i = 1usize;
    while i < g.nsessions {
        let mut j = i;
        while j > 0 && g.sessions[j].id() < g.sessions[j - 1].id() {
            g.sessions.swap(j, j - 1);
            j -= 1;
        }
        i += 1;
    }
    if g.nsessions == 0 {
        // Recovery row: a display manager must still be able to start the
        // first-party session when no .desktop file is installed yet.
        let mut s = SessionEntry::empty();
        s.id[..6].copy_from_slice(b"desktop");
        s.id_len = 6;
        s.label[..14].copy_from_slice(b"Ferrum Desktop");
        s.label_len = 14;
        s.desktop[..6].copy_from_slice(b"Ferrum");
        s.desktop_len = 6;
        g.sessions[0] = s;
        g.nsessions = 1;
        dlog!("GREETER-SESSION-FALLBACK id=desktop");
    }
    dlog!("GREETER-SCAN-END n={}", g.nsessions);
    dlog!("GREETER-SESSIONS count={}", g.nsessions);
}

// ---------------------------------------------------------------------------
// control socket
// ---------------------------------------------------------------------------

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn hex_encode(src: &[u8], out: &mut [u8]) -> Option<usize> {
    if out.len() < src.len() * 2 + 1 {
        return None;
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (i, &b) in src.iter().enumerate() {
        out[i * 2] = HEX[(b >> 4) as usize];
        out[i * 2 + 1] = HEX[(b & 0xf) as usize];
    }
    Some(src.len() * 2)
}

fn ctl_read_line(fd: i32, out: &mut [u8], block: bool) -> Option<usize> {
    if !block {
        let mut pfd = [PollFd::new(fd, POLLIN)];
        if poll(&mut pfd, 0) <= 0 || pfd[0].revents & POLLIN == 0 {
            return None;
        }
    }
    let mut n = 0usize;
    loop {
        if n >= out.len() {
            return Some(n);
        }
        let mut b = [0u8; 1];
        let r = read(fd as usize, &mut b);
        if r == EINTR {
            continue;
        }
        if r <= 0 {
            return if n == 0 { None } else { Some(n) };
        }
        if b[0] == b'\n' {
            return Some(n);
        }
        if b[0] != b'\r' {
            out[n] = b[0];
            n += 1;
        }
    }
}

fn request_power(g: &mut Greeter, reboot: bool) -> bool {
    if g.power_pending {
        return false;
    }
    let line: &[u8] = if reboot { b"REBOOT\n" } else { b"POWEROFF\n" };
    if write_all(0, line) != line.len() {
        g.set_error(b"cannot reach the login service");
        return true;
    }
    g.power_pending = true;
    g.clear_error();
    dlog!(
        "GREETER-POWER action={}",
        if reboot { "reboot" } else { "poweroff" }
    );
    true
}

fn submit(g: &mut Greeter) -> bool {
    if g.waiting || g.user_len == 0 || g.nsessions == 0 {
        if g.user_len == 0 {
            g.set_error(b"enter your account name");
        }
        return false;
    }
    let mut line = [0u8; MAX_CTL];
    let mut n = 0usize;
    for &b in b"AUTH " {
        line[n] = b;
        n += 1;
    }
    let Some(hn) = hex_encode(g.username_bytes(), &mut line[n..]) else {
        return false;
    };
    n += hn;
    line[n] = b' ';
    n += 1;
    let Some(pn) = hex_encode(&g.password[..g.pass_len], &mut line[n..]) else {
        return false;
    };
    n += pn;
    line[n] = b' ';
    n += 1;
    for &b in g.session_name() {
        if n + 1 >= line.len() {
            return false;
        }
        line[n] = b;
        n += 1;
    }
    line[n] = b'\n';
    n += 1;
    dlog!(
        "GREETER-SUBMIT user={} session={}",
        core::str::from_utf8(g.username_bytes()).unwrap_or("?"),
        core::str::from_utf8(g.session_name()).unwrap_or("?")
    );
    if write_all(0, &line[..n]) != n {
        g.set_error(b"cannot reach the login service");
        return false;
    }
    g.waiting = true;
    g.submitted += 1;
    // dm may take seconds for Argon2id; the UI already says "Signing in".
    let mut resp = [0u8; 256];
    let Some(rn) = ctl_read_line(0, &mut resp, true) else {
        g.set_error(b"login service disconnected");
        g.waiting = false;
        return false;
    };
    let r = &resp[..rn];
    if r == b"OK" || r.starts_with(b"OK ") {
        g.waiting = false;
        g.done = true;
        dlog!("GREETER-OK");
        return true;
    }
    g.waiting = false;
    g.pass_len = 0;
    g.password = [0; MAX_PASS];
    g.focus = Focus::Password;
    if let Some(rest) = r.strip_prefix(b"FAIL ") {
        let mut it = rest.splitn(2, |&b| b == b' ');
        let code = it.next().unwrap_or(b"?");
        let msg = it.next().unwrap_or(b"authentication failed");
        dlog!(
            "GREETER-FAIL code={} msg={}",
            core::str::from_utf8(code).unwrap_or("?"),
            core::str::from_utf8(msg).unwrap_or("?")
        );
        g.set_error(msg);
    } else {
        dlog!("GREETER-FAIL code=? msg=malformed response");
        g.set_error(b"malformed login response");
    }
    false
}

// ---------------------------------------------------------------------------
// drawing
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Layout {
    card: Rect,
    user: Rect,
    pass: Rect,
    session: Rect,
    button: Rect,
    error: Rect,
    power: Rect,
    reboot: Rect,
    session_list: Rect,
}

fn layout(w: i32, h: i32) -> Layout {
    let cw = 760.min(w - 40).max(420);
    let ch = 520.min(h - 40).max(380);
    let card = Rect::new((w - cw) / 2, (h - ch) / 2, cw, ch);
    Layout {
        card,
        user: Rect::new(card.x + 36, card.y + 174, cw - 72, 44),
        pass: Rect::new(card.x + 36, card.y + 264, 440, 44),
        session: Rect::new(card.x + 500, card.y + 264, cw - 536, 44),
        button: Rect::new(card.x + cw - 216, card.y + 350, 180, 48),
        error: Rect::new(card.x + 36, card.y + 420, cw - 72, 64),
        // Session-manager affordances, visible before authentication.  They
        // are deliberately small and away from the credential fields.
        power: Rect::new(card.x + cw - 250, card.y + 42, 104, 30),
        reboot: Rect::new(card.x + cw - 138, card.y + 42, 102, 30),
        // Four visible rows in the left half, clear of the Sign in button.
        session_list: Rect::new(card.x + 36, card.y + 312, 450, 96),
    }
}

fn field(c: &mut Canvas, r: Rect, focused: bool, bg: u32) {
    c.round_rect(r, 8, if focused { color::ACCENT } else { color::BORDER });
    c.round_rect(r.inset(2), 6, bg);
}

fn draw(c: &mut Canvas, g: &mut Greeter) {
    let w = c.width;
    let h = c.height;
    // The greeter is a full-output surface; ignore the toolkit's floating
    // content clip so no titlebar/chrome can appear on the login screen even
    // if the maximize configure and the first buffer cross on the wire.
    c.set_clip(Rect::new(0, 0, w, h));
    c.fill_vgradient(Rect::new(0, 0, w, h), color::CRUST, color::BASE);
    // Three low-contrast aurora bands, all clipped by Canvas.
    c.fill_vgradient(
        Rect::new(0, h * 55 / 100, w, h * 45 / 100),
        color::BASE,
        color::MANTLE,
    );
    let l = layout(w, h);
    c.round_rect(l.card, 22, color::SURFACE0);
    // A slim accent strip gives the card a display-manager identity.
    c.fill(Rect::new(l.card.x + 36, l.card.y + 30, 96, 3), color::ACCENT);
    c.text(l.card.x + 36, l.card.y + 48, "FERRUMOS", color::TEXT, 3);
    for (rect, label, fg) in [
        (l.power, "Power off", color::RED),
        (l.reboot, "Reboot", color::SUBTEXT),
    ] {
        c.round_rect(rect, 7, color::SURFACE1);
        c.text_centered(
            rect.x + rect.w / 2,
            rect.y + (rect.h - 16) / 2,
            label,
            fg,
            1,
        );
    }
    c.text(
        l.card.x + 36,
        l.card.y + 112,
        "Sign in to your session",
        color::SUBTEXT,
        1,
    );
    c.text(l.card.x + 36, l.card.y + 150, "USERNAME", color::MUTED, 1);
    c.text(l.card.x + 36, l.card.y + 240, "PASSWORD", color::MUTED, 1);
    c.text(l.card.x + 500, l.card.y + 240, "SESSION", color::MUTED, 1);

    field(c, l.user, g.focus == Focus::Username, color::MANTLE);
    if g.user_len == 0 {
        c.text(l.user.x + 14, l.user.y + 14, "Enter username", color::FAINT, 1);
    } else {
        c.text(
            l.user.x + 14,
            l.user.y + 14,
            core::str::from_utf8(g.username_bytes()).unwrap_or("?"),
            color::TEXT,
            1,
        );
    }

    field(c, l.pass, g.focus == Focus::Password, color::MANTLE);
    if g.pass_len == 0 {
        c.text(l.pass.x + 14, l.pass.y + 14, "Enter password", color::FAINT, 1);
    } else {
        let stars = [b'*'; MAX_PASS];
        let n = g.pass_len.min(MAX_PASS);
        // Clip the masked display to the field width; never reveal the bytes.
        let max_chars = ((l.pass.w - 28) / 8).max(0) as usize;
        let show = n.min(max_chars);
        c.text(
            l.pass.x + 14,
            l.pass.y + 14,
            core::str::from_utf8(&stars[..show]).unwrap_or(""),
            color::TEXT,
            1,
        );
    }

    field(c, l.session, g.focus == Focus::Session, color::SURFACE1);
    let label = g.session_label();
    let show = label.len().min(16);
    c.text(l.session.x + 14, l.session.y + 14, core::str::from_utf8(&label[..show]).unwrap_or("?"), color::TEXT, 1);
    c.text(l.session.x + l.session.w - 20, l.session.y + 14, ">", color::ACCENT, 1);
    if g.nsessions > 0 {
        let mut idx = [0u8; 8];
        idx[0] = b'0' + ((g.selected + 1) % 10) as u8;
        idx[1] = b'/';
        idx[2] = b'0' + (g.nsessions % 10) as u8;
        c.text(l.session.x + l.session.w - 62, l.session.y + 14, core::str::from_utf8(&idx[..3]).unwrap_or(""), color::FAINT, 1);
    }
    // The full installed-session list is visible while the chooser has
    // focus.  Keyboard arrows and a pointer click both select a row.
    if g.focus == Focus::Session && g.nsessions > 1 {
        c.round_rect(l.session_list, 8, color::SURFACE0);
        c.round_rect(l.session_list.inset(1), 7, color::MANTLE);
        let visible = 4usize.min(g.nsessions);
        let start = g
            .selected
            .saturating_sub(1)
            .min(g.nsessions.saturating_sub(visible));
        for row in 0..visible {
            let i = start + row;
            let r = Rect::new(
                l.session_list.x + 4,
                l.session_list.y + 4 + (row as i32) * 22,
                l.session_list.w - 8,
                20,
            );
            if i == g.selected {
                c.round_rect(r, 5, color::ACCENT_DIM);
            }
            let lab = g.sessions[i].label();
            let n = lab.len().min(50);
            c.text(
                r.x + 8,
                r.y + 4,
                core::str::from_utf8(&lab[..n]).unwrap_or("?"),
                if i == g.selected { color::TEXT } else { color::SUBTEXT },
                1,
            );
        }
    }

    let btn_bg = if g.focus == Focus::Button { color::ACCENT_HI } else { color::ACCENT };
    c.round_rect(l.button, 9, btn_bg);
    c.text_centered(
        l.button.x + l.button.w / 2,
        l.button.y + 16,
        if g.waiting { "Signing in..." } else { "Sign in" },
        color::CRUST,
        1,
    );

    if g.error_len > 0 {
        c.text(l.error.x, l.error.y, core::str::from_utf8(&g.error[..g.error_len]).unwrap_or("error"), color::RED, 1);
    } else if g.power_pending {
        c.text(
            l.error.x,
            l.error.y,
            "Requesting power operation from logind...",
            color::SUBTEXT,
            1,
        );
    } else if g.waiting {
        c.text(l.error.x, l.error.y, "Authenticating with the login service...", color::SUBTEXT, 1);
    } else {
        c.text(
            l.error.x,
            l.error.y,
            "Type your account, then Tab to password. Arrows choose the session.",
            color::FAINT,
            1,
        );
    }
    c.text(
        l.card.x + 36,
        l.card.y + l.card.h - 34,
        "FerrumOS display manager  |  wayland  |  PAM",
        color::FAINT,
        1,
    );
    if !g.logged {
        dlog!(
            "GREETER-CANVAS w={} h={} bg={:x} card={:x} button={:x} text={:x}",
            c.width,
            c.height,
            c.get(10, 10),
            c.get(l.card.x + 10, l.card.y + 10),
            c.get(l.button.x + 10, l.button.y + 10),
            c.get(l.card.x + 40, l.card.y + 60)
        );
    }
}

fn log_layout(g: &Greeter) {
    let l = layout(g.width, g.height);
    dlog!("GREETER-THEME name=ferrum-nocturne");
    dlog!(
        "GREETER-CARD x={} y={} w={} h={}",
        l.card.x,
        l.card.y,
        l.card.w,
        l.card.h
    );
    dlog!(
        "GREETER-USERNAME x={} y={} w={} h={}",
        l.user.x,
        l.user.y,
        l.user.w,
        l.user.h
    );
    for i in 0..g.nsessions.min(MAX_SESSIONS) {
        dlog!(
            "GREETER-SESSION-ENTRY n={} id={} label={} desktop={} type={} selected={}",
            i,
            core::str::from_utf8(g.sessions[i].id()).unwrap_or("?"),
            core::str::from_utf8(g.sessions[i].label()).unwrap_or("?"),
            core::str::from_utf8(g.sessions[i].desktop()).unwrap_or("?"),
            if g.sessions[i].x11 { "x11" } else { "wayland" },
            if i == g.selected { 1 } else { 0 }
        );
    }
    dlog!(
        "GREETER-PASSWORD x={} y={} w={} h={}",
        l.pass.x,
        l.pass.y,
        l.pass.w,
        l.pass.h
    );
    dlog!(
        "GREETER-SESSION x={} y={} w={} h={}",
        l.session.x,
        l.session.y,
        l.session.w,
        l.session.h
    );
    dlog!(
        "GREETER-BUTTON x={} y={} w={} h={}",
        l.button.x,
        l.button.y,
        l.button.w,
        l.button.h
    );
    dlog!(
        "GREETER-ERROR x={} y={} w={} h={}",
        l.error.x,
        l.error.y,
        l.error.w,
        l.error.h
    );
    dlog!(
        "GREETER-POWER-BUTTON x={} y={} w={} h={}",
        l.power.x,
        l.power.y,
        l.power.w,
        l.power.h
    );
    dlog!(
        "GREETER-REBOOT-BUTTON x={} y={} w={} h={}",
        l.reboot.x,
        l.reboot.y,
        l.reboot.w,
        l.reboot.h
    );
    dlog!(
        "GREETER-SESSION-LIST x={} y={} w={} h={} rows=4",
        l.session_list.x,
        l.session_list.y,
        l.session_list.w,
        l.session_list.h
    );
}

// ---------------------------------------------------------------------------
// input
// ---------------------------------------------------------------------------

fn key_ascii(key: u32, mods: u32) -> Option<u8> {
    let shift = mods & MOD_SHIFT != 0;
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
        _ => return None,
    };
    let ch = if shift { shifted } else { plain };
    if mods & MOD_CTRL != 0 || mods & MOD_ALT != 0 {
        return None;
    }
    Some(ch as u8)
}

fn cycle_focus(g: &mut Greeter, back: bool) {
    let order = [Focus::Username, Focus::Password, Focus::Session, Focus::Button];
    let idx = order.iter().position(|&f| f == g.focus).unwrap_or(0);
    let n = order.len();
    g.focus = if back { order[(idx + n - 1) % n] } else { order[(idx + 1) % n] };
}

fn handle_key(g: &mut Greeter, key: u32, mods: u32) -> bool {
    match key {
        GK_TAB => {
            if g.focus == Focus::Username {
                dlog!(
                    "GREETER-USERNAME value={}",
                    core::str::from_utf8(g.username_bytes()).unwrap_or("?")
                );
            }
            cycle_focus(g, mods & MOD_SHIFT != 0);
            true
        }
        GK_ESC => {
            g.pass_len = 0;
            g.password = [0; MAX_PASS];
            g.clear_error();
            true
        }
        GK_F10 => request_power(g, false),
        GK_F11 => request_power(g, true),
        GK_F12 => {
            let _ = write_all(0, b"QUIT\n");
            false
        }
        GK_UP | GK_DOWN | GK_LEFT | GK_RIGHT => {
            let up = key == GK_UP || key == GK_LEFT;
            if g.focus == Focus::Session {
                g.cycle_session(up);
                true
            } else {
                false
            }
        }
        GK_BACKSPACE => {
            if g.focus == Focus::Password && g.pass_len > 0 {
                g.pass_len -= 1;
                g.password[g.pass_len] = 0;
                g.clear_error();
                true
            } else if g.focus == Focus::Username && g.user_len > 0 {
                g.user_len -= 1;
                g.username[g.user_len] = 0;
                g.clear_error();
                true
            } else {
                false
            }
        }
        GK_ENTER => {
            let _ = submit(g);
            true
        }
        _ => {
            if let Some(ch) = key_ascii(key, mods) {
                if g.focus == Focus::Password {
                    if g.pass_len < MAX_PASS {
                        g.password[g.pass_len] = ch;
                        g.pass_len += 1;
                        g.clear_error();
                        return true;
                    }
                } else if g.focus == Focus::Username {
                    // Account names are a single token: keep the field
                    // unambiguous before it is hex-encoded to dm.
                    if (ch.is_ascii_alphanumeric() || ch == b'_' || ch == b'-' || ch == b'.')
                        && g.user_len < MAX_NAME - 1
                    {
                        g.username[g.user_len] = ch;
                        g.user_len += 1;
                        g.clear_error();
                        return true;
                    }
                }
            }
            false
        }
    }
}

fn handle_button(g: &mut Greeter, x: i32, y: i32) -> bool {
    let l = layout(g.width, g.height);
    if l.power.contains(x, y) {
        return request_power(g, false);
    }
    if l.reboot.contains(x, y) {
        return request_power(g, true);
    }
    if l.user.contains(x, y) {
        g.focus = Focus::Username;
        return true;
    }
    if l.pass.contains(x, y) {
        g.focus = Focus::Password;
        return true;
    }
    if l.session.contains(x, y) {
        g.focus = Focus::Session;
        g.cycle_session(false);
        return true;
    }
    if g.focus == Focus::Session
        && g.nsessions > 1
        && l.session_list.contains(x, y)
    {
        let visible = 4usize.min(g.nsessions);
        let start = g
            .selected
            .saturating_sub(1)
            .min(g.nsessions.saturating_sub(visible));
        let row = ((y - l.session_list.y - 4) / 22).max(0) as usize;
        if row < visible {
            g.selected = start + row;
            g.clear_error();
            dlog!(
                "GREETER-SESSION-SELECT id={} label={} desktop={} n={}",
                core::str::from_utf8(g.session_name()).unwrap_or("?"),
                core::str::from_utf8(g.session_label()).unwrap_or("?"),
                core::str::from_utf8(
                    g.session_entry().map(|s| s.desktop()).unwrap_or(b"?")
                ).unwrap_or("?"),
                g.selected
            );
        }
        return true;
    }
    if l.button.contains(x, y) {
        g.focus = Focus::Button;
        let _ = submit(g);
        return true;
    }
    false
}

fn drop_to(uid: u32, gid: u32) -> isize {
    if uid == u32::MAX || uid == getuid() {
        return 0;
    }
    let mut req = NativeCredV1::zeroed();
    req.flags = CRED_SET_UID | CRED_SET_GID | CRED_SET_GROUPS | CRED_SET_UMASK;
    req.uid = uid;
    req.euid = uid;
    req.suid = uid;
    req.gid = gid;
    req.egid = gid;
    req.sgid = gid;
    req.umask = 0o022;
    req.ngroups = 0;
    cred_set(&req, 0)
}

// ---------------------------------------------------------------------------

fn usage() -> ! {
    println!("usage: ferrum-greeter --socket PATH [--uid N] [--gid N]");
    exit(2)
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut path = [0u8; 108];
    let mut path_len = 0usize;
    let mut drop_uid = u32::MAX;
    let mut drop_gid = u32::MAX;
    let mut i = 1usize;
    while i < argc {
        let Some(a) = (unsafe { argv_get(argc, argv, i) }) else { usage() };
        match a {
            b"--socket" => {
                i += 1;
                let Some(v) = (unsafe { argv_get(argc, argv, i) }) else { usage() };
                if v.is_empty() || v.len() > 107 {
                    println!("ferrum-greeter: bad socket path");
                    return 2;
                }
                path[..v.len()].copy_from_slice(v);
                path_len = v.len();
            }
            b"--uid" => {
                i += 1;
                let Some(v) = (unsafe { argv_get(argc, argv, i) }) else { usage() };
                drop_uid = core::str::from_utf8(v).ok().and_then(|s| s.parse().ok()).unwrap_or(u32::MAX);
            }
            b"--gid" => {
                i += 1;
                let Some(v) = (unsafe { argv_get(argc, argv, i) }) else { usage() };
                drop_gid = core::str::from_utf8(v).ok().and_then(|s| s.parse().ok()).unwrap_or(u32::MAX);
            }
            b"-h" | b"--help" => usage(),
            _ => usage(),
        }
        i += 1;
    }
    if path_len == 0 {
        usage();
    }

    let mut d = match Desktop::new(&path[..path_len]) {
        Some(d) => d,
        None => {
            println!("ferrum-greeter: cannot connect to Wayland compositor");
            return 1;
        }
    };
    let mut g = Greeter::new(d.width, d.height);
    dlog!("GREETER-BEFORE-SCAN");
    scan_sessions(&mut g);
    dlog!("GREETER-BEFORE-DROP");
    let gid = if drop_gid != u32::MAX { drop_gid } else { drop_uid };
    let drop_rc = drop_to(drop_uid, gid);
    if drop_uid != u32::MAX && getuid() != drop_uid && drop_rc != 0 {
        println!("ferrum-greeter: cannot drop privileges ({})", Dec(drop_rc as i64));
        return 1;
    }
    dlog!("GREETER-AFTER-DROP");
    dlog!(
        "GREETER-READY socket={} sessions={} uid={} drop_rc={}",
        core::str::from_utf8(&path[..path_len]).unwrap_or("?"),
        g.nsessions,
        getuid(),
        Dec(drop_rc as i64)
    );

    let Some(id) = d.new_window("Ferrum Login", "ferrum.greeter", (d.width - 16).max(320), (d.height - 16).max(240)) else {
        println!("ferrum-greeter: cannot create toplevel");
        return 1;
    };
    d.toggle_maximize(id);
    let mut configured = false;
    for _ in 0..100 {
        if !d.pump(50) {
            break;
        }
        for ev in d.take_events() {
            if let Event::Configure { window, width, height, states } = ev {
                if window == id {
                    let _ = d.resize_window(id, width, height);
                    if width >= d.width && height >= d.height && states & 1 != 0 {
                        configured = true;
                    }
                }
            }
        }
        if configured {
            break;
        }
    }
    if let Some(w) = d.window_mut(id) {
        // The greeter is always a full-output toplevel.  The toolkit's
        // maximize state is authoritative for client chrome, and this makes
        // the first render full-screen even if the configure/ack pair and
        // the first buffer crossed on the wire.
        w.maximized = true;
        g.width = w.w;
        g.height = w.h;
    }
    if !d.render_window(id, |c| draw(c, &mut g)) {
        println!("ferrum-greeter: first render failed");
        return 1;
    }
    log_layout(&g);
    g.logged = true;
    // dm waits for this line before it considers the greeter ready.  The
    // control socket is fd 0 (a socketpair created by dm), not a TTY.
    let _ = write_all(0, b"READY\n");

    loop {
        // Control messages are rare (QUIT before a submit); a non-blocking
        // poll keeps the greeter responsive while the compositor pumps.
        let mut dirty = false;
        let mut cbuf = [0u8; 64];
        if let Some(n) = ctl_read_line(0, &mut cbuf, false) {
            let line = &cbuf[..n];
            if line == b"QUIT" {
                dlog!("GREETER-QUIT");
                return 0;
            }
            if line.starts_with(b"POWER-OK") {
                dlog!("GREETER-POWER-OK");
            } else if let Some(msg) = line.strip_prefix(b"POWER-FAIL ") {
                g.power_pending = false;
                dlog!(
                    "GREETER-POWER-FAIL msg={}",
                    core::str::from_utf8(msg).unwrap_or("?")
                );
                g.set_error(msg);
                dirty = true;
            }
        }
        if !d.pump(50) {
            dlog!("GREETER-DISCONNECT");
            return 1;
        }
        for ev in d.take_events() {
            match ev {
                Event::Key { key, pressed, mods } => {
                    if pressed && handle_key(&mut g, key, mods) {
                        dirty = true;
                    }
                    if g.done {
                        let _ = write_all(0, b"BYE\n");
                        return 0;
                    }
                    if pressed && key == GK_F12 {
                        return 0;
                    }
                }
                Event::Button { window, x, y, button, pressed } => {
                    if pressed && button == 0x110 && window == Some(id) {
                        if handle_button(&mut g, x, y) {
                            dirty = true;
                        }
                    }
                }
                Event::Configure { window, width, height, .. } if window == id => {
                    let _ = d.resize_window(id, width, height);
                    if let Some(w) = d.window_mut(id) {
                        w.maximized = true;
                        g.width = w.w;
                        g.height = w.h;
                    }
                    dirty = true;
                }
                Event::Close { window } if window == id => {
                    dlog!("GREETER-CLOSE");
                    return 0;
                }
                Event::Error => {
                    dlog!("GREETER-ERROR protocol");
                    return 1;
                }
                _ => {}
            }
        }
        if dirty && !g.waiting {
            let _ = d.render_window(id, |c| draw(c, &mut g));
        }
    }
}
