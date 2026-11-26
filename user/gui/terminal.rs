// Terminal application: scrollback buffer, line editor with history, and a
// small shell that can list files, read them, inspect the system and run
// programs with their stdout captured through a pipe.

use crate::gfx;
use crate::sys;
use crate::theme;
use crate::util::{self, Buf};
use crate::{Dirent, PsEntry, SysInfo};

pub const COLS_MAX: usize = 200;
pub const LINES: usize = 600;

#[derive(Clone, Copy)]
pub struct Cell {
    pub ch: u8,
    pub fg: u8,
}

// ch == 0 is a blank cell, which keeps the whole buffer zero-initialised
// (and therefore in .bss instead of bloating the ELF file).
const EMPTY: Cell = Cell { ch: 0, fg: 0 };

pub const C_TEXT: u8 = 0;
pub const C_PROMPT: u8 = 1;
pub const C_OK: u8 = 2;
pub const C_ERR: u8 = 3;
pub const C_DIM: u8 = 4;
pub const C_HEAD: u8 = 5;
pub const C_WHITE: u8 = 6;

fn color_of(fg: u8) -> u32 {
    gfx::pack(match fg {
        C_PROMPT => theme::TERM_PROMPT,
        C_OK => theme::TERM_OK,
        C_ERR => theme::TERM_ERR,
        C_DIM => theme::TERM_DIM,
        C_HEAD => theme::TERM_HEAD,
        C_WHITE => 0xffffff,
        _ => theme::TERM_TEXT,
    })
}

pub enum Action {
    None,
    Close,
    Quit,
}

pub struct Term {
    cells: [[Cell; COLS_MAX]; LINES],
    cur: usize,
    col: usize,
    cols: usize,
    input: [u8; 160],
    ilen: usize,
    icur: usize,
    hist: [[u8; 160]; 32],
    hlen: [usize; 32],
    hn: usize,
    hpos: usize,
    scroll: usize,
    pub dirty: bool,
    drawn_cols: usize,
}

impl Term {
    pub const fn new() -> Self {
        Term {
            cells: [[EMPTY; COLS_MAX]; LINES],
            cur: 0,
            col: 0,
            cols: 80,
            input: [0; 160],
            ilen: 0,
            icur: 0,
            hist: [[0; 160]; 32],
            hlen: [0; 32],
            hn: 0,
            hpos: 0,
            scroll: 0,
            dirty: false,
            drawn_cols: 80,
        }
    }

    /// Wrap width in columns for the current window geometry.
    pub fn set_cols(&mut self, w: i32) {
        self.cols = self.valid_cols(w);
    }

    pub fn boot(&mut self) {
        self.write_line(b"", C_TEXT);
        self.write_line(b"  FerrumOS 0.1  -  graphical console", C_PROMPT);
        self.write_line(b"  uname: FerrumOS 0.1 x86_64", C_DIM);
        self.write_line(b"", C_TEXT);
        self.write_line(b"Type 'help' for commands.  Ctrl+Q or Esc closes this window.", C_DIM);
        self.write_line(b"", C_TEXT);
        self.prompt();
        self.dirty = true;
    }

    fn row_mut(&mut self, i: usize) -> &mut [Cell; COLS_MAX] {
        &mut self.cells[i]
    }

    pub fn prompt(&mut self) {
        let p = b"ferrum:/# ";
        for &ch in p {
            self.put_cell(ch, C_PROMPT);
        }
    }

    fn put_cell(&mut self, ch: u8, fg: u8) {
        if self.col >= COLS_MAX {
            self.newline();
        }
        let col = self.col;
        let cur = self.cur;
        self.cells[cur][col] = Cell { ch, fg };
        self.col += 1;
        if self.col >= self.cols {
            self.newline();
        }
    }

    fn newline(&mut self) {
        self.col = 0;
        self.cur += 1;
        if self.cur >= LINES {
            // scroll one line up
            self.cells.copy_within(1.., 0);
            self.cells[LINES - 1] = [EMPTY; COLS_MAX];
            self.cur = LINES - 1;
        }
    }

    pub fn write_bytes(&mut self, s: &[u8], fg: u8) {
        for &b in s {
            match b {
                b'\n' => self.newline(),
                b'\r' => self.col = 0,
                b'\t' => {
                    let next = (self.col + 4) & !3;
                    while self.col < next {
                        self.put_cell(b' ', fg);
                    }
                }
                0x20..=0x7e => self.put_cell(b, fg),
                _ => {
                    if b >= 0x80 {
                        self.put_cell(b'.', fg);
                    }
                }
            }
        }
        self.dirty = true;
    }

    pub fn write_str(&mut self, s: &str, fg: u8) {
        self.write_bytes(s.as_bytes(), fg);
    }

    pub fn write_line(&mut self, s: &[u8], fg: u8) {
        self.write_bytes(s, fg);
        self.newline();
    }

    pub fn line_fmt(&mut self, fg: u8, args: core::fmt::Arguments) {
        let mut b = Buf::<512>::new();
        let _ = core::fmt::Write::write_fmt(&mut b, args);
        self.write_bytes(b.as_bytes(), fg);
        self.newline();
    }

    fn valid_cols(&mut self, w: i32) -> usize {
        let cols = ((w - 24 - 12) / 8).max(20) as usize;
        cols.min(COLS_MAX)
    }

    // -----------------------------------------------------------------------
    // editing
    // -----------------------------------------------------------------------

    pub fn key(&mut self, code: u8) -> Action {
        match code {
            // Enter arrives as '\n' from the kernel keymap (and '\r' from
            // some paths); both submit the line.
            0x0d | 0x0a => return self.submit(),
            0x08 => {
                if self.icur > 0 {
                    self.input.copy_within(self.icur..self.ilen, self.icur - 1);
                    self.ilen -= 1;
                    self.icur -= 1;
                    self.dirty = true;
                }
            }
            0x1b => return Action::Close,
            0x82 => {
                if self.icur > 0 {
                    self.icur -= 1;
                    self.dirty = true;
                }
            }
            0x83 => {
                if self.icur < self.ilen {
                    self.icur += 1;
                    self.dirty = true;
                }
            }
            0x80 => self.history(-1),
            0x81 => self.history(1),
            0x20..=0x7e => {
                if self.ilen < self.input.len() {
                    self.input.copy_within(self.icur..self.ilen, self.icur + 1);
                    self.input[self.icur] = code;
                    self.ilen += 1;
                    self.icur += 1;
                    self.dirty = true;
                }
            }
            _ => {}
        }
        Action::None
    }

    fn history(&mut self, dir: i32) {
        if self.hn == 0 {
            return;
        }
        if dir < 0 {
            if self.hpos > 0 {
                self.hpos -= 1;
            } else {
                self.hpos = 0;
            }
        } else {
            if self.hpos + 1 >= self.hn {
                self.hpos = self.hn;
                self.ilen = 0;
                self.icur = 0;
                self.dirty = true;
                return;
            }
            self.hpos += 1;
        }
        if self.hpos < self.hn {
            let n = self.hlen[self.hpos];
            self.input[..n].copy_from_slice(&self.hist[self.hpos][..n]);
            self.ilen = n;
            self.icur = n;
            self.dirty = true;
        }
    }

    fn remember(&mut self, line: &[u8]) {
        if line.is_empty() {
            return;
        }
        let n = line.len().min(160);
        if self.hn > 0 && self.hlen[self.hn - 1] == n && self.hist[self.hn - 1][..n] == line[..n] {
            return;
        }
        let slot = if self.hn < 32 {
            self.hn
        } else {
            self.hist.copy_within(1.., 0);
            self.hlen.copy_within(1.., 0);
            31
        };
        self.hist[slot][..n].copy_from_slice(&line[..n]);
        self.hlen[slot] = n;
        if self.hn < 32 {
            self.hn += 1;
        }
        self.hpos = self.hn;
    }

    fn submit(&mut self) -> Action {
        // Copy exactly the typed bytes: a fixed array would leave NUL padding
        // that the command splitter would treat as part of the argument.
        let mut buf = [0u8; 160];
        let n = self.ilen;
        buf[..n].copy_from_slice(&self.input[..n]);
        let line = &buf[..n];
        self.write_bytes(line, C_WHITE);
        self.newline();
        self.remember(line);
        self.scroll = 0;
        let action = self.exec(line);
        if !matches!(action, Action::Close | Action::Quit) {
            self.prompt();
        }
        self.ilen = 0;
        self.icur = 0;
        self.hpos = self.hn;
        self.dirty = true;
        action
    }

    // -----------------------------------------------------------------------
    // commands
    // -----------------------------------------------------------------------

    fn exec(&mut self, line: &[u8]) -> Action {
        let (cmd, rest) = util::split_cmd(line);
        if cmd.is_empty() {
            return Action::None;
        }
        if util::eq_ci(cmd, b"help") {
            self.write_line(b"Commands", C_HEAD);
            self.write_line(b"  help              this text", C_TEXT);
            self.write_line(b"  ls [path]         list a directory (default /)", C_TEXT);
            self.write_line(b"  cat <file>        print a text file", C_TEXT);
            self.write_line(b"  mv <src> <dst>    rename/move a file or directory", C_TEXT);
            self.write_line(b"  rm <path>         remove a file or empty directory", C_TEXT);
            self.write_line(b"  mkdir <path>      create a directory", C_TEXT);
            self.write_line(b"  touch <path>      create an empty file", C_TEXT);
            self.write_line(b"  copy <text>       put text on the system clipboard", C_TEXT);
            self.write_line(b"  paste             print the system clipboard", C_TEXT);
            self.write_line(b"  run <program>     run an ELF, capture its output", C_TEXT);
            self.write_line(b"  mem               memory + framebuffer stats", C_TEXT);
            self.write_line(b"  ps                process table", C_TEXT);
            self.write_line(b"  uptime            time since boot", C_TEXT);
            self.write_line(b"  date              RTC wall clock", C_TEXT);
            self.write_line(b"  clear             clear the scrollback", C_TEXT);
            self.write_line(b"  about             about FerrumOS", C_TEXT);
            self.write_line(b"  dump              mirror scrollback to the serial console", C_DIM);
            self.write_line(b"  exit              close this terminal", C_TEXT);
        } else if util::eq_ci(cmd, b"ls") || util::eq_ci(cmd, b"dir") {
            self.cmd_ls(rest);
        } else if util::eq_ci(cmd, b"cat") || util::eq_ci(cmd, b"type") {
            self.cmd_cat(rest);
        } else if util::eq_ci(cmd, b"mv") || util::eq_ci(cmd, b"rename") {
            self.cmd_mv(rest);
        } else if util::eq_ci(cmd, b"rm") || util::eq_ci(cmd, b"unlink") {
            self.cmd_rm(rest);
        } else if util::eq_ci(cmd, b"mkdir") {
            self.cmd_mkdir(rest);
        } else if util::eq_ci(cmd, b"touch") {
            self.cmd_touch(rest);
        } else if util::eq_ci(cmd, b"copy") {
            let n = crate::clipboard_set(rest);
            if n >= 0 {
                self.line_fmt(C_OK, format_args!("copy: {} bytes", n));
            } else {
                self.write_line(b"copy: text too large (max 4096)", C_ERR);
            }
        } else if util::eq_ci(cmd, b"paste") {
            let mut b = [0u8; 512];
            let n = crate::clipboard_get(&mut b);
            if n < 0 {
                self.write_line(b"paste: clipboard unavailable", C_ERR);
            } else {
                let n = n as usize;
                for byte in b[..n].iter_mut() {
                    if *byte < 0x20 && *byte != b'\n' && *byte != b'\t' {
                        *byte = b'.';
                    }
                }
                self.write_bytes(&b[..n], C_TEXT);
                self.newline();
            }
        } else if util::eq_ci(cmd, b"run") || util::eq_ci(cmd, b"exec") {
            self.cmd_run(rest);
        } else if util::eq_ci(cmd, b"mem") || util::eq_ci(cmd, b"free") {
            self.cmd_mem();
        } else if util::eq_ci(cmd, b"ps") || util::eq_ci(cmd, b"top") {
            self.cmd_ps();
        } else if util::eq_ci(cmd, b"uptime") {
            let up = util::uptime_str(crate::uptime());
            self.line_fmt(C_TEXT, format_args!("up {}", up.as_str()));
        } else if util::eq_ci(cmd, b"date") {
            let mut b = [0u8; 64];
            let n = crate::time(&mut b);
            if n > 0 {
                let n = n as usize;
                let s = util::trim(&b[..n]);
                self.write_line(s, C_TEXT);
            } else {
                self.write_line(b"date: RTC unavailable", C_ERR);
            }
        } else if util::eq_ci(cmd, b"clear") || util::eq_ci(cmd, b"cls") {
            for row in self.cells.iter_mut() {
                *row = [EMPTY; COLS_MAX];
            }
            self.cur = 0;
            self.col = 0;
            self.scroll = 0;
        } else if util::eq_ci(cmd, b"about") {
            self.write_line(b"FerrumOS 0.1 - a from-scratch x86_64 monolithic Rust OS", C_HEAD);
            self.write_line(b"kernel: Rust, no libc    userland: freestanding ELF, int 0x80", C_TEXT);
            self.write_line(b"this desktop: user space, software rendered, no allocator", C_TEXT);
        } else if util::eq_ci(cmd, b"dump") {
            self.dump();
            self.write_line(b"scrollback mirrored to the serial console", C_DIM);
        } else if util::eq_ci(cmd, b"exit") || util::eq_ci(cmd, b"quit") {
            return Action::Close;
        } else if util::eq_ci(cmd, b"echo") {
            self.write_line(rest, C_TEXT);
        } else if util::eq_ci(cmd, b"gui") || util::eq_ci(cmd, b"desktop") {
            self.write_line(b"already in the graphical desktop", C_DIM);
        } else {
            self.write_line(b"unknown command (try 'help')", C_ERR);
        }
        Action::None
    }

    fn cmd_ls(&mut self, rest: &[u8]) {
        let mut path = [0u8; 512];
        let plen = util::normalize_path(rest, &mut path);
        let mut entries = [Dirent::zeroed(); 48];
        let n = crate::readdir(&path[..plen], &mut entries);
        if n < 0 {
            self.line_fmt(C_ERR, format_args!("ls: cannot list {}", core::str::from_utf8(&path[..plen]).unwrap_or("?")));
            return;
        }
        let n = n as usize;
        self.line_fmt(C_HEAD, format_args!("{}  ({} entries)", core::str::from_utf8(&path[..plen]).unwrap_or("/"), n));
        for e in entries.iter().take(n) {
            let name = e.name_bytes();
            let mut line = Buf::<320>::new();
            if e.is_dir() {
                line.push_str("  d  ");
                line.push_bytes(name);
                line.push(b'/');
                self.write_line(line.as_bytes(), C_HEAD);
            } else {
                line.push_str("  -  ");
                line.push_bytes(name);
                let mut pad = name.len();
                while pad < 24 {
                    line.push(b' ');
                    pad += 1;
                }
                let sz = util::size_str(e.size as u64);
                line.push_str(sz.as_str());
                self.write_line(line.as_bytes(), C_TEXT);
            }
        }
    }

    fn cmd_cat(&mut self, rest: &[u8]) {
        let mut path = [0u8; 512];
        let plen = util::normalize_path(rest, &mut path);
        if plen == 1 {
            self.write_line(b"usage: cat <file>", C_DIM);
            return;
        }
        let fd = sys::open(&path[..plen], 0);
        if fd < 0 {
            self.line_fmt(C_ERR, format_args!("cat: {}: not found", core::str::from_utf8(&path[..plen]).unwrap_or("?")));
            return;
        }
        let fd = fd as usize;
        let mut buf = [0u8; 512];
        loop {
            let n = crate::read(fd, &mut buf);
            if n < 0 {
                self.write_line(b"cat: read error", C_ERR);
                break;
            }
            if n == 0 {
                break;
            }
            self.write_bytes(&buf[..n as usize], C_TEXT);
        }
        self.newline();
        crate::close(fd);
    }

    fn cmd_mv(&mut self, rest: &[u8]) {
        let (src, dst) = util::split_cmd(rest);
        if src.is_empty() || dst.is_empty() {
            self.write_line(b"usage: mv <src> <dst>", C_DIM);
            return;
        }
        let mut sp = [0u8; 512];
        let mut dp = [0u8; 512];
        let sn = util::normalize_path(src, &mut sp);
        let dn = util::normalize_path(dst, &mut dp);
        let r = crate::rename(&sp[..sn], &dp[..dn]);
        if r == 0 {
            self.line_fmt(
                C_OK,
                format_args!(
                    "mv: {} -> {}",
                    core::str::from_utf8(&sp[..sn]).unwrap_or("?"),
                    core::str::from_utf8(&dp[..dn]).unwrap_or("?")
                ),
            );
        } else {
            self.line_fmt(C_ERR, format_args!("mv: failed ({})", r));
        }
    }

    fn cmd_rm(&mut self, rest: &[u8]) {
        let mut p = [0u8; 512];
        let n = util::normalize_path(rest, &mut p);
        if n <= 1 {
            self.write_line(b"usage: rm <path>", C_DIM);
            return;
        }
        let r = crate::unlink(&p[..n]);
        if r == 0 {
            self.line_fmt(
                C_OK,
                format_args!("rm: {}", core::str::from_utf8(&p[..n]).unwrap_or("?")),
            );
        } else {
            self.line_fmt(C_ERR, format_args!("rm: failed ({})", r));
        }
    }

    fn cmd_mkdir(&mut self, rest: &[u8]) {
        let mut p = [0u8; 512];
        let n = util::normalize_path(rest, &mut p);
        if n <= 1 {
            self.write_line(b"usage: mkdir <path>", C_DIM);
            return;
        }
        let r = crate::mkdir(&p[..n]);
        if r == 0 {
            self.line_fmt(
                C_OK,
                format_args!("mkdir: {}", core::str::from_utf8(&p[..n]).unwrap_or("?")),
            );
        } else {
            self.line_fmt(C_ERR, format_args!("mkdir: failed ({})", r));
        }
    }

    fn cmd_touch(&mut self, rest: &[u8]) {
        let mut p = [0u8; 512];
        let n = util::normalize_path(rest, &mut p);
        if n <= 1 {
            self.write_line(b"usage: touch <path>", C_DIM);
            return;
        }
        let r = crate::write_file(&p[..n], b"");
        if r >= 0 {
            self.line_fmt(
                C_OK,
                format_args!("touch: {}", core::str::from_utf8(&p[..n]).unwrap_or("?")),
            );
        } else {
            self.line_fmt(C_ERR, format_args!("touch: failed ({})", r));
        }
    }

    fn cmd_run(&mut self, rest: &[u8]) {
        let mut path = [0u8; 512];
        let plen = util::normalize_path(rest, &mut path);
        if plen == 1 {
            self.write_line(b"usage: run /bin/hello", C_DIM);
            return;
        }
        let mut fds = [0i32; 2];
        if crate::pipe(&mut fds) < 0 {
            self.write_line(b"run: cannot create pipe", C_ERR);
            return;
        }
        let pid = crate::spawn(&path[..plen], fds[1] as isize);
        crate::close(fds[1] as usize);
        if pid < 0 {
            crate::close(fds[0] as usize);
            self.line_fmt(C_ERR, format_args!("run: {}: cannot execute", core::str::from_utf8(&path[..plen]).unwrap_or("?")));
            return;
        }
        let mut label = Buf::<160>::new();
        label.push_str("$ ");
        label.push_bytes(&path[..plen]);
        self.write_line(label.as_bytes(), C_DIM);
        let mut buf = [0u8; 512];
        loop {
            let n = crate::read(fds[0] as usize, &mut buf);
            if n < 0 {
                break;
            }
            if n == 0 {
                break;
            }
            self.write_bytes(&buf[..n as usize], C_TEXT);
        }
        crate::close(fds[0] as usize);
        if self.col != 0 {
            self.newline();
        }
        let code = crate::wait(pid as u32);
        self.line_fmt(C_OK, format_args!("[exit {}]", code));
    }

    fn cmd_mem(&mut self) {
        let mut si = SysInfo::zeroed();
        if crate::info(&mut si) < 0 {
            self.write_line(b"mem: sysinfo failed", C_ERR);
            return;
        }
        let used = util::size_str(si.used_mem);
        let total = util::size_str(si.total_mem);
        let free = util::size_str(si.free_mem);
        self.line_fmt(C_HEAD, format_args!("memory  {} / {} used   {} free", used.as_str(), total.as_str(), free.as_str()));
        self.line_fmt(C_TEXT, format_args!("fb      {}x{}x{} pitch={} gui={}", si.fb_width, si.fb_height, si.fb_bpp, si.fb_pitch, si.gui));
        let tsc = si.tsc_hz as f64 / 1e9;
        self.line_fmt(C_TEXT, format_args!("cpu     {} cores @ {:.3} GHz TSC   {} tasks", si.cpu_count, tsc, si.tasks));
        let up = util::uptime_str(si.uptime_ms);
        self.line_fmt(C_TEXT, format_args!("uptime  {}", up.as_str()));
    }

    fn cmd_ps(&mut self) {
        let mut ps = [PsEntry::zeroed(); 40];
        let n = crate::ps(&mut ps);
        if n < 0 {
            self.write_line(b"ps: failed", C_ERR);
            return;
        }
        self.write_line(b"  PID  PPID  STATE    CPU   NAME", C_HEAD);
        for p in ps.iter().take(n as usize) {
            let state = match p.state {
                1 => "ready",
                2 => "run",
                3 => "block",
                4 => "sleep",
                5 => "zombie",
                _ => "?",
            };
            let mut line = Buf::<320>::new();
            line.push_str("  ");
            line.u64_pad(p.pid as u64, 3);
            line.push_str("  ");
            line.u64_pad(p.ppid as u64, 4);
            line.push_str("  ");
            line.push_str(state);
            let mut pad = state.len();
            while pad < 8 {
                line.push(b' ');
                pad += 1;
            }
            line.u64(p.cpu_ticks);
            line.push_str("   ");
            line.push_bytes(p.name_bytes());
            self.write_line(line.as_bytes(), C_TEXT);
        }
    }

    fn dump(&mut self) {
        let mut row = [0u8; COLS_MAX];
        let last = if self.col > 0 { self.cur + 1 } else { self.cur };
        for i in 0..last.min(LINES) {
            let mut n = COLS_MAX;
            while n > 0 && self.cells[i][n - 1].ch == 0 {
                n -= 1;
            }
            for j in 0..n {
                row[j] = self.cells[i][j].ch;
            }
            crate::write_all(1, &row[..n]);
            crate::write_all(1, b"\n");
        }
        crate::write_all(1, b"[gui] scrollback mirrored\n");
    }

    // -----------------------------------------------------------------------
    // drawing
    // -----------------------------------------------------------------------

    pub fn draw(&mut self, x: i32, y: i32, w: i32, h: i32, focused: bool, blink: bool) {
        self.cols = self.valid_cols(w);
        let rows = ((h - 24) / 16).max(1) as usize;
        let lh = 16;
        let px = x + 10;
        let py = y + 10;

        gfx::fill_rect(x, y, w, h, gfx::pack(theme::TERM_BG));

        let total = self.cur + 1;
        let max_scroll = total.saturating_sub(1);
        if self.scroll > max_scroll {
            self.scroll = max_scroll;
        }
        let end = total.saturating_sub(self.scroll);
        let start = end.saturating_sub(rows);

        for (vis, idx) in (start..end).enumerate() {
            let cy = py + vis as i32 * lh;
            let row = &self.cells[idx];
            // find the used width for this row
            let mut n = COLS_MAX;
            while n > 0 && row[n - 1].ch == 0 && row[n - 1].fg == 0 {
                n -= 1;
            }
            let mut run_start = 0usize;
            let mut run_fg = row[0].fg;
            let mut cx = px;
            for i in 0..n {
                if row[i].fg != run_fg {
                    let s: [u8; 1] = [0];
                    let _ = s;
                    for k in run_start..i {
                        gfx::glyph(cx, cy, row[k].ch, color_of(run_fg), 1);
                        cx += 8;
                    }
                    run_start = i;
                    run_fg = row[i].fg;
                }
            }
            for k in run_start..n {
                gfx::glyph(cx, cy, row[k].ch, color_of(run_fg), 1);
                cx += 8;
            }
        }

        // prompt + input (only when scrolled to the bottom)
        if self.scroll == 0 && self.cur >= start {
            let idx = self.cur;
            let cy = py + (idx - start) as i32 * lh;
            let row = &self.cells[idx];
            let mut n = 0usize;
            while n < COLS_MAX && !(row[n].ch == 0 && row[n].fg == 0) {
                n += 1;
            }
            let mut cx = px;
            for k in 0..n {
                gfx::glyph(cx, cy, row[k].ch, color_of(row[k].fg), 1);
                cx += 8;
            }
            // typed input
            for k in 0..self.ilen {
                gfx::glyph(cx, cy, self.input[k], color_of(C_WHITE), 1);
                cx += 8;
            }
            if focused && blink {
                let caret_x = px + (n + self.icur) as i32 * 8;
                gfx::fill_rect(caret_x, cy, 8, 15, gfx::pack(theme::CARET));
                if self.icur < self.ilen {
                    gfx::glyph(caret_x, cy, self.input[self.icur], gfx::pack(theme::TERM_BG), 1);
                }
            } else if focused {
                let caret_x = px + (n + self.icur) as i32 * 8;
                gfx::vline(caret_x, cy, 15, gfx::pack(theme::CARET));
            }
        }

        // scrollbar / scroll arrows
        let bar_x = x + w - 14;
        let up = py;
        let down = y + h - 22;
        let up_c = if self.scroll < max_scroll { theme::INK_MUTED } else { theme::INK_DIM };
        let dn_c = if self.scroll > 0 { theme::INK_MUTED } else { theme::INK_DIM };
        gfx::triangle_up(bar_x + 4, up, 5, gfx::pack(up_c));
        gfx::triangle_down(bar_x + 4, down, 5, gfx::pack(dn_c));
        if max_scroll > 0 {
            let track_y = py + 22;
            let track_h = down - track_y - 4;
            gfx::fill_rect(bar_x + 3, track_y, 4, track_h, gfx::pack(0x1c2230));
            let frac = ((total - self.scroll) as i64 * 1000 / total as i64) as i32;
            let th = (track_h * rows as i32 / total.max(1) as i32).max(18).min(track_h);
            let ty = track_y + (track_h - th) * frac / 1000;
            gfx::fill_round(bar_x + 3, ty, 4, th, 2, gfx::pack(theme::ACCENT_LO));
        }
    }

    /// Click inside the content area; returns true when redraw is needed.
    pub fn click(&mut self, lx: i32, ly: i32, w: i32, h: i32) -> bool {
        let bar_x = w - 14;
        if lx >= bar_x {
            let total = self.cur + 1;
            let rows = ((h - 24) / 16).max(1) as usize;
            if ly < 24 {
                self.scroll = (self.scroll + 1).min(total.saturating_sub(1));
            } else if ly > h - 26 {
                self.scroll = self.scroll.saturating_sub(1);
            } else {
                // page by the position in the track
                let track_y = 22;
                let track_h = (h - 48).max(1);
                let rel = (ly - track_y).clamp(0, track_h);
                let total = total.max(1);
                let frac = (rel * 1000 / track_h) as usize;
                self.scroll = (total - 1).saturating_sub((total - 1) * frac / 1000);
                let _ = rows;
            }
            self.dirty = true;
            return true;
        }
        false
    }
}

