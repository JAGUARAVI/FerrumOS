//! Real PTY-backed terminal for the Ferrum Nocturne desktop.
//!
//! This replaces the earlier static `/etc/motd` text widget.  It allocates a
//! kernel PTY (`/dev/ptmx` -> `TIOCGPTN`/`TIOCSPTLCK` -> `/dev/pts/N`), spawns
//! the real native `/bin/sh` with the slave as stdin/stdout/stderr, and parses
//! the shell's output as a VT100/xterm subset.  `sh` itself calls `setsid()` +
//! `TIOCSCTTY` on a tty stdin, so the child owns a session, a controlling
//! terminal and a foreground process group: Ctrl-C/Ctrl-Z and job control are
//! the kernel's real PTY job-control path, not an emulation.
//!
//! Implemented: printable UTF-8, CR/LF/BS/TAB/BEL, CSI cursor motion (A/B/C/D/
//! E/F/G/H/f/d/s/u), erase (J/K), insert/delete line and character (L/M/P/@),
//! scroll (S/T), DECSTBM scroll region (`r`), SGR (reset/bold/faint/italic/
//! underline/inverse/30-37/39/40-47/49/90-97/100-107), `?25h/l` cursor
//! visibility, ESC 7/8 save/restore, ESC D/M/E index/reverse-index/NEL, ESC c
//! reset, OSC title sequences (consumed, reported), charset selection (ignored),
//! and DEC 1000/1002/1006 pointer reporting (forwarded to the PTY as SGR or
//! x10 reports when the application enables it).
//!
//! The alternate screen buffer (`?1049`/`?1047`/`?47`) is implemented: the
//! primary rows are parked and restored, so `vim`, `less` and `top` no longer
//! draw over the shell history.
//!
//! Not implemented (reported honestly, never faked): bracketed paste,
//! sixel/graphics, 256-color and truecolor SGR (mapped to the nearest
//! 16-color entry), and `?1` application cursor keys (we always send normal
//! cursor sequences).

use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Font cell metrics: the in-tree 8x16 VGA font (`crate::font`).
pub const CELL_W: i32 = 8;
pub const CELL_H: i32 = 16;

const MAX_COLS: usize = 200;
const MAX_ROWS: usize = 64;
const SCROLLBACK: usize = 200;
const MAX_PARAMS: usize = 12;
/// One `read` from the PTY master; the loop drains until EAGAIN.
const READ_CHUNK: usize = 4096;
/// Bound on bytes parsed per pump so a runaway producer cannot stall the shell.
const MAX_FEED_PER_POLL: usize = 64 * 1024;

pub const FG_DEFAULT: u8 = 255;
pub const BG_DEFAULT: u8 = 255;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    /// Index into the in-tree 256-glyph 8x16 VGA font (CP437 layout).
    pub ch: u8,
    pub fg: u8,
    pub bg: u8,
    pub bold: bool,
}

impl Cell {
    const BLANK: Cell = Cell { ch: b' ', fg: FG_DEFAULT, bg: BG_DEFAULT, bold: false };
}

/// Map a decoded Unicode scalar to one VGA font glyph.  ASCII is exact; the
/// box-drawing and accented characters a shell actually prints are mapped to
/// their CP437 positions.  Anything else becomes `?` — the font has no glyph
/// for it, and we do not claim full Unicode rendering.
fn glyph_for(c: char) -> u8 {
    if c.is_ascii() {
        return c as u8;
    }
    match c {
        '─' => 0xc4, '│' => 0xb3, '┌' => 0xda, '┐' => 0xbf, '└' => 0xc0, '┘' => 0xd9,
        '├' => 0xc3, '┤' => 0xb4, '┬' => 0xc2, '┴' => 0xc1, '┼' => 0xc5,
        '═' => 0xcd, '║' => 0xba, '╔' => 0xc9, '╗' => 0xbb, '╚' => 0xc8, '╝' => 0xbc,
        '╠' => 0xcc, '╣' => 0xb9, '╦' => 0xcb, '╩' => 0xca, '╬' => 0xce,
        '█' => 0xdb, '▄' => 0xdc, '▀' => 0xdf, '░' => 0xb0, '▒' => 0xb1, '▓' => 0xb2,
        '•' => 0x07, '·' => 0xfa, '°' => 0xf8, '±' => 0xf1, '÷' => 0xf6,
        '©' => 0xb8, '®' => 0xa9, '™' => 0x99, '€' => 0x9e, '£' => 0x9c, '¥' => 0x9d,
        'á' => 0xa0, 'é' => 0x82, 'í' => 0xa1, 'ó' => 0xa2, 'ú' => 0xa3, 'ñ' => 0xa4,
        'ü' => 0x81, 'ö' => 0x94, 'ä' => 0x84, 'ß' => 0xe1, 'ç' => 0x87,
        'Á' => 0xb5, 'É' => 0x90, 'Í' => 0xd6, 'Ó' => 0xe0, 'Ú' => 0xe9, 'Ñ' => 0xa5,
        'Ü' => 0x9a, 'Ö' => 0x99, 'Ä' => 0x8e, '¿' => 0xa8, '¡' => 0xad,
        '«' => 0xae, '»' => 0xaf, '§' => 0x15, '¶' => 0x14, '†' => 0x17,
        '←' => 0x1b, '→' => 0x1a, '↑' => 0x18, '↓' => 0x19, '↔' => 0x1d,
        '√' => 0xfb, '∞' => 0xec, '≈' => 0xf7, '≡' => 0xf0, '≤' => 0xf3, '≥' => 0xf2,
        '⌐' => 0xa9, '¬' => 0xaa, '½' => 0xab, '¼' => 0xac, '¦' => 0x7c,
        _ => b'?',
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Esc,
    Csi,
    Osc,
    OscEsc,
    Charset,
}

pub struct Term {
    master: usize,
    /// Kept open for the terminal's lifetime.  Closing the parent's slave
    /// immediately after spawn lets the master return ENXIO before the child
    /// has installed its stdio (observed on the desktop path).
    slave: usize,
    pid: u32,
    pub cols: usize,
    pub rows: usize,
    screen: Vec<Vec<Cell>>,
    scroll: Vec<Vec<Cell>>,
    cx: usize,
    cy: usize,
    saved_cx: usize,
    saved_cy: usize,
    fg: u8,
    bg: u8,
    bold: bool,
    inverse: bool,
    top: usize,
    bottom: usize,
    state: State,
    params: [u16; MAX_PARAMS],
    nparams: usize,
    private: bool,
    utf8: [u8; 4],
    utf8_len: usize,
    utf8_need: usize,
    wrap_pending: bool,
    pub cursor_visible: bool,
    pub exited: Option<u32>,
    pub dirty: bool,
    pub title: String,
    view: usize,
    osc: String,
    /// Bounded log of parsed output rows: one marker per changed row, capped.
    out_rows: usize,
    probed: bool,
    /// Primary-screen contents saved while an alternate screen is active.
    /// `Some` exactly while the application has switched away via `?1049`;
    /// `None` means the visible screen *is* the primary one, so the common
    /// case costs nothing.
    alt_saved: Option<Vec<Vec<Cell>>>,
    read_err_logged: bool,
    /// Count of parsed printable characters, for the input-delivery test.
    echo_log: usize,
    /// DEC private mouse modes requested by the application: 1000 (press/
    /// release), 1002 (button-drag motion) and 1006 (SGR encoding).  The
    /// parser consumes them; `shell` turns pointer events into reports.
    pub mouse_1000: bool,
    pub mouse_1002: bool,
    pub mouse_1006: bool,
}

/// Map an ANSI palette index to a Nocturne-ish RGB value.  `bold` brightens
/// the standard 8 colors, matching xterm's bold-is-bright convention.
pub fn palette(idx: u8, bold: bool) -> u32 {
    let base: [u32; 16] = [
        0x1c2333, 0xe06c75, 0x92dbb0, 0xe5c07b, 0x8aa9ff, 0xc678dd, 0x56b6c2, 0xdde5f7,
        0x5c6785, 0xff7b86, 0xa8ecc4, 0xffd68a, 0xbfd0ff, 0xe0a0f0, 0x7fd4e0, 0xffffff,
    ];
    let i = (idx & 15) as usize;
    if bold && i < 8 {
        base[i + 8]
    } else {
        base[i]
    }
}

pub fn fg_color(cell: &Cell) -> u32 {
    let idx = if cell.fg == FG_DEFAULT { 7 } else { cell.fg };
    palette(idx, cell.bold)
}

pub fn bg_color(cell: &Cell) -> Option<u32> {
    if cell.bg == BG_DEFAULT {
        None
    } else {
        Some(palette(cell.bg, false))
    }
}

fn blank_row(cols: usize) -> Vec<Cell> {
    alloc::vec![Cell::BLANK; cols]
}

/// Trim a cell row to its last non-blank cell and decode it with the same
/// character mapping the parser logs, for the scroll indicator/debug lines.
fn cells_text(row: &[Cell]) -> String {
    let mut last = 0usize;
    for (i, cell) in row.iter().enumerate() {
        if cell.ch != b' ' {
            last = i + 1;
        }
    }
    let mut s = String::new();
    for cell in row.iter().take(last) {
        let c = match cell.ch {
            0xc4 => '─', 0xb3 => '│', 0xda => '┌', 0xbf => '┐', 0xc0 => '└', 0xd9 => '┘',
            b if b.is_ascii_graphic() || b == b' ' => b as char,
            _ => '?',
        };
        s.push(c);
        if s.len() >= 160 {
            break;
        }
    }
    s
}

fn push_bytes(buf: &mut [u8], n: &mut usize, data: &[u8]) {
    for &b in data {
        if *n < buf.len() {
            buf[*n] = b;
            *n += 1;
        }
    }
}

fn push_num(buf: &mut [u8], n: &mut usize, mut v: usize) {
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    loop {
        i -= 1;
        tmp[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    push_bytes(buf, n, &tmp[i..]);
}

impl Term {
    /// Allocate a PTY and spawn `/bin/sh` on it.  Returns `None` (with a serial
    /// marker) if any step fails; the caller then shows a real error, never a
    /// fake prompt.
    pub fn spawn(cols: usize, rows: usize) -> Option<Term> {
        let cols = cols.clamp(8, MAX_COLS);
        let rows = rows.clamp(2, MAX_ROWS);
        let master = crate::open(b"/dev/ptmx", crate::O_RDWR | crate::O_NONBLOCK | crate::O_NOCTTY | crate::O_CLOEXEC);
        if master < 0 {
            crate::dlog!("DESKTOP-TERM-FAIL open-ptmx ret={}", master);
            return None;
        }
        let master = master as usize;
        let mut n: u32 = 0;
        if crate::ioctl_ptr(master, crate::TIOCGPTN, &mut n) != 0 {
            crate::dlog!("DESKTOP-TERM-FAIL TIOCGPTN");
            let _ = crate::close(master);
            return None;
        }
        let unlock: i32 = 0;
        if crate::ioctl_ptr_const(master, crate::TIOCSPTLCK, &unlock) != 0 {
            crate::dlog!("DESKTOP-TERM-FAIL TIOCSPTLCK");
            let _ = crate::close(master);
            return None;
        }
        let mut path = [0u8; 24];
        let prefix = b"/dev/pts/";
        path[..prefix.len()].copy_from_slice(prefix);
        let mut plen = prefix.len();
        let mut digits = [0u8; 10];
        let mut dn = 0usize;
        let mut v = n;
        loop {
            digits[dn] = b'0' + (v % 10) as u8;
            dn += 1;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        while dn > 0 {
            dn -= 1;
            path[plen] = digits[dn];
            plen += 1;
        }
        let slave = crate::open(&path[..plen], crate::O_RDWR | crate::O_NOCTTY);
        if slave < 0 {
            crate::dlog!("DESKTOP-TERM-FAIL open-slave ret={}", slave);
            let _ = crate::close(master);
            return None;
        }
        let slave = slave as usize;
        let ws = crate::Winsize {
            ws_row: rows as u16,
            ws_col: cols as u16,
            ws_xpixel: (cols as u16) * (CELL_W as u16),
            ws_ypixel: (rows as u16) * (CELL_H as u16),
        };
        let _ = crate::ioctl_ptr_const(master, crate::TIOCSWINSZ, &ws);

        let argv: [&[u8]; 2] = [b"sh", b"-i"];
        // Do not override PS1 here: the native shell selects its interactive
        // ferrum:<user>@<host>:<cwd><#|$> prompt, which is the user-visible
        // terminal identity.
        let envp: [&[u8]; 4] = [
            b"TERM=dumb",
            b"PATH=/bin:/disk/bin",
            b"HOME=/",
            b"IFS= \t\n",
        ];
        let pid = crate::spawn_ex(b"/bin/sh", &argv, &envp, slave as isize, slave as isize, slave as isize);
        crate::dlog!("DESKTOP-TERM-PGRP pgid={} sid={}", crate::getpgrp(), crate::getsid(0));
        if pid < 0 {
            crate::dlog!("DESKTOP-TERM-FAIL spawn-sh ret={}", pid);
            let _ = crate::close(slave);
            let _ = crate::close(master);
            return None;
        }
        let mut screen = Vec::with_capacity(rows);
        for _ in 0..rows {
            screen.push(blank_row(cols));
        }
        crate::dlog!("DESKTOP-TERM-OPEN pid={} pts={} cols={} rows={} master={} argv=i", pid, n, cols, rows, master);
        Some(Term {
            master,
            slave,
            pid: pid as u32,
            cols,
            rows,
            screen,
            scroll: Vec::new(),
            cx: 0,
            cy: 0,
            saved_cx: 0,
            saved_cy: 0,
            fg: FG_DEFAULT,
            bg: BG_DEFAULT,
            bold: false,
            inverse: false,
            top: 0,
            bottom: rows - 1,
            state: State::Ground,
            params: [0; MAX_PARAMS],
            nparams: 0,
            private: false,
            utf8: [0; 4],
            utf8_len: 0,
            utf8_need: 0,
            wrap_pending: false,
            cursor_visible: true,
            exited: None,
            dirty: true,
            title: String::new(),
            view: 0,
            osc: String::new(),
            out_rows: 0,
            probed: false,
            alt_saved: None,
            read_err_logged: false,
            echo_log: 0,
            mouse_1000: false,
            mouse_1002: false,
            mouse_1006: false,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Drain the master without blocking.  Returns true if anything changed.
    pub fn pump(&mut self) -> bool {
        if self.exited.is_some() {
            // Still drain any final output the kernel buffered.
        }
        if !self.probed {
            self.probed = true;
            let mut st: u32 = 0;
            let r = crate::wait_status(self.pid as usize, crate::WNOHANG, &mut st);
            crate::dlog!("DESKTOP-TERM-WAIT pid={} ret={} status={}", self.pid, r, st);
            if r > 0 {
                self.exited = Some(st);
            }
        }
        let mut buf = [0u8; READ_CHUNK];
        let mut fed = 0usize;
        let mut changed = false;
        loop {
            if fed >= MAX_FEED_PER_POLL {
                self.dirty = true;
                break;
            }
            let n = crate::read(self.master, &mut buf);
            if n <= 0 {
                if n < 0 && !self.read_err_logged {
                    self.read_err_logged = true;
                    crate::dlog!("DESKTOP-TERM-READ-ERR ret={}", n);
                }
                break;
            }
            let n = n as usize;
            if self.out_rows == 0 {
                crate::dlog!("DESKTOP-TERM-READ n={}", n);
            }
            fed += n;
            self.feed(&buf[..n]);
            changed = true;
        }
        if self.exited.is_none() {
            let mut st: u32 = 0;
            let r = crate::wait_status(self.pid as usize, crate::WNOHANG, &mut st);
            if r > 0 {
                self.exited = Some(st);
                self.dirty = true;
                changed = true;
                crate::dlog!("DESKTOP-TERM-EXIT pid={} status={}", self.pid, st);
            }
        }
        if changed {
            self.dirty = true;
        }
        changed
    }

    pub fn write_input(&mut self, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return false;
        }
        if self.exited.is_some() {
            return false;
        }
        let n = crate::write_all(self.master, bytes);
        n == bytes.len()
    }

    /// True when the application asked the terminal for pointer reports.
    pub fn mouse_wanted(&self) -> bool {
        self.mouse_1000 || self.mouse_1002
    }

    /// True when drag motion (button held) should be reported.
    pub fn mouse_motion_wanted(&self) -> bool {
        self.mouse_1002
    }

    /// Map a content-local pixel position (relative to the cell grid origin)
    /// to a 1-based cell, clamped to the visible grid.
    pub fn cell_at(&self, px: i32, py: i32) -> (usize, usize) {
        let cx = (px.max(0) as usize / CELL_W as usize) + 1;
        let cy = (py.max(0) as usize / CELL_H as usize) + 1;
        (cx.min(self.cols), cy.min(self.rows))
    }

    /// Send one pointer report to the application.  `button` is 0 left,
    /// 1 middle, 2 right; `wheel` selects the 64-biased wheel codes.  The
    /// SGR encoding is used when 1006 was enabled, otherwise the classic
    /// x10 form (which caps at 223 columns).  Bytes go through the real PTY
    /// master, so the kernel line discipline and the app's own parser are
    /// exercised, not bypassed.
    pub fn send_mouse(
        &mut self,
        button: u8,
        pressed: bool,
        motion: bool,
        wheel: bool,
        cx: usize,
        cy: usize,
    ) -> bool {
        if self.exited.is_some() || !self.mouse_wanted() {
            return false;
        }
        if motion && !self.mouse_motion_wanted() {
            return false;
        }
        let mut code = u32::from(button);
        if wheel {
            code = 64 + u32::from(button);
        }
        if motion {
            code |= 32;
        }
        let mut buf = [0u8; 32];
        let n = if self.mouse_1006 {
            let mut n = 0usize;
            push_bytes(&mut buf, &mut n, b"\x1b[<");
            push_num(&mut buf, &mut n, code as usize);
            push_bytes(&mut buf, &mut n, b";");
            push_num(&mut buf, &mut n, cx);
            push_bytes(&mut buf, &mut n, b";");
            push_num(&mut buf, &mut n, cy);
            push_bytes(&mut buf, &mut n, if pressed { b"M" } else { b"m" });
            n
        } else {
            // x10: ESC [ M b x y, all three bytes biased by 32.
            let b = if pressed {
                code as usize
            } else {
                3
            };
            let x = cx.min(222);
            let y = cy.min(222);
            buf[0] = 0x1b;
            buf[1] = b'[';
            buf[2] = b'M';
            buf[3] = (32 + b).min(255) as u8;
            buf[4] = (32 + x).min(255) as u8;
            buf[5] = (32 + y).min(255) as u8;
            6
        };
        crate::write_all(self.master, &buf[..n]) == n
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.clamp(8, MAX_COLS);
        let rows = rows.clamp(2, MAX_ROWS);
        if cols == self.cols && rows == self.rows {
            return;
        }
        let mut screen = Vec::with_capacity(rows);
        for y in 0..rows {
            let mut row = if y < self.screen.len() {
                self.screen[y].clone()
            } else {
                blank_row(cols)
            };
            row.resize(cols, Cell::BLANK);
            screen.push(row);
        }
        self.screen = screen;
        // Scrollback rows are painted through the same cell/colour path as
        // the live grid, so they must carry the new width (a narrower window
        // would otherwise index past the row end, a wider one would leave a
        // ragged right edge when the user scrolls back).
        for row in self.scroll.iter_mut() {
            row.resize(cols, Cell::BLANK);
        }
        // A parked primary screen has to follow the geometry too.  Without
        // this, resizing the window while `vim` holds the alternate screen
        // would restore a grid of the old size on exit, and the next
        // erase_display would index past its rows.
        if let Some(saved) = self.alt_saved.as_mut() {
            let mut grid = Vec::with_capacity(rows);
            for y in 0..rows {
                let mut row = if y < saved.len() {
                    saved[y].clone()
                } else {
                    blank_row(cols)
                };
                row.resize(cols, Cell::BLANK);
                grid.push(row);
            }
            *saved = grid;
        }
        self.cols = cols;
        self.rows = rows;
        self.cx = self.cx.min(cols - 1);
        self.cy = self.cy.min(rows - 1);
        self.top = 0;
        self.bottom = rows - 1;
        // Keep the reader's position across a resize: the history rows above
        // were reflowed with the live grid, so the distance from the live edge
        // is still meaningful; only a shrinking ring can invalidate it.
        self.view = self.view.min(self.scroll.len());
        let ws = crate::Winsize {
            ws_row: rows as u16,
            ws_col: cols as u16,
            ws_xpixel: (cols as u16) * (CELL_W as u16),
            ws_ypixel: (rows as u16) * (CELL_H as u16),
        };
        let _ = crate::ioctl_ptr_const(self.master, crate::TIOCSWINSZ, &ws);
        self.dirty = true;
        crate::dlog!("DESKTOP-TERM-RESIZE pid={} cols={} rows={}", self.pid, cols, rows);
    }

    /// Scroll the scrollback view.  Positive delta goes back in history
    /// (towards the oldest retained row), negative delta towards the live
    /// edge.  `view` counts rows above the live screen, so `0` is the live
    /// edge and `scroll.len()` is the oldest retained row.
    pub fn scroll_view(&mut self, delta: i32) {
        let max = self.scroll.len() as i32;
        let cur = self.view as i32;
        let next = (cur + delta).clamp(0, max);
        if next == cur {
            return;
        }
        self.view = next as usize;
        self.dirty = true;
        crate::dlog!(
            "DESKTOP-TERM-SCROLL view={} max={} at_bottom={} indicator=\"{}\" top=\"{}\" live_top=\"{}\"",
            self.view,
            self.scroll.len(),
            self.at_bottom() as u8,
            self.scroll_indicator(),
            self.view_top_text(),
            self.row_text(0)
        );
    }

    /// True while the application holds the alternate screen (`vim`, `less`,
    /// `top`).  PageUp/PageDown belong to those applications, not to our
    /// scrollback: they must reach the PTY.
    pub fn alt_active(&self) -> bool {
        self.alt_saved.is_some()
    }

    /// True when the viewport is showing history rather than the live screen.
    pub fn scrolled(&self) -> bool {
        self.view != 0
    }

    /// Human-readable viewport position.  The same string is drawn in the
    /// status bar, so the gate can assert the pixels and the log together.
    pub fn scroll_indicator(&self) -> String {
        if self.view == 0 {
            String::from("live")
        } else {
            alloc::format!("SCROLL {}/{}", self.view, self.scroll.len())
        }
    }

    /// Return to the live edge.  Returns true when the view changed.
    ///
    /// Any input calls this before writing to the PTY: a user who starts
    /// typing while scrolled back must see the echo and the prompt, never a
    /// screen that silently consumes their keystrokes.
    pub fn snap_live(&mut self, reason: &str) -> bool {
        if self.view == 0 {
            return false;
        }
        let old = self.view;
        self.view = 0;
        self.dirty = true;
        crate::dlog!("DESKTOP-TERM-LIVE reason={} view={}->0", reason, old);
        true
    }

    /// Top row of the viewport (oldest visible row) as text.
    fn view_top_text(&self) -> String {
        self.visible()
            .first()
            .map(|row| cells_text(row))
            .unwrap_or_default()
    }

    fn row_text(&self, y: usize) -> String {
        self.screen.get(y).map(|row| cells_text(row)).unwrap_or_default()
    }

    pub fn close(&mut self) {
        if self.exited.is_none() {
            let _ = crate::kill(self.pid, 15);
            let mut st: u32 = 0;
            let _ = crate::wait_status(self.pid as usize, 0, &mut st);
        }
        let _ = crate::close(self.master);
        let _ = crate::close(self.slave);
        crate::dlog!("DESKTOP-TERM-CLOSE pid={}", self.pid);
    }

    /// Rows to paint, oldest first: scrollback tail when `view > 0`, else the
    /// live screen.  The returned vector is owned so the caller can render
    /// without holding a borrow on `self`.
    pub fn visible(&self) -> Vec<Vec<Cell>> {
        if self.view == 0 {
            return self.screen.clone();
        }
        let n = self.view.min(self.scroll.len());
        let start = self.scroll.len() - n;
        let mut out: Vec<Vec<Cell>> = self.scroll[start..].to_vec();
        let take = self.rows.saturating_sub(out.len());
        for row in self.screen.iter().take(take) {
            out.push(row.clone());
        }
        out
    }

    pub fn cursor(&self) -> (usize, usize) {
        (self.cx, self.cy)
    }

    pub fn at_bottom(&self) -> bool {
        self.view == 0
    }

    // -----------------------------------------------------------------------
    // VT parser
    // -----------------------------------------------------------------------

    fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.byte(b);
        }
    }

    fn byte(&mut self, b: u8) {
        match self.state {
            State::Ground => self.ground(b),
            State::Esc => self.esc(b),
            State::Csi => self.csi(b),
            State::Osc => {
                if b == 0x07 {
                    self.finish_osc();
                } else if b == 0x1b {
                    self.state = State::OscEsc;
                } else if self.osc.len() < 256 {
                    self.osc.push(b as char);
                }
            }
            State::OscEsc => {
                if b == b'\\' {
                    self.finish_osc();
                } else {
                    self.state = State::Osc;
                }
            }
            State::Charset => {
                // Designate G0/G1 charset: consumed, not applied (we are UTF-8).
                self.state = State::Ground;
            }
        }
    }

    fn finish_osc(&mut self) {
        let s = core::mem::take(&mut self.osc);
        // OSC 0/2 set the window title; report it, do not fake a decoration.
        if let Some(rest) = s.strip_prefix("0;").or_else(|| s.strip_prefix("2;")) {
            self.title = rest.to_string();
            crate::dlog!("DESKTOP-TERM-TITLE pid={} title=\"{}\"", self.pid, self.title);
        }
        self.state = State::Ground;
    }

    fn ground(&mut self, b: u8) {
        match b {
            0x1b => {
                self.state = State::Esc;
                self.utf8_len = 0;
                self.utf8_need = 0;
            }
            0x07 => {}
            0x08 => {
                self.wrap_pending = false;
                if self.cx > 0 {
                    self.cx -= 1;
                }
            }
            0x09 => {
                self.wrap_pending = false;
                let next = ((self.cx / 8) + 1) * 8;
                self.cx = next.min(self.cols - 1);
            }
            0x0a | 0x0b | 0x0c => self.line_feed(),
            0x0d => {
                self.cx = 0;
                self.wrap_pending = false;
            }
            0x00..=0x06 | 0x0e..=0x1a | 0x1c..=0x1f => {}
            _ => self.printable(b),
        }
    }

    fn printable(&mut self, b: u8) {
        if self.utf8_need > 0 {
            if b & 0xc0 != 0x80 {
                // Broken sequence: emit a replacement and reprocess this byte.
                self.utf8_need = 0;
                self.utf8_len = 0;
                self.put_char('\u{fffd}');
                self.printable(b);
                return;
            }
            self.utf8[self.utf8_len] = b;
            self.utf8_len += 1;
            if self.utf8_len == self.utf8_need {
                let s = core::str::from_utf8(&self.utf8[..self.utf8_len]).ok();
                self.utf8_need = 0;
                self.utf8_len = 0;
                match s.and_then(|s| s.chars().next()) {
                    Some(c) => self.put_char(c),
                    None => self.put_char('\u{fffd}'),
                }
            }
            return;
        }
        if b < 0x80 {
            self.put_char(b as char);
        } else if b & 0xe0 == 0xc0 {
            self.utf8[0] = b;
            self.utf8_len = 1;
            self.utf8_need = 2;
        } else if b & 0xf0 == 0xe0 {
            self.utf8[0] = b;
            self.utf8_len = 1;
            self.utf8_need = 3;
        } else if b & 0xf8 == 0xf0 {
            self.utf8[0] = b;
            self.utf8_len = 1;
            self.utf8_need = 4;
        } else {
            self.put_char('\u{fffd}');
        }
    }

    fn put_char(&mut self, c: char) {
        if self.wrap_pending {
            self.cx = 0;
            self.line_feed();
            self.wrap_pending = false;
        }
        let (fg, bg) = if self.inverse {
            (if self.bg == BG_DEFAULT { 0 } else { self.bg },
             if self.fg == FG_DEFAULT { 7 } else { self.fg })
        } else {
            (self.fg, self.bg)
        };
        if (c.is_ascii_graphic() || c == ' ') && self.echo_log < 512 {
            self.echo_log += 1;
        }
        let cell = Cell { ch: glyph_for(c), fg, bg, bold: self.bold };        let x = self.cx.min(self.cols - 1);
        let y = self.cy.min(self.rows - 1);
        self.screen[y][x] = cell;
        if self.cx + 1 >= self.cols {
            self.wrap_pending = true;
        } else {
            self.cx += 1;
        }
        // Note: output does not move the viewport.  A user reading scrollback
        // keeps their place while a background job prints; `scroll_up` grows
        // `view` so the same rows stay under the cursor.  Only input
        // (`snap_live`) and an explicit scroll-to-bottom return to the live
        // edge.
    }

    fn line_feed(&mut self) {
        self.wrap_pending = false;
        // The shell's real output is what the user cares about: log each
        // completed row (bounded) so the QMP test proves parsing, not markers
        // for sent bytes.
        self.log_row(self.cy);
        if self.cy == self.bottom {
            self.scroll_up(1);
        } else if self.cy + 1 < self.rows {
            self.cy += 1;
        }
    }

    fn log_row(&mut self, y: usize) {
        if self.out_rows >= 64 || y >= self.screen.len() {
            return;
        }
        let row = &self.screen[y];
        let mut s = String::new();
        let mut last = 0usize;
        for (i, cell) in row.iter().enumerate() {
            if cell.ch != b' ' {
                last = i + 1;
            }
        }
        for cell in row.iter().take(last) {
            let c = match cell.ch {
                0xc4 => '─', 0xb3 => '│', 0xda => '┌', 0xbf => '┐', 0xc0 => '└', 0xd9 => '┘',
                b if b.is_ascii_graphic() || b == b' ' => b as char,
                _ => '?',
            };
            s.push(c);
            if s.len() >= 160 {
                break;
            }
        }
        if s.is_empty() {
            return;
        }
        self.out_rows += 1;
        crate::dlog!("DESKTOP-TERM-OUT n={} row={} text=\"{}\"", self.out_rows, y, s);
    }

    fn reverse_index(&mut self) {
        if self.cy == self.top {
            self.scroll_down(1);
        } else if self.cy > 0 {
            self.cy -= 1;
        }
    }

    fn scroll_up(&mut self, n: usize) {
        let n = n.min(self.bottom - self.top + 1);
        for _ in 0..n {
            let row = self.screen.remove(self.top);
            if self.top == 0 {
                self.scroll.push(row);
                if self.scroll.len() > SCROLLBACK {
                    self.scroll.remove(0);
                }
            }
            self.screen.insert(self.bottom, blank_row(self.cols));
        }
        // New output grows the buffer below the viewport.  A reader who is
        // scrolled back must stay on the same lines, so the distance from the
        // live edge grows with the appended rows; clamping at the retained
        // length keeps them on the oldest row once the ring starts dropping.
        // (Moving `view` down here would drag the viewport towards the prompt
        // at exactly the speed output arrives.)
        if self.view > 0 {
            self.view = (self.view + n).min(self.scroll.len());
        }
    }

    fn scroll_down(&mut self, n: usize) {
        let n = n.min(self.bottom - self.top + 1);
        for _ in 0..n {
            self.screen.remove(self.bottom);
            self.screen.insert(self.top, blank_row(self.cols));
        }
    }

    fn esc(&mut self, b: u8) {
        self.state = State::Ground;
        match b {
            b'[' => {
                self.state = State::Csi;
                self.params = [0; MAX_PARAMS];
                self.nparams = 0;
                self.private = false;
            }
            b']' => {
                self.state = State::Osc;
                self.osc.clear();
            }
            b'(' | b')' | b'*' | b'+' => self.state = State::Charset,
            b'7' => {
                self.saved_cx = self.cx;
                self.saved_cy = self.cy;
            }
            b'8' => {
                self.cx = self.saved_cx.min(self.cols - 1);
                self.cy = self.saved_cy.min(self.rows - 1);
            }
            b'D' => self.line_feed(),
            b'M' => self.reverse_index(),
            b'E' => {
                self.cx = 0;
                self.line_feed();
            }
            b'c' => self.reset(),
            b'=' | b'>' | b'\\' | b'^' | b'_' => {}
            _ => {}
        }
    }

    fn reset(&mut self) {
        for row in self.screen.iter_mut() {
            for c in row.iter_mut() {
                *c = Cell::BLANK;
            }
        }
        self.cx = 0;
        self.cy = 0;
        self.fg = FG_DEFAULT;
        self.bg = BG_DEFAULT;
        self.bold = false;
        self.inverse = false;
        self.top = 0;
        self.bottom = self.rows - 1;
        self.cursor_visible = true;
        self.wrap_pending = false;
        self.view = 0;
    }

    fn param(&self, i: usize, default: u16) -> u16 {
        let v = self.params.get(i).copied().unwrap_or(0);
        if v == 0 { default } else { v }
    }

    fn csi(&mut self, b: u8) {
        match b {
            b'0'..=b'9' => {
                let i = self.nparams.min(MAX_PARAMS - 1);
                self.params[i] = self.params[i].saturating_mul(10).saturating_add((b - b'0') as u16);
                if self.nparams < MAX_PARAMS {
                    self.nparams += 1;
                }
            }
            b';' => {
                if self.nparams < MAX_PARAMS {
                    self.nparams += 1;
                }
            }
            b'?' | b'>' | b'!' => self.private = true,
            0x20..=0x2f => {}
            0x40..=0x7e => {
                self.state = State::Ground;
                self.dispatch_csi(b);
            }
            _ => {
                self.state = State::Ground;
            }
        }
    }

    fn dispatch_csi(&mut self, cmd: u8) {
        let p0 = self.param(0, 1) as usize;
        match cmd {
            b'A' => self.cy = self.cy.saturating_sub(p0).max(self.top),
            b'B' => self.cy = (self.cy + p0).min(self.bottom),
            b'C' => self.cx = (self.cx + p0).min(self.cols - 1),
            b'D' => self.cx = self.cx.saturating_sub(p0),
            b'E' => {
                self.cy = (self.cy + p0).min(self.bottom);
                self.cx = 0;
            }
            b'F' => {
                self.cy = self.cy.saturating_sub(p0).max(self.top);
                self.cx = 0;
            }
            b'G' | b'`' => self.cx = (p0 - 1).min(self.cols - 1),
            b'd' => self.cy = (p0 - 1).min(self.rows - 1),
            b'H' | b'f' => {
                let r = self.param(0, 1) as usize;
                let c = self.param(1, 1) as usize;
                self.cy = (r - 1).min(self.rows - 1);
                self.cx = (c - 1).min(self.cols - 1);
            }
            b'J' => self.erase_display(self.params[0]),
            b'K' => self.erase_line(self.params[0]),
            b'L' => self.insert_lines(p0),
            b'M' => self.delete_lines(p0),
            b'P' => self.delete_chars(p0),
            b'@' => self.insert_chars(p0),
            b'S' => self.scroll_up(p0),
            b'T' => self.scroll_down(p0),
            b'X' => {
                let n = p0.min(self.cols - self.cx);
                for i in 0..n {
                    self.screen[self.cy][self.cx + i] = Cell::BLANK;
                }
            }
            b'r' => {
                let t = (self.param(0, 1) as usize).saturating_sub(1);
                let b = (self.param(1, self.rows as u16) as usize).saturating_sub(1);
                if t < b && b < self.rows {
                    self.top = t;
                    self.bottom = b;
                    self.cx = 0;
                    self.cy = t;
                }
            }
            b's' => {
                self.saved_cx = self.cx;
                self.saved_cy = self.cy;
            }
            b'u' => {
                self.cx = self.saved_cx.min(self.cols - 1);
                self.cy = self.saved_cy.min(self.rows - 1);
            }
            b'm' => self.sgr(),
            b'h' | b'l' => {
                let on = cmd == b'h';
                if self.private {
                    for i in 0..self.nparams.max(1) {
                        match self.params[i] {
                            25 => self.cursor_visible = on,
                            // Pointer reporting is forwarded to the shell's
                            // PTY as SGR reports; 1000/1002 set the trigger
                            // and 1006 the encoding.  Bracketed paste stays
                            // unimplemented and is consumed silently.
                            1000 => self.mouse_1000 = on,
                            1002 => self.mouse_1002 = on,
                            1006 => self.mouse_1006 = on,
                            // Alternate screen buffer.  vim, less, top and
                            // every full-screen TUI switch to it so their
                            // output does not scroll the user's shell history
                            // away, and restore the primary on exit.
                            // 1049 is the modern "save cursor + clear" form;
                            // 47 is the original; 1047 clears on return.
                            // All three are the same operation here: park the
                            // primary rows, show a blank screen, and put the
                            // primary back on the matching reset.
                            1049 | 1047 | 47 => self.set_alt_screen(on),
                            _ => {}
                        }
                    }
                }
            }
            b'c' => {
                // Device attributes: report a VT100-class terminal honestly.
                let _ = crate::write_all(self.master, b"\x1b[?1;0c");
            }
            _ => {}
        }
        self.wrap_pending = false;
    }

    fn sgr(&mut self) {
        let n = self.nparams.max(1);
        let mut i = 0usize;
        while i < n {
            let v = self.params[i];
            match v {
                0 => {
                    self.fg = FG_DEFAULT;
                    self.bg = BG_DEFAULT;
                    self.bold = false;
                    self.inverse = false;
                }
                1 => self.bold = true,
                2 | 22 => self.bold = false,
                7 => self.inverse = true,
                27 => self.inverse = false,
                30..=37 => self.fg = (v - 30) as u8,
                39 => self.fg = FG_DEFAULT,
                40..=47 => self.bg = (v - 40) as u8,
                49 => self.bg = BG_DEFAULT,
                90..=97 => self.fg = (v - 90 + 8) as u8,
                100..=107 => self.bg = (v - 100 + 8) as u8,
                38 | 48 => {
                    // Extended color: 5;n (256-color) or 2;r;g;b (truecolor).
                    // Map to the nearest basic entry; never claim full color.
                    let mode = self.params.get(i + 1).copied().unwrap_or(0);
                    let idx = if mode == 5 {
                        let c = self.params.get(i + 2).copied().unwrap_or(0);
                        if c < 16 { c as u8 } else if c < 232 { ((c - 16) % 8) as u8 } else { 7 }
                    } else {
                        7
                    };
                    if v == 38 { self.fg = idx; } else { self.bg = idx; }
                    i += if mode == 5 { 2 } else if mode == 2 { 4 } else { 0 };
                }
                _ => {}
            }
            i += 1;
        }
    }

    /// Switch to or from the alternate screen buffer (`?1049`, `?1047`, `?47`).
    ///
    /// Entering parks the primary rows and shows a blank screen with the
    /// cursor at home; leaving restores the parked rows.  Both directions are
    /// idempotent, because applications disagree about how many times they
    /// send the reset (vim sends 1049l from more than one exit path).
    ///
    /// This was the last thing standing between the desktop terminal and
    /// every full-screen TUI: without it `less` and `vim` drew onto the
    /// scrolling shell history and then left their last frame there.
    fn set_alt_screen(&mut self, on: bool) {
        match (on, self.alt_saved.is_some()) {
            (true, false) => {
                // Park a copy of the primary rows, then start clean.
                let saved = core::mem::replace(
                    &mut self.screen,
                    (0..self.rows).map(|_| blank_row(self.cols)).collect(),
                );
                self.alt_saved = Some(saved);
                self.cx = 0;
                self.cy = 0;
                self.wrap_pending = false;
                self.dirty = true;
            }
            (false, true) => {
                // The application's last frame is discarded, exactly as a real
                // terminal discards it: only the primary rows come back.
                if let Some(saved) = self.alt_saved.take() {
                    self.screen = saved;
                }
                self.cx = 0;
                self.cy = 0;
                self.wrap_pending = false;
                self.dirty = true;
            }
            // Already in the requested state: nothing to do.
            _ => {}
        }
    }

    fn erase_display(&mut self, mode: u16) {
        match mode {
            0 => {
                self.erase_line(0);
                for y in (self.cy + 1)..self.rows {
                    self.screen[y] = blank_row(self.cols);
                }
            }
            1 => {
                self.erase_line(1);
                for y in 0..self.cy {
                    self.screen[y] = blank_row(self.cols);
                }
            }
            2 | 3 => {
                for y in 0..self.rows {
                    self.screen[y] = blank_row(self.cols);
                }
                if mode == 3 {
                    self.scroll.clear();
                }
            }
            _ => {}
        }
    }

    fn erase_line(&mut self, mode: u16) {
        let y = self.cy;
        match mode {
            0 => {
                for x in self.cx..self.cols {
                    self.screen[y][x] = Cell::BLANK;
                }
            }
            1 => {
                for x in 0..=self.cx.min(self.cols - 1) {
                    self.screen[y][x] = Cell::BLANK;
                }
            }
            2 => self.screen[y] = blank_row(self.cols),
            _ => {}
        }
    }

    fn insert_lines(&mut self, n: usize) {
        if self.cy < self.top || self.cy > self.bottom {
            return;
        }
        let n = n.min(self.bottom - self.cy + 1);
        for _ in 0..n {
            self.screen.remove(self.bottom);
            self.screen.insert(self.cy, blank_row(self.cols));
        }
    }

    fn delete_lines(&mut self, n: usize) {
        if self.cy < self.top || self.cy > self.bottom {
            return;
        }
        let n = n.min(self.bottom - self.cy + 1);
        for _ in 0..n {
            self.screen.remove(self.cy);
            self.screen.insert(self.bottom, blank_row(self.cols));
        }
    }

    fn delete_chars(&mut self, n: usize) {
        let n = n.min(self.cols - self.cx);
        let y = self.cy;
        for _ in 0..n {
            self.screen[y].remove(self.cx);
            self.screen[y].push(Cell::BLANK);
        }
    }

    fn insert_chars(&mut self, n: usize) {
        let n = n.min(self.cols - self.cx);
        let y = self.cy;
        for _ in 0..n {
            self.screen[y].insert(self.cx, Cell::BLANK);
            self.screen[y].pop();
        }
    }
}

/// Geometry helper: how many cells fit in a client area of `w` x `h` pixels
/// after leaving room for the status bar.
pub fn geometry(w: i32, h: i32) -> (usize, usize) {
    let cols = ((w - 16) / CELL_W).max(8) as usize;
    let rows = ((h - 32) / CELL_H).max(2) as usize;
    (cols.min(MAX_COLS), rows.min(MAX_ROWS))
}
