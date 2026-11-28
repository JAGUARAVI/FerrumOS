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

const MAX_USERS: usize = 8;
const MAX_SESSIONS: usize = 16;
const MAX_NAME: usize = 64;
const MAX_PASS: usize = 128;
const MAX_CTL: usize = 512;

const GK_ESC: u32 = 1;
const GK_BACKSPACE: u32 = 14;
const GK_TAB: u32 = 15;
const GK_ENTER: u32 = 28;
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
    Users,
    Password,
    Session,
    Button,
}

#[derive(Clone, Copy)]
struct User {
    name: [u8; MAX_NAME],
    len: usize,
    uid: u32,
    gid: u32,
    home: [u8; MAX_NAME],
    home_len: usize,
}

impl User {
    const fn empty() -> Self {
        User {
            name: [0; MAX_NAME],
            len: 0,
            uid: 0,
            gid: 0,
            home: [0; MAX_NAME],
            home_len: 0,
        }
    }
    fn name(&self) -> &[u8] {
        &self.name[..self.len]
    }
}

#[derive(Clone, Copy)]
struct SessionEntry {
    id: [u8; 64],
    id_len: usize,
    label: [u8; 64],
    label_len: usize,
}

impl SessionEntry {
    const fn empty() -> Self {
        SessionEntry {
            id: [0; 64],
            id_len: 0,
            label: [0; 64],
            label_len: 0,
        }
    }
    fn id(&self) -> &[u8] {
        &self.id[..self.id_len]
    }
    fn label(&self) -> &[u8] {
        &self.label[..self.label_len]
    }
}

struct Greeter {
    users: [User; MAX_USERS],
    nusers: usize,
    sessions: [SessionEntry; MAX_SESSIONS],
    nsessions: usize,
    selected: usize,
    session: usize,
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
}

impl Greeter {
    fn new(width: i32, height: i32) -> Self {
        Greeter {
            users: [User::empty(); MAX_USERS],
            nusers: 0,
            sessions: [SessionEntry::empty(); MAX_SESSIONS],
            nsessions: 0,
            selected: 0,
            session: 0,
            focus: Focus::Users,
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
        }
    }
    fn session_name(&self) -> &[u8] {
        self.sessions[self.session.min(self.nsessions.saturating_sub(1))].id()
    }
    fn session_label(&self) -> &[u8] {
        self.sessions[self.session.min(self.nsessions.saturating_sub(1))].label()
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
// passwd parser (only public fields; no shadow access)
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

fn parse_u32(s: &[u8]) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u32;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.saturating_mul(10).saturating_add((b - b'0') as u32);
    }
    Some(v)
}

fn add_session(g: &mut Greeter, id: &[u8], label: &[u8]) {
    if id.is_empty() || id.len() > 63 || g.nsessions >= MAX_SESSIONS {
        return;
    }
    for i in 0..g.nsessions {
        if g.sessions[i].id() == id {
            return;
        }
    }
    let mut e = SessionEntry::empty();
    e.id_len = id.len();
    e.id[..id.len()].copy_from_slice(id);
    let label = if label.is_empty() { id } else { label };
    e.label_len = label.len().min(63);
    e.label[..e.label_len].copy_from_slice(&label[..e.label_len]);
    g.sessions[g.nsessions] = e;
    g.nsessions += 1;
}

/// List the installed freedesktop sessions.  The built-in native desktop and
/// browser are always first; packaged `*.desktop` entries follow in name
/// order from the persistent session directories.
fn load_sessions(g: &mut Greeter) {
    add_session(g, b"desktop", b"Ferrum Desktop");
    add_session(g, b"browser", b"Ferrum Browser");
    let dirs: [&[u8]; 2] = [
        b"/disk/usr/share/wayland-sessions",
        b"/usr/share/wayland-sessions",
    ];
    for dir in dirs {
        let mut ents = [Dirent::zeroed(); 64];
        let n = readdir(dir, &mut ents);
        if n <= 0 {
            continue;
        }
        for e in &ents[..(n as usize).min(ents.len())] {
            let name = e.name_bytes();
            if !name.ends_with(b".desktop") || name.len() <= 8 {
                continue;
            }
            let id = &name[..name.len() - 8];
            if id == b"ferrum" {
                continue;
            }
            let mut path = [0u8; 192];
            let need = dir.len() + 1 + name.len();
            if need > path.len() {
                continue;
            }
            path[..dir.len()].copy_from_slice(dir);
            path[dir.len()] = b'/';
            path[dir.len() + 1..need].copy_from_slice(name);
            let mut buf = [0u8; 4096];
            let Some(n) = read_file(&path[..need], &mut buf) else {
                continue;
            };
            let mut label: &[u8] = id;
            let mut hidden = false;
            for line in buf[..n].split(|&b| b == b'\n') {
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                if let Some(v) = line.strip_prefix(b"Name=") {
                    if !v.is_empty() {
                        label = v;
                    }
                } else if line == b"Hidden=true" || line == b"NoDisplay=true" {
                    hidden = true;
                }
            }
            if !hidden {
                add_session(g, id, label);
            }
        }
    }
}

fn load_users(g: &mut Greeter) {
    let mut buf = [0u8; 4096];
    let Some(n) = read_file(b"/disk/etc/passwd", &mut buf)
        .or_else(|| read_file(b"/etc/passwd", &mut buf))
    else {
        return;
    };
    let mut seen = 0usize;
    for line in buf[..n].split(|&b| b == b'\n') {
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        let mut f = line.split(|&b| b == b':');
        let Some(name) = f.next() else { continue };
        let _ = f.next();
        let Some(uid) = f.next().and_then(parse_u32) else { continue };
        let Some(gid) = f.next().and_then(parse_u32) else { continue };
        let _ = f.next();
        let home = f.next().unwrap_or(b"/");
        // Hide system accounts and root; the display manager is for normal
        // interactive accounts.  The fallback below keeps a recovery row if
        // the passwd file has no uid >= 1000 entry at all.
        if uid < 1000 {
            continue;
        }
        if name.is_empty() || name.len() >= MAX_NAME || g.nusers >= MAX_USERS {
            continue;
        }
        let u = &mut g.users[g.nusers];
        u.name = [0; MAX_NAME];
        u.name[..name.len()].copy_from_slice(name);
        u.len = name.len();
        u.uid = uid;
        u.gid = gid;
        u.home = [0; MAX_NAME];
        let hn = home.len().min(MAX_NAME - 1);
        u.home[..hn].copy_from_slice(&home[..hn]);
        u.home_len = hn;
        g.nusers += 1;
        seen += 1;
    }
    if g.nusers == 0 {
        let u = &mut g.users[0];
        *u = User::empty();
        u.name[..6].copy_from_slice(b"ferrum");
        u.len = 6;
        u.uid = 1000;
        u.gid = 1000;
        u.home[..5].copy_from_slice(b"/home");
        u.home_len = 5;
        g.nusers = 1;
        seen = 1;
    }
    let _ = seen;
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

fn submit(g: &mut Greeter) -> bool {
    if g.waiting || g.nusers == 0 {
        return false;
    }
    let user = g.users[g.selected];
    let mut line = [0u8; MAX_CTL];
    let mut n = 0usize;
    for &b in b"AUTH " {
        line[n] = b;
        n += 1;
    }
    let Some(hn) = hex_encode(user.name(), &mut line[n..]) else {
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
        line[n] = b;
        n += 1;
    }
    line[n] = b'\n';
    n += 1;
    dlog!(
        "GREETER-SUBMIT user={} session={}",
        core::str::from_utf8(user.name()).unwrap_or("?"),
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
    users: [Rect; MAX_USERS],
    pass: Rect,
    session: Rect,
    button: Rect,
    error: Rect,
}

fn layout(w: i32, h: i32) -> Layout {
    let cw = 760.min(w - 40).max(420);
    let ch = 560.min(h - 40).max(380);
    let card = Rect::new((w - cw) / 2, (h - ch) / 2, cw, ch);
    let mut users = [Rect::empty(); MAX_USERS];
    for i in 0..MAX_USERS {
        users[i] = Rect::new(card.x + 36, card.y + 174 + i as i32 * 52, 300, 44);
    }
    Layout {
        card,
        users,
        pass: Rect::new(card.x + 380, card.y + 174, 340, 44),
        session: Rect::new(card.x + 380, card.y + 264, 340, 44),
        button: Rect::new(card.x + 380, card.y + 340, 180, 48),
        error: Rect::new(card.x + 380, card.y + 404, 340, 70),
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
    c.round_rect(
        Rect::new(w / 2 - 380, h / 2 - 260, 760, 520),
        22,
        color::SURFACE0,
    );
    let l = layout(w, h);
    // A slim accent strip gives the card a display-manager identity.
    c.fill(Rect::new(l.card.x + 36, l.card.y + 30, 96, 3), color::ACCENT);
    c.text(l.card.x + 36, l.card.y + 48, "FERRUMOS", color::TEXT, 3);
    c.text(
        l.card.x + 36,
        l.card.y + 112,
        "Sign in to your session",
        color::SUBTEXT,
        1,
    );
    c.text(l.card.x + 36, l.card.y + 150, "ACCOUNT", color::MUTED, 1);
    c.text(l.card.x + 380, l.card.y + 150, "PASSWORD", color::MUTED, 1);
    c.text(l.card.x + 380, l.card.y + 240, "SESSION", color::MUTED, 1);

    for i in 0..g.nusers.min(MAX_USERS) {
        let r = l.users[i];
        let selected = i == g.selected;
        if selected {
            c.round_rect(r, 8, color::SURFACE2);
            c.fill(Rect::new(r.x, r.y + 8, 4, r.h - 16), color::ACCENT);
        } else {
            c.round_rect(r, 8, color::SURFACE1);
        }
        let u = &g.users[i];
        let name = core::str::from_utf8(u.name()).unwrap_or("?");
        c.text(r.x + 16, r.y + 14, name, if selected { color::TEXT } else { color::SUBTEXT }, 1);
        // The account list shows the uid; it never shows the shadow hash.
        let mut uidbuf = [0u8; 16];
        let mut un = 0usize;
        let mut v = u.uid;
        if v == 0 {
            uidbuf[0] = b'0';
            un = 1;
        } else {
            let mut tmp = [0u8; 12];
            let mut tn = 0usize;
            while v > 0 {
                tmp[tn] = b'0' + (v % 10) as u8;
                v /= 10;
                tn += 1;
            }
            while tn > 0 {
                uidbuf[un] = tmp[tn - 1];
                un += 1;
                tn -= 1;
            }
        }
        c.text(
            r.x + r.w - 16 - (un as i32 * 8),
            r.y + 14,
            core::str::from_utf8(&uidbuf[..un]).unwrap_or(""),
            color::FAINT,
            1,
        );
    }
    if g.nusers == 0 {
        c.text(l.card.x + 36, l.card.y + 190, "no local accounts", color::RED, 1);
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
    c.text(l.session.x + 14, l.session.y + 14,
           core::str::from_utf8(g.session_label()).unwrap_or("?"), color::TEXT, 1);
    c.text(l.session.x + l.session.w - 30, l.session.y + 14, ">", color::ACCENT, 1);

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
    } else if g.waiting {
        c.text(l.error.x, l.error.y, "Authenticating with the login service...", color::SUBTEXT, 1);
    } else {
        c.text(
            l.error.x,
            l.error.y,
            "Tab moves focus. Enter signs in. F12 quits the greeter.",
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
    for i in 0..g.nusers.min(MAX_USERS) {
        let r = l.users[i];
        dlog!(
            "GREETER-USER n={} name={} uid={} x={} y={} w={} h={}",
            i,
            core::str::from_utf8(g.users[i].name()).unwrap_or("?"),
            g.users[i].uid,
            r.x,
            r.y,
            r.w,
            r.h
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
    let order = [Focus::Users, Focus::Password, Focus::Session, Focus::Button];
    let idx = order.iter().position(|&f| f == g.focus).unwrap_or(0);
    let n = order.len();
    g.focus = if back { order[(idx + n - 1) % n] } else { order[(idx + 1) % n] };
}

fn handle_key(g: &mut Greeter, key: u32, mods: u32) -> bool {
    match key {
        GK_TAB => {
            cycle_focus(g, mods & MOD_SHIFT != 0);
            true
        }
        GK_ESC => {
            g.pass_len = 0;
            g.password = [0; MAX_PASS];
            g.clear_error();
            true
        }
        GK_F12 => {
            let _ = write_all(0, b"QUIT\n");
            false
        }
        GK_UP | GK_DOWN | GK_LEFT | GK_RIGHT => {
            let up = key == GK_UP || key == GK_LEFT;
            if g.focus == Focus::Users && g.nusers > 0 {
                if up {
                    g.selected = (g.selected + g.nusers - 1) % g.nusers;
                } else {
                    g.selected = (g.selected + 1) % g.nusers;
                }
                true
            } else if g.focus == Focus::Session && g.nsessions > 0 {
                g.session = if up {
                    (g.session + g.nsessions - 1) % g.nsessions
                } else {
                    (g.session + 1) % g.nsessions
                };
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
            } else {
                false
            }
        }
        GK_ENTER => {
            let _ = submit(g);
            true
        }
        _ => {
            if g.focus == Focus::Password {
                if let Some(ch) = key_ascii(key, mods) {
                    if g.pass_len < MAX_PASS {
                        g.password[g.pass_len] = ch;
                        g.pass_len += 1;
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
    for i in 0..g.nusers.min(MAX_USERS) {
        if l.users[i].contains(x, y) {
            g.selected = i;
            g.focus = Focus::Users;
            return true;
        }
    }
    if l.pass.contains(x, y) {
        g.focus = Focus::Password;
        return true;
    }
    if l.session.contains(x, y) {
        g.focus = Focus::Session;
        if g.nsessions > 0 {
            g.session = (g.session + 1) % g.nsessions;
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
    load_users(&mut g);
    load_sessions(&mut g);
    let gid = if drop_gid != u32::MAX { drop_gid } else { drop_uid };
    let drop_rc = drop_to(drop_uid, gid);
    if drop_uid != u32::MAX && getuid() != drop_uid && drop_rc != 0 {
        println!("ferrum-greeter: cannot drop privileges ({})", Dec(drop_rc as i64));
        return 1;
    }
    dlog!(
        "GREETER-READY socket={} users={} uid={} drop_rc={}",
        core::str::from_utf8(&path[..path_len]).unwrap_or("?"),
        g.nusers,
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
        let mut cbuf = [0u8; 64];
        if let Some(n) = ctl_read_line(0, &mut cbuf, false) {
            if n >= 4 && &cbuf[..4] == b"QUIT" {
                dlog!("GREETER-QUIT");
                return 0;
            }
        }
        if !d.pump(50) {
            dlog!("GREETER-DISCONNECT");
            return 1;
        }
        let mut dirty = false;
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
