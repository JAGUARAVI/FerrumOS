// Shared raw-terminal helpers for native full-screen programs.
//
// Used by /bin/htop and /bin/flex.  The native kernel exposes a termios
// ioctl block and poll(), so these programs do not need libc or ncurses.
// Everything here is deliberately small and freestanding:
//   - enter/leave alternate screen and restore the exact saved termios
//   - raw input with poll() so an animation can tick while waiting for a key
//   - cursor addressing and basic SGR colour
//
// The terminal is restored on q/Ctrl-C in the program loop and on
// SIGTERM/SIGQUIT/SIGHUP through a fatal handler.

pub const TUI_RESET: &[u8] = b"\x1b[0m";
pub const TUI_BOLD: &[u8] = b"\x1b[1m";
pub const TUI_DIM: &[u8] = b"\x1b[90m";
pub const TUI_RED: &[u8] = b"\x1b[91m";
pub const TUI_GREEN: &[u8] = b"\x1b[92m";
pub const TUI_YELLOW: &[u8] = b"\x1b[93m";
pub const TUI_BLUE: &[u8] = b"\x1b[94m";
pub const TUI_MAGENTA: &[u8] = b"\x1b[95m";
pub const TUI_CYAN: &[u8] = b"\x1b[96m";
pub const TUI_WHITE: &[u8] = b"\x1b[97m";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TuiKey {
    Char(u8),
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PgUp,
    PgDn,
    Esc,
    Eof,
}

static mut TUI_SAVED: Termios = Termios::zeroed();
static mut TUI_SAVED_OK: bool = false;
static mut TUI_ROWS: usize = 24;
static mut TUI_COLS: usize = 80;

pub fn tui_rows() -> usize {
    unsafe { TUI_ROWS }
}

pub fn tui_cols() -> usize {
    unsafe { TUI_COLS }
}

pub fn tui_size() -> (usize, usize) {
    let mut ws = Winsize::zeroed();
    let mut rows = 0usize;
    let mut cols = 0usize;
    if ioctl_ptr(1, TIOCGWINSZ, &mut ws) == 0 && ws.ws_row > 0 && ws.ws_col > 0 {
        rows = ws.ws_row as usize;
        cols = ws.ws_col as usize;
    } else if ioctl_ptr(0, TIOCGWINSZ, &mut ws) == 0 && ws.ws_row > 0 && ws.ws_col > 0 {
        rows = ws.ws_row as usize;
        cols = ws.ws_col as usize;
    }
    if rows == 0 || cols == 0 {
        rows = 24;
        cols = 80;
    }
    if rows > 200 { rows = 200; }
    if cols > 400 { cols = 400; }
    unsafe {
        TUI_ROWS = rows;
        TUI_COLS = cols;
    }
    (rows, cols)
}

pub fn tui_out(s: &[u8]) {
    write_all(1, s);
}

pub fn tui_move(row: usize, col: usize) {
    tui_out(b"\x1b[");
    print_num((row.max(1)) as u64);
    tui_out(b";");
    print_num((col.max(1)) as u64);
    tui_out(b"H");
}

pub fn tui_row(row: usize) {
    tui_move(row, 1);
    tui_out(b"\x1b[2K");
}

pub fn tui_clear() {
    tui_out(b"\x1b[0m\x1b[2J\x1b[H");
}

pub fn tui_show_cursor() {
    tui_out(b"\x1b[?25h");
}

pub fn tui_hide_cursor() {
    tui_out(b"\x1b[?25l");
}

pub fn tui_hline(row: usize, col: usize, width: usize, ch: u8) {
    tui_move(row, col);
    let mut i = 0;
    while i < width {
        write_all(1, &[ch]);
        i += 1;
    }
}

pub fn tui_vline(col: usize, top: usize, bottom: usize, ch: u8) {
    let mut row = top;
    while row <= bottom {
        tui_move(row, col);
        write_all(1, &[ch]);
        row += 1;
    }
}

pub fn tui_box(top: usize, left: usize, bottom: usize, right: usize) {
    if bottom <= top || right <= left {
        return;
    }
    tui_hline(top, left, right - left + 1, b'-');
    tui_hline(bottom, left, right - left + 1, b'-');
    tui_vline(left, top + 1, bottom - 1, b'|');
    tui_vline(right, top + 1, bottom - 1, b'|');
    tui_move(top, left); tui_out(b"+");
    tui_move(top, right); tui_out(b"+");
    tui_move(bottom, left); tui_out(b"+");
    tui_move(bottom, right); tui_out(b"+");
}

pub fn print_num(mut v: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    if v == 0 {
        write_all(1, b"0");
        return;
    }
    while v != 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    write_all(1, &buf[i..]);
}

/// Decimal number padded on the left with spaces to `width` columns.
pub fn pad_num(v: u64, width: usize) {
    let mut n = 1usize;
    let mut x = v;
    while x >= 10 {
        x /= 10;
        n += 1;
    }
    while n < width {
        tui_out(b" ");
        n += 1;
    }
    print_num(v);
}

/// Two-digit field (hours/minutes/seconds, percentages).
pub fn print2(v: u64) {
    let b = [b'0' + ((v / 10) % 10) as u8, b'0' + (v % 10) as u8];
    write_all(1, &b);
}

pub fn print_hms(secs: u64) {
    print2((secs / 3600) % 24);
    tui_out(b":");
    print2((secs / 60) % 60);
    tui_out(b":");
    print2(secs % 60);
}

/// Draw a `[####....]` bar.  `pct` is 0..100.  Returns the columns written.
pub fn bar(pct: u64, width: usize, fill: u8, empty: u8) -> usize {
    let pct = pct.min(100);
    let filled = (width * pct as usize + 50) / 100;
    tui_out(b"[");
    let mut i = 0;
    while i < width {
        let cell = if i < filled { fill } else { empty };
        write_all(1, &[cell]);
        i += 1;
    }
    tui_out(b"]");
    width + 2
}

pub fn name_bytes(name: &[u8; 32]) -> &[u8] {
    let mut n = 0usize;
    while n < 32 && name[n] != 0 {
        n += 1;
    }
    &name[..n]
}

pub fn u64_digits(mut v: u64) -> usize {
    let mut n = 1usize;
    while v >= 10 {
        v /= 10;
        n += 1;
    }
    n
}

extern "C" fn tui_fatal(sig: usize) {
    tui_leave();
    let _ = write(1, b"\r\n");
    exit(128 + sig);
}

pub fn tui_enter() -> bool {
    let mut cur = Termios::zeroed();
    if ioctl_ptr(0, TCGETS, &mut cur) < 0 {
        return false;
    }
    unsafe {
        TUI_SAVED = cur;
        TUI_SAVED_OK = true;
    }
    let _ = signal(SIGTERM, tui_fatal as usize);
    let _ = signal(SIGQUIT, tui_fatal as usize);
    let _ = signal(SIGHUP, tui_fatal as usize);

    let mut raw = cur;
    raw.lflag &= !(ICANON | ECHO | ISIG);
    raw.iflag &= !0x0100u32; // ICRNL: Enter is CR, Ctrl-J stays LF.
    if ioctl_ptr_const(0, TCSETS, &raw) < 0 {
        unsafe { TUI_SAVED_OK = false; }
        return false;
    }
    tui_out(b"\x1b[?1049h\x1b[?25l\x1b[0m\x1b[2J\x1b[H");
    tui_size();
    true
}

pub fn tui_leave() {
    unsafe {
        if !TUI_SAVED_OK {
            return;
        }
        TUI_SAVED_OK = false;
        let t = core::ptr::addr_of!(TUI_SAVED) as *const Termios;
        let _ = ioctl(0, TCSETS, t as usize);
    }
    tui_out(b"\x1b[0m\x1b[?25h\x1b[?1049l");
}

/// Non-blocking (bounded) key read.  Returns None when no key arrived within
/// `timeout_ms`; an animation can call this once per frame.
pub fn tui_key(timeout_ms: i64) -> Option<TuiKey> {
    let mut pfd = [PollFd::new(0, POLLIN)];
    let r = poll(&mut pfd, timeout_ms);
    if r <= 0 || pfd[0].revents & POLLIN == 0 {
        return None;
    }
    let c = read_byte()?;
    if c == 0x1b {
        let b1 = match read_byte_timeout(25) {
            Some(b) => b,
            None => return Some(TuiKey::Esc),
        };
        if b1 == b'[' || b1 == b'O' {
            let b2 = match read_byte_timeout(25) {
                Some(b) => b,
                None => return Some(TuiKey::Esc),
            };
            let numeric = b2.is_ascii_digit();
            let code = if numeric {
                match read_byte_timeout(25) {
                    Some(c) => c,
                    None => return Some(TuiKey::Esc),
                }
            } else {
                b2
            };
            return Some(match code {
                b'A' => TuiKey::Up,
                b'B' => TuiKey::Down,
                b'C' => TuiKey::Right,
                b'D' => TuiKey::Left,
                b'H' => TuiKey::Home,
                b'F' => TuiKey::End,
                b'~' if numeric => match b2 {
                    b'1' | b'7' => TuiKey::Home,
                    b'4' | b'8' => TuiKey::End,
                    b'5' => TuiKey::PgUp,
                    b'6' => TuiKey::PgDn,
                    _ => TuiKey::Esc,
                },
                _ => TuiKey::Esc,
            });
        }
        return Some(TuiKey::Esc);
    }
    Some(TuiKey::Char(c))
}

fn read_byte() -> Option<u8> {
    let mut b = [0u8; 1];
    loop {
        let n = read(0, &mut b);
        if n == 1 {
            return Some(b[0]);
        }
        if n == 0 {
            return None;
        }
        if n == EINTR {
            continue;
        }
        if n == EAGAIN {
            return None;
        }
        return None;
    }
}

fn read_byte_timeout(ms: i64) -> Option<u8> {
    let mut pfd = [PollFd::new(0, POLLIN)];
    if poll(&mut pfd, ms) <= 0 || pfd[0].revents & POLLIN == 0 {
        return None;
    }
    read_byte()
}
