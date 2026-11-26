// sh: FerrumOS native POSIX shell core (M1).
//
// No libc, no Linux ABI: every syscall below enters through `int 0x80` and the
// native syscall table (Task.abi == 0).  The shell is a real parser/expander/
// executor, not a wrapper around bash/dash.  See docs/SHELL.md for the honest
// compatibility matrix and the blocked interactive/job-control/plugin phases.
#![no_std]
#![no_main]

extern crate alloc;

include!("../userlib.rs");

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use alloc::{format, vec};
use core::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicBool, Ordering};

/// Set by the interactive SIGINT handler (which runs in signal context) and
/// consumed by the line reader / prompt loop.  The handler does nothing else:
/// native signal handlers must not allocate or print.
static SIGINT_FLAG: AtomicBool = AtomicBool::new(false);

extern "C" fn sh_sigint_handler(_sig: i32) {
    SIGINT_FLAG.store(true, Ordering::Relaxed);
}

fn take_sigint() -> bool {
    SIGINT_FLAG.swap(false, Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// syscall surface (int 0x80, native table only)
// ---------------------------------------------------------------------------

const NR_READ: usize = 2;
const NR_OPEN: usize = 8;
const NR_CLOSE: usize = 9;
const NR_WAIT: usize = 14;
const NR_READDIR: usize = 16;
const NR_STAT: usize = 17;
const NR_MMAP: usize = 23;
const NR_PIPE: usize = 25;
const NR_UNLINK: usize = 30;
const NR_DUP2: usize = 54;
const NR_SPAWN_EX: usize = 55;

const O_RDWR_BITS: usize = O_RDWR;

/// Maximum editable line length, in bytes.  Longer input is ignored (with a
/// bell) rather than growing without bound.
const LINE_MAX: usize = 4096;

/// Default interactive prompt.  It starts with `ferrum:` so the serial test
/// harness prompt regex keeps matching; the expanded form is
/// `ferrum:<user>@<host>:<cwd><#|$> `.
const DEFAULT_PS1: &str = "ferrum:\\u@\\h:\\w\\$ ";

/// Upper bound on the history file contents produced by one rewrite.  The
/// line limit comes from HISTFILESIZE/HISTSIZE; this caps the byte size even
/// when both variables are large.
const HIST_BYTES_MAX: usize = 256 * 1024;

/// Hard ceiling for HISTSIZE/HISTFILESIZE, matching the previous in-memory
/// history cap.
const HIST_LINES_MAX: usize = 10000;

#[inline(always)]
unsafe fn sc1(nr: usize, a: usize) -> isize {
    let ret: usize;
    asm!("int 0x80", inlateout("rax") nr => ret, in("rdi") a, options(nostack));
    ret as isize
}
#[inline(always)]
unsafe fn sc2(nr: usize, a: usize, b: usize) -> isize {
    let ret: usize;
    asm!("int 0x80", inlateout("rax") nr => ret, in("rdi") a, in("rsi") b, options(nostack));
    ret as isize
}
#[inline(always)]
unsafe fn sc3(nr: usize, a: usize, b: usize, c: usize) -> isize {
    let ret: usize;
    asm!("int 0x80", inlateout("rax") nr => ret, in("rdi") a, in("rsi") b, in("rdx") c, options(nostack));
    ret as isize
}
#[inline(always)]
unsafe fn sc4(nr: usize, a: usize, b: usize, c: usize, d: usize) -> isize {
    let ret: usize;
    asm!("int 0x80", inlateout("rax") nr => ret, in("rdi") a, in("rsi") b, in("rdx") c, in("r10") d, options(nostack));
    ret as isize
}

fn write_str(fd: usize, s: &str) {
    write_all(fd, s.as_bytes());
}

fn raw_read(fd: usize, buf: &mut [u8]) -> isize {
    unsafe { sc3(NR_READ, fd, buf.as_mut_ptr() as usize, buf.len()) }
}

fn sys_open(path: &str, flags: usize) -> isize {
    unsafe { sc3(NR_OPEN, path.as_ptr() as usize, path.len(), flags) }
}

fn sys_close(fd: i32) -> isize {
    if fd < 0 {
        return -4;
    }
    unsafe { sc1(NR_CLOSE, fd as usize) }
}

fn sys_dup2(old: i32, new: i32) -> isize {
    if old < 0 || new < 0 {
        return -4;
    }
    unsafe { sc2(NR_DUP2, old as usize, new as usize) }
}

fn sys_unlink(path: &str) -> isize {
    unsafe { sc2(NR_UNLINK, path.as_ptr() as usize, path.len()) }
}

/// Tell the kernel where the shell is.  `Shell::cwd` stays the authoritative
/// logical path (it is what `$PWD`, prompt expansion and `CDPATH` use), but the
/// kernel needs its own record so children spawned from here and relative
/// operands they receive resolve against the same directory.
///
/// A failure is not fatal: the shell keeps working with its logical cwd and
/// the exported `PWD`, exactly as it did before the kernel had a cwd.  The
/// bool lets `cd` distinguish a real kernel refusal (a directory the shell
/// could stat but the kernel rejected) from the normal case.
fn sys_chdir(path: &str) -> bool {
    chdir(path.as_bytes()) == 0
}

/// Read the kernel cwd into `out`; returns 0 on success, negative on error.
fn sys_getcwd(out: &mut [u8]) -> isize {
    getcwd(out)
}

fn sys_pipe(fds: &mut [i32; 2]) -> isize {
    unsafe { sc1(NR_PIPE, fds.as_mut_ptr() as usize) }
}

fn sys_wait(pid: u32) -> isize {
    unsafe { sc1(NR_WAIT, pid as usize) }
}

/// Must match the kernel/userlib `Dirent` v2 layout exactly: `char name[256]`,
/// a kind byte, a version byte, two pad bytes, a `u32` VFS node index, then a
/// `u64` size (272 bytes total).  v1 was 80 bytes with a 64-byte name; the
/// stride is part of the wire contract, so this private copy is what keeps a
/// glob expansion from mis-parsing every entry after the first.
#[repr(C)]
struct DirEnt {
    name: [u8; 256],
    kind: u8,
    version: u8,
    _pad: [u8; 2],
    node: u32,
    size: u64,
}

/// `SYS_READDIR` `max` flag: ask for 272-byte v2 records.  The included
/// `userlib` already defines `READDIR_V2`; `sys_readdir` below uses it.

impl DirEnt {
    const fn zeroed() -> Self {
        DirEnt {
            name: [0; 256],
            kind: 0,
            version: 0,
            _pad: [0; 2],
            node: 0,
            size: 0,
        }
    }
    fn name(&self) -> &[u8] {
        let n = self.name.iter().position(|&b| b == 0).unwrap_or(256);
        &self.name[..n]
    }
}

fn sys_stat(path: &str) -> Option<FsStat> {
    let mut st = FsStat {
        size: 0,
        kind: 2,
        _pad: 0,
    };
    let r = unsafe {
        sc3(
            NR_STAT,
            path.as_ptr() as usize,
            path.len(),
            &mut st as *mut FsStat as usize,
        )
    };
    if r == 0 {
        Some(st)
    } else {
        None
    }
}

fn sys_readdir(path: &str, out: &mut [DirEnt]) -> isize {
    unsafe {
        sc4(
            NR_READDIR,
            path.as_ptr() as usize,
            path.len(),
            out.as_mut_ptr() as usize,
            out.len() | READDIR_V2,
        )
    }
}

fn read_file(path: &str) -> Result<Vec<u8>, &'static str> {
    let fd = sys_open(path, 0);
    if fd < 0 {
        return Err("cannot open");
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = raw_read(fd as usize, &mut buf);
        if n < 0 {
            sys_close(fd as i32);
            return Err("read error");
        }
        if n == 0 {
            break;
        }
        if out.len() + n as usize > 1024 * 1024 {
            sys_close(fd as i32);
            return Err("file too large");
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    sys_close(fd as i32);
    Ok(out)
}

// ---------------------------------------------------------------------------
// bump allocator over SYS_MMAP chunks.  A shell process is short-lived and the
// M1 evaluator favours clarity over reuse; deallocation is a no-op and the
// process exits to release every mapping.
// ---------------------------------------------------------------------------

struct Bump;

static mut HEAP_CUR: usize = 0;
static mut HEAP_END: usize = 0;

unsafe impl GlobalAlloc for Bump {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let align = layout.align().max(8);
        let mut p = (HEAP_CUR + align - 1) & !(align - 1);
        if p.checked_add(layout.size()).map_or(true, |e| e > HEAP_END) {
            let need = layout.size().max(1024 * 1024) + align + 4096;
            let len = (need + 4095) & !4095;
            let r = sc2(NR_MMAP, len, 1);
            if r <= 0 {
                return core::ptr::null_mut();
            }
            let base = r as usize;
            HEAP_CUR = base;
            HEAP_END = base + len;
            p = (HEAP_CUR + align - 1) & !(align - 1);
        }
        HEAP_CUR = p + layout.size();
        p as *mut u8
    }
    unsafe fn dealloc(&self, _p: *mut u8, _l: Layout) {}
    unsafe fn realloc(&self, p: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let np = self.alloc(Layout::from_size_align_unchecked(new_size, layout.align()));
        if !np.is_null() {
            core::ptr::copy_nonoverlapping(p, np, layout.size().min(new_size));
        }
        np
    }
}

#[global_allocator]
static ALLOC: Bump = Bump;

// ---------------------------------------------------------------------------
// lexer
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum QMode {
    Unquoted,
    Single,
    Double,
    Escaped,
}

#[derive(Clone, Debug)]
struct Part {
    text: String,
    mode: QMode,
}

#[derive(Clone, Debug, Default)]
struct Word {
    parts: Vec<Part>,
    present: bool,
}

impl Word {
    fn new() -> Self {
        Word {
            parts: Vec::new(),
            present: false,
        }
    }
    fn push(&mut self, text: &str, mode: QMode) {
        self.present = true;
        if text.is_empty() {
            return;
        }
        if let Some(last) = self.parts.last_mut() {
            if last.mode == mode {
                last.text.push_str(text);
                return;
            }
        }
        self.parts.push(Part {
            text: text.to_string(),
            mode,
        });
    }
    fn plain(&self) -> Option<&str> {
        if self.parts.len() > 1 {
            return None;
        }
        if self.parts.is_empty() {
            return if self.present { Some("") } else { None };
        }
        let p = &self.parts[0];
        if p.mode == QMode::Unquoted || p.mode == QMode::Single || p.mode == QMode::Double {
            Some(&p.text)
        } else {
            None
        }
    }
    fn is_reserved(&self, name: &str) -> bool {
        match self.parts.first() {
            Some(p) => p.mode == QMode::Unquoted && self.parts.len() == 1 && p.text == name,
            None => false,
        }
    }
    fn empty(&self) -> bool {
        !self.present
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Op {
    Semi,
    Amp,
    AndIf,
    OrIf,
    Pipe,
    LParen,
    RParen,
    DSemi,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RedirKind {
    Read,
    Write,
    Append,
    DupIn,
    DupOut,
}

#[derive(Clone, Debug)]
enum Tok {
    Word(Word),
    Op(Op),
    Redir {
        fd: i32,
        kind: RedirKind,
    },
    HereDoc {
        fd: i32,
        delim: String,
        strip_tabs: bool,
        expand: bool,
        body: String,
    },
    Newline,
    Eof,
}

struct Lexer<'a> {
    src: &'a [u8],
    pos: usize,
    toks: Vec<Tok>,
    pending_heredocs: Vec<(usize, bool)>,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a [u8]) -> Self {
        Lexer {
            src,
            pos: 0,
            toks: Vec::new(),
            pending_heredocs: Vec::new(),
        }
    }

    fn peek(&self) -> u8 {
        *self.src.get(self.pos).unwrap_or(&0)
    }
    fn peek_at(&self, n: usize) -> u8 {
        *self.src.get(self.pos + n).unwrap_or(&0)
    }
    fn bump(&mut self) -> u8 {
        let c = self.peek();
        if self.pos < self.src.len() {
            self.pos += 1;
        }
        c
    }
    fn at_end(&self) -> bool {
        self.pos >= self.src.len()
    }

    fn run(mut self) -> Result<Vec<Tok>, String> {
        while !self.at_end() {
            let c = self.peek();
            if c == b' ' || c == b'\t' || c == b'\r' {
                self.bump();
                continue;
            }
            if c == b'\\' && self.peek_at(1) == b'\n' {
                self.pos += 2;
                continue;
            }
            if c == b'\n' {
                self.bump();
                self.toks.push(Tok::Newline);
                self.read_heredocs()?;
                continue;
            }
            if c == b'#' {
                while !self.at_end() && self.peek() != b'\n' {
                    self.bump();
                }
                continue;
            }
            if c == b';' {
                self.bump();
                if self.peek() == b';' {
                    self.bump();
                    self.toks.push(Tok::Op(Op::DSemi));
                } else {
                    self.toks.push(Tok::Op(Op::Semi));
                }
                continue;
            }
            if c == b'&' {
                self.bump();
                if self.peek() == b'&' {
                    self.bump();
                    self.toks.push(Tok::Op(Op::AndIf));
                } else {
                    self.toks.push(Tok::Op(Op::Amp));
                }
                continue;
            }
            if c == b'|' {
                self.bump();
                if self.peek() == b'|' {
                    self.bump();
                    self.toks.push(Tok::Op(Op::OrIf));
                } else {
                    self.toks.push(Tok::Op(Op::Pipe));
                }
                continue;
            }
            if c == b'(' {
                self.bump();
                self.toks.push(Tok::Op(Op::LParen));
                continue;
            }
            if c == b')' {
                self.bump();
                self.toks.push(Tok::Op(Op::RParen));
                continue;
            }
            if c.is_ascii_digit() {
                let mut j = self.pos;
                while j < self.src.len() && self.src[j].is_ascii_digit() {
                    j += 1;
                }
                if j < self.src.len() && (self.src[j] == b'<' || self.src[j] == b'>') {
                    let mut fd: i64 = 0;
                    for &d in &self.src[self.pos..j] {
                        fd = fd * 10 + (d - b'0') as i64;
                        if fd > 1_000_000 {
                            return Err("bad file descriptor".into());
                        }
                    }
                    self.pos = j;
                    let kind = self.read_redir_op()?;
                    self.push_redir(fd as i32, kind)?;
                    continue;
                }
            }
            if c == b'<' || c == b'>' {
                let kind = self.read_redir_op()?;
                let fd = match kind {
                    RedirKind::Read | RedirKind::DupIn => 0,
                    _ => 1,
                };
                self.push_redir(fd, kind)?;
                continue;
            }
            let w = self.read_word()?;
            self.toks.push(Tok::Word(w));
        }
        self.toks.push(Tok::Eof);
        Ok(self.toks)
    }

    fn read_redir_op(&mut self) -> Result<RedirKind, String> {
        let c = self.bump();
        if c == b'<' {
            if self.peek() == b'<' {
                self.bump();
                if self.peek() == b'-' {
                    self.bump();
                }
                return Ok(RedirKind::Read);
            }
            if self.peek() == b'&' {
                self.bump();
                return Ok(RedirKind::DupIn);
            }
            if self.peek() == b'>' {
                self.bump();
                return Ok(RedirKind::Read);
            }
            Ok(RedirKind::Read)
        } else {
            if self.peek() == b'>' {
                self.bump();
                return Ok(RedirKind::Append);
            }
            if self.peek() == b'&' {
                self.bump();
                return Ok(RedirKind::DupOut);
            }
            if self.peek() == b'|' {
                self.bump();
                return Ok(RedirKind::Write);
            }
            Ok(RedirKind::Write)
        }
    }

    fn push_redir(&mut self, fd: i32, kind: RedirKind) -> Result<(), String> {
        let prev2 = if self.pos >= 2 {
            &self.src[self.pos - 2..self.pos]
        } else {
            b"  "
        };
        let prev3 = if self.pos >= 3 {
            &self.src[self.pos - 3..self.pos]
        } else {
            b"   "
        };
        if prev2 == b"<<" || prev3 == b"<<-" {
            let strip = prev3 == b"<<-";
            let (delim, expand) = self.read_heredoc_delim()?;
            let idx = self.toks.len();
            self.toks.push(Tok::HereDoc {
                fd,
                delim,
                strip_tabs: strip,
                expand,
                body: String::new(),
            });
            self.pending_heredocs.push((idx, strip));
            return Ok(());
        }
        self.toks.push(Tok::Redir { fd, kind });
        Ok(())
    }

    fn read_heredoc_delim(&mut self) -> Result<(String, bool), String> {
        let mut delim = String::new();
        let mut expand = true;
        let mut any = false;
        while !self.at_end() {
            let c = self.peek();
            if c == b' ' || c == b'\t' || c == b'\r' || c == b'\n' {
                break;
            }
            if matches!(c, b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>') {
                break;
            }
            any = true;
            if c == b'\'' {
                self.bump();
                expand = false;
                while !self.at_end() && self.peek() != b'\'' {
                    delim.push(self.bump() as char);
                }
                if !self.at_end() {
                    self.bump();
                }
            } else if c == b'"' {
                self.bump();
                expand = false;
                while !self.at_end() && self.peek() != b'"' {
                    let ch = self.bump();
                    if ch == b'\\' && !self.at_end() {
                        let n = self.bump();
                        if n == b'"' || n == b'\\' || n == b'$' || n == b'`' {
                            delim.push(n as char);
                        } else {
                            delim.push('\\');
                            delim.push(n as char);
                        }
                    } else {
                        delim.push(ch as char);
                    }
                }
                if !self.at_end() {
                    self.bump();
                }
            } else if c == b'\\' {
                self.bump();
                if self.at_end() {
                    break;
                }
                if self.peek() == b'\n' {
                    self.bump();
                } else {
                    delim.push(self.bump() as char);
                }
            } else {
                self.bump();
                if c < 0x80 {
                    delim.push(c as char);
                } else {
                    delim.push('\u{fffd}');
                }
            }
        }
        if !any {
            return Err("missing here-document delimiter".into());
        }
        Ok((delim, expand))
    }

    fn read_heredocs(&mut self) -> Result<(), String> {
        let pending = core::mem::take(&mut self.pending_heredocs);
        for (idx, _strip) in pending {
            let (delim, strip_tabs) = match &self.toks[idx] {
                Tok::HereDoc {
                    delim, strip_tabs, ..
                } => (delim.clone(), *strip_tabs),
                _ => continue,
            };
            let mut body = String::new();
            loop {
                if self.at_end() {
                    return Err(format!("unterminated here-document: {}", delim));
                }
                let line_start = self.pos;
                while !self.at_end() && self.peek() != b'\n' {
                    self.bump();
                }
                let line_end = self.pos;
                let mut line = &self.src[line_start..line_end];
                if strip_tabs {
                    while line.first() == Some(&b'\t') {
                        line = &line[1..];
                    }
                }
                if line == delim.as_bytes() {
                    if !self.at_end() {
                        self.bump();
                    }
                    break;
                }
                body.push_str(core::str::from_utf8(line).unwrap_or(""));
                body.push('\n');
                if !self.at_end() {
                    self.bump();
                }
            }
            if let Tok::HereDoc { body: b, .. } = &mut self.toks[idx] {
                *b = body;
            }
        }
        Ok(())
    }

    fn read_word(&mut self) -> Result<Word, String> {
        let mut w = Word::new();
        while !self.at_end() {
            let c = self.peek();
            if c == b' ' || c == b'\t' || c == b'\r' || c == b'\n' {
                break;
            }
            if matches!(c, b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>') {
                break;
            }
            if c == b'$' && self.peek_at(1) == b'(' {
                self.bump();
                let mut s = String::from("$");
                self.copy_balanced_paren(&mut s)?;
                w.push(&s, QMode::Unquoted);
            } else if c == b'$' && self.peek_at(1) == b'{' {
                self.bump();
                let mut s = String::from("$");
                self.copy_balanced_brace(&mut s)?;
                w.push(&s, QMode::Unquoted);
            } else if c == b'`' {
                self.bump();
                let mut s = String::from("`");
                self.copy_backtick(&mut s)?;
                w.push(&s, QMode::Unquoted);
            } else if c == b'\\' {
                self.bump();
                if self.at_end() {
                    break;
                }
                let n = self.bump();
                if n == b'\n' {
                    continue;
                }
                let s = (n as char).to_string();
                w.push(&s, QMode::Escaped);
            } else if c == b'\'' {
                self.bump();
                let mut s = String::new();
                while !self.at_end() && self.peek() != b'\'' {
                    s.push(self.bump() as char);
                }
                if self.at_end() {
                    return Err("unterminated single quote".into());
                }
                self.bump();
                w.push(&s, QMode::Single);
            } else if c == b'"' {
                self.bump();
                let s = self.read_double()?;
                w.push(&s, QMode::Double);
            } else {
                let start = self.pos;
                while !self.at_end() {
                    let d = self.peek();
                    if d == b' ' || d == b'\t' || d == b'\r' || d == b'\n' {
                        break;
                    }
                    if d == b'$' && (self.peek_at(1) == b'(' || self.peek_at(1) == b'{') {
                        break;
                    }
                    if d == b'`' {
                        break;
                    }
                    if matches!(
                        d,
                        b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>' | b'\'' | b'"' | b'\\'
                    ) {
                        break;
                    }
                    self.bump();
                }
                let text = core::str::from_utf8(&self.src[start..self.pos])
                    .map_err(|_| "invalid UTF-8 in script".to_string())?;
                w.push(text, QMode::Unquoted);
            }
        }
        if w.empty() {
            return Err("empty word".into());
        }
        Ok(w)
    }

    fn read_double(&mut self) -> Result<String, String> {
        let mut s = String::new();
        while !self.at_end() {
            let c = self.bump();
            if c == b'"' {
                return Ok(s);
            }
            if c == b'\\' {
                if self.at_end() {
                    break;
                }
                let n = self.peek();
                if n == b'\n' {
                    self.bump();
                    continue;
                }
                if n == b'"' || n == b'\\' || n == b'$' || n == b'`' {
                    self.bump();
                    s.push(n as char);
                } else {
                    s.push('\\');
                }
                continue;
            }
            if c == b'$' && self.peek() == b'(' {
                s.push('$');
                self.copy_balanced_paren(&mut s)?;
                continue;
            }
            if c == b'$' && self.peek() == b'{' {
                s.push('$');
                self.copy_balanced_brace(&mut s)?;
                continue;
            }
            if c == b'`' {
                s.push('`');
                self.copy_backtick(&mut s)?;
                continue;
            }
            s.push(c as char);
        }
        Err("unterminated double quote".into())
    }

    fn copy_balanced_paren(&mut self, out: &mut String) -> Result<(), String> {
        let mut depth = 0i32;
        let mut quote = 0u8;
        while !self.at_end() {
            let c = self.bump();
            out.push(c as char);
            if quote != 0 {
                if c == b'\\' && quote == b'"' && !self.at_end() {
                    out.push(self.bump() as char);
                } else if c == quote {
                    quote = 0;
                }
                continue;
            }
            if c == b'\'' || c == b'"' {
                quote = c;
            } else if c == b'(' {
                depth += 1;
            } else if c == b')' {
                depth -= 1;
                if depth == 0 {
                    return Ok(());
                }
            }
        }
        Err("unterminated command substitution".into())
    }

    fn copy_balanced_brace(&mut self, out: &mut String) -> Result<(), String> {
        let mut depth = 0i32;
        while !self.at_end() {
            let c = self.bump();
            out.push(c as char);
            if c == b'{' {
                depth += 1;
            } else if c == b'}' {
                depth -= 1;
                if depth == 0 {
                    return Ok(());
                }
            }
        }
        Err("unterminated parameter expansion".into())
    }

    fn copy_backtick(&mut self, out: &mut String) -> Result<(), String> {
        while !self.at_end() {
            let c = self.bump();
            out.push(c as char);
            if c == b'\\' && !self.at_end() {
                out.push(self.bump() as char);
            } else if c == b'`' {
                return Ok(());
            }
        }
        Err("unterminated backquote".into())
    }
}
// ---------------------------------------------------------------------------
// AST
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum RedirOp {
    Read(Word),
    Write(Word),
    Append(Word),
    DupIn(Word),
    DupOut(Word),
    HereDoc { body: String, expand: bool },
}

#[derive(Clone, Debug)]
struct Redir {
    fd: i32,
    op: RedirOp,
}

#[derive(Clone, Debug, Default)]
struct SimpleCmd {
    assigns: Vec<(String, Word)>,
    words: Vec<Word>,
    redirs: Vec<Redir>,
}

#[derive(Clone, Debug)]
enum CmdKind {
    Simple(SimpleCmd),
    Subshell(List),
    Brace(List),
    If {
        arms: Vec<(List, List)>,
        else_body: Option<List>,
    },
    While {
        cond: List,
        body: List,
        until: bool,
    },
    For {
        var: String,
        words: Option<Vec<Word>>,
        body: List,
    },
    Case {
        word: Word,
        arms: Vec<(Vec<Word>, List)>,
    },
    FuncDef {
        name: String,
        body: Box<Command>,
    },
}

#[derive(Clone, Debug)]
struct Command {
    kind: CmdKind,
    redirs: Vec<Redir>,
}

#[derive(Clone, Debug)]
struct Pipeline {
    negate: bool,
    commands: Vec<Command>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AndOrOp {
    And,
    Or,
}

#[derive(Clone, Debug)]
struct AndOr {
    first: Pipeline,
    rest: Vec<(AndOrOp, Pipeline)>,
}

#[derive(Clone, Debug)]
struct ListItem {
    and_or: AndOr,
    background: bool,
}

#[derive(Clone, Debug, Default)]
struct List {
    items: Vec<ListItem>,
}

// ---------------------------------------------------------------------------
// parser
// ---------------------------------------------------------------------------

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn new(toks: Vec<Tok>) -> Self {
        Parser { toks, pos: 0 }
    }

    fn peek(&self) -> &Tok {
        self.toks.get(self.pos).unwrap_or(&Tok::Eof)
    }
    fn peek_at(&self, n: usize) -> &Tok {
        self.toks.get(self.pos + n).unwrap_or(&Tok::Eof)
    }
    fn bump(&mut self) -> Tok {
        let t = self.toks.get(self.pos).cloned().unwrap_or(Tok::Eof);
        if self.pos < self.toks.len() {
            self.pos += 1;
        }
        t
    }
    fn at_eof(&self) -> bool {
        matches!(self.peek(), Tok::Eof)
    }
    fn skip_newlines(&mut self) {
        while matches!(self.peek(), Tok::Newline) {
            self.pos += 1;
        }
    }
    fn eat_word(&mut self, name: &str) -> bool {
        if let Tok::Word(w) = self.peek() {
            if w.is_reserved(name) {
                self.pos += 1;
                return true;
            }
        }
        false
    }
    fn at_word(&self, name: &str) -> bool {
        matches!(self.peek(), Tok::Word(w) if w.is_reserved(name))
    }
    fn at_stop(&self, stops: &[&str]) -> bool {
        if self.at_eof() {
            return true;
        }
        if matches!(self.peek(), Tok::Op(Op::RParen) | Tok::Op(Op::DSemi)) {
            return true;
        }
        if let Tok::Word(w) = self.peek() {
            for s in stops {
                if w.is_reserved(s) {
                    return true;
                }
            }
        }
        false
    }
    fn expect_word_tok(&mut self) -> Result<Word, String> {
        match self.bump() {
            Tok::Word(w) => Ok(w),
            _ => Err("expected a word".into()),
        }
    }

    fn parse_script(&mut self) -> Result<List, String> {
        let list = self.parse_list(&[], false)?;
        self.skip_newlines();
        if !self.at_eof() {
            return Err("unexpected token after end of script".into());
        }
        Ok(list)
    }

    /// Parse a list until a reserved/structural stop token.  `stop_dsemi`
    /// makes `;;` end a case arm instead of being a syntax error.
    fn parse_list(&mut self, stops: &[&str], stop_dsemi: bool) -> Result<List, String> {
        let mut list = List::default();
        loop {
            self.skip_newlines();
            if self.at_stop(stops) {
                if stop_dsemi && matches!(self.peek(), Tok::Op(Op::DSemi)) {
                    break;
                }
                break;
            }
            if matches!(self.peek(), Tok::Op(Op::Semi) | Tok::Op(Op::Amp)) {
                // Empty commands between separators are allowed.
                self.pos += 1;
                continue;
            }
            let and_or = self.parse_and_or()?;
            let background = if matches!(self.peek(), Tok::Op(Op::Amp)) {
                self.pos += 1;
                true
            } else {
                false
            };
            list.items.push(ListItem {
                and_or,
                background,
            });
            if matches!(self.peek(), Tok::Op(Op::Semi) | Tok::Newline) {
                self.pos += 1;
                continue;
            }
            if background {
                continue;
            }
            if self.at_stop(stops) {
                break;
            }
            return Err(format!("unexpected token: {:?}", self.peek()));
        }
        Ok(list)
    }

    fn parse_and_or(&mut self) -> Result<AndOr, String> {
        let first = self.parse_pipeline()?;
        let mut rest = Vec::new();
        loop {
            let op = if matches!(self.peek(), Tok::Op(Op::AndIf)) {
                AndOrOp::And
            } else if matches!(self.peek(), Tok::Op(Op::OrIf)) {
                AndOrOp::Or
            } else {
                break;
            };
            self.pos += 1;
            self.skip_newlines();
            let p = self.parse_pipeline()?;
            rest.push((op, p));
        }
        Ok(AndOr { first, rest })
    }

    fn parse_pipeline(&mut self) -> Result<Pipeline, String> {
        let mut negate = false;
        if let Tok::Word(w) = self.peek() {
            if w.is_reserved("!") {
                negate = true;
                self.pos += 1;
            }
        }
        let first = self.parse_command()?;
        let mut commands = vec![first];
        while matches!(self.peek(), Tok::Op(Op::Pipe)) {
            self.pos += 1;
            self.skip_newlines();
            commands.push(self.parse_command()?);
        }
        Ok(Pipeline { negate, commands })
    }

    fn take_redirs(&mut self) -> Result<Vec<Redir>, String> {
        let mut v = Vec::new();
        loop {
            match self.peek().clone() {
                Tok::Redir { fd, kind } => {
                    self.pos += 1;
                    v.push(self.parse_redir(fd, kind)?);
                }
                Tok::HereDoc { fd, body, expand, .. } => {
                    self.pos += 1;
                    v.push(Redir {
                        fd,
                        op: RedirOp::HereDoc { body, expand },
                    });
                }
                _ => break,
            }
        }
        Ok(v)
    }

    fn parse_redir(&mut self, fd: i32, kind: RedirKind) -> Result<Redir, String> {
        let target = self.expect_word_tok()?;
        let op = match kind {
            RedirKind::Read => RedirOp::Read(target),
            RedirKind::Write => RedirOp::Write(target),
            RedirKind::Append => RedirOp::Append(target),
            RedirKind::DupIn => RedirOp::DupIn(target),
            RedirKind::DupOut => RedirOp::DupOut(target),
        };
        Ok(Redir { fd, op })
    }

    fn parse_command(&mut self) -> Result<Command, String> {
        if self.at_word("if") {
            return self.parse_if();
        }
        if self.at_word("while") || self.at_word("until") {
            return self.parse_while();
        }
        if self.at_word("for") {
            return self.parse_for();
        }
        if self.at_word("case") {
            return self.parse_case();
        }
        if self.at_word("{") {
            self.pos += 1;
            let list = self.parse_list(&["}"], false)?;
            self.skip_newlines();
            if !self.eat_word("}") {
                return Err("missing }".into());
            }
            let redirs = self.take_redirs()?;
            return Ok(Command {
                kind: CmdKind::Brace(list),
                redirs,
            });
        }
        if matches!(self.peek(), Tok::Op(Op::LParen)) {
            self.pos += 1;
            let list = self.parse_list(&[], false)?;
            self.skip_newlines();
            if !matches!(self.peek(), Tok::Op(Op::RParen)) {
                return Err("missing )".into());
            }
            self.pos += 1;
            let redirs = self.take_redirs()?;
            return Ok(Command {
                kind: CmdKind::Subshell(list),
                redirs,
            });
        }
        if self.is_func_def() {
            return self.parse_func_def();
        }
        self.parse_simple()
    }

    fn is_func_def(&self) -> bool {
        if let Tok::Word(w) = self.peek() {
            if !is_valid_name(w.plain().unwrap_or("")) {
                return false;
            }
            return matches!(self.peek_at(1), Tok::Op(Op::LParen))
                && matches!(self.peek_at(2), Tok::Op(Op::RParen));
        }
        false
    }

    fn parse_func_def(&mut self) -> Result<Command, String> {
        let name = self.expect_word_tok()?.plain().unwrap_or("").to_string();
        self.pos += 2; // ( )
        self.skip_newlines();
        if self.at_eof() {
            return Err("function body missing".into());
        }
        let body = self.parse_command()?;
        Ok(Command {
            kind: CmdKind::FuncDef {
                name,
                body: Box::new(body),
            },
            redirs: Vec::new(),
        })
    }

    fn parse_if(&mut self) -> Result<Command, String> {
        self.pos += 1; // if
        let mut arms = Vec::new();
        let cond = self.parse_list(&["then"], false)?;
        self.skip_newlines();
        if !self.eat_word("then") {
            return Err("missing then".into());
        }
        let body = self.parse_list(&["elif", "else", "fi"], false)?;
        arms.push((cond, body));
        loop {
            self.skip_newlines();
            if self.eat_word("elif") {
                let cond = self.parse_list(&["then"], false)?;
                self.skip_newlines();
                if !self.eat_word("then") {
                    return Err("missing then after elif".into());
                }
                let body = self.parse_list(&["elif", "else", "fi"], false)?;
                arms.push((cond, body));
                continue;
            }
            break;
        }
        self.skip_newlines();
        let else_body = if self.eat_word("else") {
            let b = self.parse_list(&["fi"], false)?;
            self.skip_newlines();
            Some(b)
        } else {
            None
        };
        if !self.eat_word("fi") {
            return Err("missing fi".into());
        }
        let redirs = self.take_redirs()?;
        Ok(Command {
            kind: CmdKind::If { arms, else_body },
            redirs,
        })
    }

    fn parse_while(&mut self) -> Result<Command, String> {
        let until = self.at_word("until");
        self.pos += 1;
        let cond = self.parse_list(&["do"], false)?;
        self.skip_newlines();
        if !self.eat_word("do") {
            return Err("missing do".into());
        }
        let body = self.parse_list(&["done"], false)?;
        self.skip_newlines();
        if !self.eat_word("done") {
            return Err("missing done".into());
        }
        let redirs = self.take_redirs()?;
        Ok(Command {
            kind: CmdKind::While { cond, body, until },
            redirs,
        })
    }

    fn parse_for(&mut self) -> Result<Command, String> {
        self.pos += 1; // for
        let var = self.expect_word_tok()?.plain().unwrap_or("").to_string();
        if !is_valid_name(&var) {
            return Err(format!("bad for variable: {}", var));
        }
        let mut words: Option<Vec<Word>> = None;
        if self.at_word("in") {
            self.pos += 1;
            let mut ws = Vec::new();
            loop {
                match self.peek().clone() {
                    Tok::Word(w) => {
                        self.pos += 1;
                        ws.push(w);
                    }
                    Tok::Op(Op::Semi) | Tok::Newline | Tok::Eof => break,
                    Tok::Redir { .. } => break,
                    _ => return Err("bad word list in for".into()),
                }
            }
            words = Some(ws);
        }
        if matches!(self.peek(), Tok::Op(Op::Semi)) {
            self.pos += 1;
        }
        self.skip_newlines();
        if !self.eat_word("do") {
            return Err("missing do in for".into());
        }
        let body = self.parse_list(&["done"], false)?;
        self.skip_newlines();
        if !self.eat_word("done") {
            return Err("missing done in for".into());
        }
        let redirs = self.take_redirs()?;
        Ok(Command {
            kind: CmdKind::For { var, words, body },
            redirs,
        })
    }

    fn parse_case(&mut self) -> Result<Command, String> {
        self.pos += 1; // case
        let word = self.expect_word_tok()?;
        self.skip_newlines();
        if !self.eat_word("in") {
            return Err("missing in in case".into());
        }
        self.skip_newlines();
        let mut arms = Vec::new();
        loop {
            self.skip_newlines();
            if self.eat_word("esac") {
                break;
            }
            if self.at_eof() {
                return Err("missing esac".into());
            }
            if matches!(self.peek(), Tok::Op(Op::LParen)) {
                self.pos += 1;
            }
            let mut pats = vec![self.expect_word_tok()?];
            while matches!(self.peek(), Tok::Op(Op::Pipe)) {
                self.pos += 1;
                pats.push(self.expect_word_tok()?);
            }
            if !matches!(self.peek(), Tok::Op(Op::RParen)) {
                return Err("missing ) after case pattern".into());
            }
            self.pos += 1;
            let body = self.parse_list(&["esac"], true)?;
            self.skip_newlines();
            arms.push((pats, body));
            if matches!(self.peek(), Tok::Op(Op::DSemi)) {
                self.pos += 1;
                continue;
            }
            if self.eat_word("esac") {
                break;
            }
            return Err("missing ;; or esac in case".into());
        }
        let redirs = self.take_redirs()?;
        Ok(Command {
            kind: CmdKind::Case { word, arms },
            redirs,
        })
    }

    fn parse_simple(&mut self) -> Result<Command, String> {
        let mut cmd = SimpleCmd::default();
        let mut command_seen = false;
        loop {
            match self.peek().clone() {
                Tok::Word(w) => {
                    self.pos += 1;
                    if !command_seen {
                        if let Some((name, value)) = split_assignment(&w) {
                            cmd.assigns.push((name, value));
                            continue;
                        }
                    }
                    command_seen = true;
                    cmd.words.push(w);
                }
                Tok::Redir { fd, kind } => {
                    self.pos += 1;
                    let r = self.parse_redir(fd, kind)?;
                    cmd.redirs.push(r);
                }
                Tok::HereDoc { fd, body, expand, .. } => {
                    self.pos += 1;
                    cmd.redirs.push(Redir {
                        fd,
                        op: RedirOp::HereDoc { body, expand },
                    });
                }
                _ => break,
            }
        }
        if cmd.words.is_empty() && cmd.assigns.is_empty() && cmd.redirs.is_empty() {
            return Err("expected a command".into());
        }
        let redirs = cmd.redirs.clone();
        Ok(Command {
            kind: CmdKind::Simple(cmd),
            redirs,
        })
    }
}

fn is_valid_name(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() {
        return false;
    }
    if !(b[0].is_ascii_alphabetic() || b[0] == b'_') {
        return false;
    }
    b.iter()
        .all(|&c| c.is_ascii_alphanumeric() || c == b'_')
}

/// Alias names are not shell identifiers: POSIX allows any word without
/// quoting/metacharacters.  Keep the conservative printable subset that can
/// never be confused with shell syntax.
fn valid_alias_name(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() {
        return false;
    }
    b.iter().all(|&c| {
        (0x21..=0x7e).contains(&c)
            && !matches!(
                c,
                b'=' | b'(' | b')' | b'{' | b'}' | b'[' | b']' | b'|' | b'&' | b';'
                    | b'<' | b'>' | b'$' | b'`' | b'\\' | b'\'' | b'"' | b'*' | b'?'
                    | b'!' | b'#'
            )
    })
}

/// Lex an alias value into words.  Redirections/pipelines/subshell operators
/// are rejected: this shell expands aliases at execution time, not at parse
/// time, so an alias that introduces control operators is not supported and
/// says so instead of silently mis-executing.
fn lex_alias_words(value: &str) -> Result<Vec<Word>, String> {
    let toks = Lexer::new(value.as_bytes()).run()?;
    let mut out = Vec::new();
    for t in toks {
        match t {
            Tok::Word(w) => out.push(w),
            Tok::Newline | Tok::Eof => {}
            _ => return Err("alias value contains shell operators".into()),
        }
    }
    if out.is_empty() {
        return Err("alias value is empty".into());
    }
    Ok(out)
}

/// Split a leading `NAME=VALUE` assignment.  Only the first unquoted part can
/// contain the name; quoted delimiters or escapes make it an ordinary word.
fn split_assignment(w: &Word) -> Option<(String, Word)> {
    let first = w.parts.first()?;
    if first.mode != QMode::Unquoted {
        return None;
    }
    let eq = first.text.find('=')?;
    let name = &first.text[..eq];
    if !is_valid_name(name) {
        return None;
    }
    let mut value = Word::new();
    let rest = &first.text[eq + 1..];
    if !rest.is_empty() {
        value.push(rest, QMode::Unquoted);
    }
    for p in w.parts.iter().skip(1) {
        value.push(&p.text, p.mode);
    }
    Some((name.to_string(), value))
}

fn parse_script(src: &str) -> Result<List, String> {
    let toks = Lexer::new(src.as_bytes()).run()?;
    Parser::new(toks).parse_script()
}

// ---------------------------------------------------------------------------
// shell state
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Var {
    value: String,
    exported: bool,
    readonly: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JobState {
    Running,
    Stopped(usize),
    Done(i32),
}

/// One pipeline/command started by the shell.  `pids` only holds processes
/// that have not been reaped; `stopped` is the subset currently stopped.
/// Job numbers are monotonic for the life of the shell (POSIX `%n`).
#[derive(Clone)]
struct Job {
    num: u32,
    pids: Vec<u32>,
    stopped: Vec<u32>,
    /// Native process-group id, or 0 when the job contains images the native
    /// signal/pgrp path cannot reach (Linux ABI children).
    pgid: u32,
    state: JobState,
    last_pid: u32,
    last_status: i32,
    cmd: String,
    linux: bool,
    background: bool,
    disowned: bool,
    stop_notified: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    Normal,
    Break(usize),
    Continue(usize),
    Return(i32),
    Exit(i32),
}

enum LineRead {
    Line(String),
    Eof,
    Interrupt,
    /// Not a terminal (or TCGETS failed): use the canonical byte reader.
    Unavailable,
}

/// Incremental bracketed-paste scanner.
///
/// Only the exact terminator `ESC [ 2 0 1 ~` ends a paste.  Every other byte
/// (including a lone ESC or an escape sequence embedded in copied text) is
/// returned to the editor literally.  A partial terminator that stops
/// matching is flushed as data, so a pasted `ESC[20x` is not swallowed.
struct PasteFilter {
    active: bool,
    marker: [u8; 6],
    mlen: usize,
}

enum PasteFeed {
    Consumed,
    Text(u8),
    Bytes([u8; 6], usize),
    End,
}

impl PasteFilter {
    fn new() -> Self {
        PasteFilter {
            active: false,
            marker: [0; 6],
            mlen: 0,
        }
    }

    fn begin(&mut self) {
        self.active = true;
        self.mlen = 0;
    }

    fn is_active(&self) -> bool {
        self.active
    }

    fn feed(&mut self, b: u8) -> PasteFeed {
        const END: &[u8; 6] = b"\x1b[201~";
        if !self.active {
            return PasteFeed::Text(b);
        }
        if self.mlen == 0 {
            if b == 0x1b {
                self.marker[0] = b;
                self.mlen = 1;
                return PasteFeed::Consumed;
            }
            return PasteFeed::Text(b);
        }
        if b == END[self.mlen] {
            self.marker[self.mlen] = b;
            self.mlen += 1;
            if self.mlen == END.len() {
                self.active = false;
                self.mlen = 0;
                return PasteFeed::End;
            }
            return PasteFeed::Consumed;
        }
        if b == 0x1b {
            // Flush the failed partial marker; this ESC may start the real
            // end marker.
            let n = self.mlen;
            let mut buf = [0u8; 6];
            buf[..n].copy_from_slice(&self.marker[..n]);
            self.marker[0] = b;
            self.mlen = 1;
            return PasteFeed::Bytes(buf, n);
        }
        let n = self.mlen;
        let mut buf = [0u8; 6];
        buf[..n].copy_from_slice(&self.marker[..n]);
        buf[n] = b;
        self.mlen = 0;
        PasteFeed::Bytes(buf, n + 1)
    }
}

struct Shell {
    vars: Vec<(String, Var)>,
    aliases: Vec<(String, String)>,
    /// Per-function `local` restore frames.  Each frame saves the previous
    /// value (or absence) of every name declared `local` in that call.
    locals: Vec<Vec<(String, Option<Var>)>>,
    /// Directory stack used by pushd/popd/dirs; most recent first.
    dir_stack: Vec<String>,
    /// Resolved external-command cache used by `hash`.
    path_cache: Vec<(String, String)>,
    getopts_optind: usize,
    getopts_pos: usize,
    exit_trap: Option<String>,
    pending_fatal: Option<i32>,
    arg0: String,
    positional: Vec<String>,
    status: i32,
    cwd: String,
    oldpwd: String,
    funcs: Vec<(String, Command)>,
    jobs: Vec<Job>,
    last_bg: u32,
    umask: u32,
    redir_depth: usize,
    temp_seq: u64,
    exit_on_error: bool,
    xtrace: bool,
    nounset: bool,
    exp_error: Option<String>,
    interactive: bool,
    /// (global history number, command) pairs, trimmed by HISTSIZE.
    history: Vec<(u64, String)>,
    hist_count: u64,
    /// Resolved writable persistent history path (None = memory only).
    hist_file: Option<String>,
    /// Number of leading `history` entries already present in the file.
    hist_persisted: usize,
    source_depth: usize,
    cleanup: Vec<String>,
    /// True when stdin is a PTY and the shell owns a foreground process group.
    job_control: bool,
    /// True when fd 0 answered TCGETS (a terminal, job control or not).
    tty: bool,
    shell_pgid: u32,
    /// Foreground group found at startup (nested-shell restore target).
    orig_fg: u32,
    shell_termios: Termios,
    termios_saved: bool,
    job_seq: u32,
    /// Fallback username/hostname for the default prompt, resolved once at
    /// interactive startup.  An explicit USER/HOSTNAME shell variable wins.
    prompt_user: String,
    prompt_host: String,
}

impl Shell {
    fn new() -> Self {
        let mut s = Shell {
            vars: Vec::new(),
            aliases: Vec::new(),
            locals: Vec::new(),
            dir_stack: Vec::new(),
            path_cache: Vec::new(),
            getopts_optind: 1,
            getopts_pos: 0,
            exit_trap: None,
            pending_fatal: None,
            arg0: "sh".to_string(),
            positional: Vec::new(),
            status: 0,
            cwd: "/".to_string(),
            oldpwd: "/".to_string(),
            funcs: Vec::new(),
            jobs: Vec::new(),
            last_bg: 0,
            umask: 0o022,
            redir_depth: 0,
            temp_seq: 0,
            exit_on_error: false,
            xtrace: false,
            nounset: false,
            exp_error: None,
            interactive: false,
            history: Vec::new(),
            hist_count: 0,
            hist_file: None,
            hist_persisted: 0,
            source_depth: 0,
            cleanup: Vec::new(),
            job_control: false,
            tty: false,
            shell_pgid: 0,
            orig_fg: 0,
            shell_termios: Termios::zeroed(),
            termios_saved: false,
            job_seq: 0,
            prompt_user: String::new(),
            prompt_host: String::new(),
        };
        let mut i = 0;
        while let Some(e) = env_get(i) {
            if let Ok(t) = core::str::from_utf8(e) {
                if let Some((n, v)) = t.split_once('=') {
                    s.set_var(n, v);
                    if let Some(var) = s.var_mut(n) {
                        var.exported = true;
                    }
                }
            }
            i += 1;
        }
        if s.get_var("PATH").is_none() {
            s.set_var("PATH", "/bin:/disk/bin");
            if let Some(v) = s.var_mut("PATH") {
                v.exported = true;
            }
        }
        if s.get_var("HOME").is_none() {
            s.set_var("HOME", "/");
            if let Some(v) = s.var_mut("HOME") {
                v.exported = true;
            }
        }
        if s.get_var("IFS").is_none() {
            s.set_var("IFS", " \t\n");
        }
        s.set_var("OPTIND", "1");
        // Adopt the kernel cwd this process inherited.  A shell started by
        // another shell (`sh -c`, a script, a nested `sh -i`) begins where the
        // kernel says it is, so its logical path, `$PWD`, prompt `\w` and the
        // relative operands it passes to tools all agree from the first
        // command.  With no kernel cwd (an older parent, or a task that never
        // called chdir) this stays `/`, the documented default.
        let mut cwd_buf = [0u8; 512];
        let kn = getcwd(&mut cwd_buf);
        let inherited = if kn > 0 && (kn as usize) < cwd_buf.len() {
            core::str::from_utf8(&cwd_buf[..kn as usize]).ok().map(|p| p.to_string())
        } else {
            None
        };
        if let Some(dir) = inherited {
            if dir != "/" && sys_stat(&dir).map(|st| st.kind == 1).unwrap_or(false) {
                s.cwd = dir;
            }
        }
        let cwd = s.cwd.clone();
        s.set_var("PWD", &cwd);
        if let Some(v) = s.var_mut("PWD") {
            v.exported = true;
        }
        s
    }

    fn var_mut(&mut self, name: &str) -> Option<&mut Var> {
        self.vars
            .iter_mut()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v)
    }
    fn get_var(&self, name: &str) -> Option<&str> {
        self.vars
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.value.as_str())
    }
    fn set_var(&mut self, name: &str, value: &str) {
        if let Some(v) = self.var_mut(name) {
            if v.readonly {
                return;
            }
            v.value = value.to_string();
        } else {
            self.vars.push((
                name.to_string(),
                Var {
                    value: value.to_string(),
                    exported: false,
                    readonly: false,
                },
            ));
        }
        if name == "PATH" {
            self.path_cache.clear();
        }
    }
    /// Assignment used by the command language and builtins that must report
    /// a POSIX readonly violation.  Returns false and records a fatal exit
    /// for a non-interactive shell; interactive shells keep running.
    fn assign_var(&mut self, name: &str, value: &str) -> bool {
        if self
            .vars
            .iter()
            .any(|(n, v)| n == name && v.readonly)
        {
            self.err(&format!("{}: is read only", name));
            self.status = 2;
            if !self.interactive {
                self.pending_fatal = Some(2);
            }
            return false;
        }
        self.set_var(name, value);
        true
    }
    fn is_readonly(&self, name: &str) -> bool {
        self.vars.iter().any(|(n, v)| n == name && v.readonly)
    }
    fn unset_var(&mut self, name: &str) {
        self.vars.retain(|(n, _)| n != name);
    }
    fn exported_env(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (n, v) in &self.vars {
            if v.exported {
                out.push(format!("{}={}", n, v.value));
            }
        }
        out
    }
    fn ifs(&self) -> Vec<u8> {
        self.get_var("IFS")
            .unwrap_or(" \t\n")
            .as_bytes()
            .to_vec()
    }
    fn temp_path(&mut self, tag: &str) -> String {
        self.temp_seq += 1;
        format!(
            "/tmp/.sh.{}.{}.{}",
            getpid(),
            self.temp_seq,
            tag
        )
    }
    fn err(&mut self, msg: &str) {
        write_str(2, "sh: ");
        write_str(2, msg);
        write_str(2, "\n");
    }
}

// ---------------------------------------------------------------------------
// field building and glob matching
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Field {
    text: String,
    lit: Vec<bool>,
}

impl Field {
    fn has_glob(&self) -> bool {
        let b = self.text.as_bytes();
        b.iter().enumerate().any(|(i, &c)| {
            !self.lit.get(i).copied().unwrap_or(false)
                && (c == b'*' || c == b'?' || c == b'[')
        })
    }
}

#[derive(Default)]
struct FieldBuilder {
    fields: Vec<Field>,
    cur: Vec<u8>,
    lit: Vec<bool>,
    started: bool,
}

impl FieldBuilder {
    fn append(&mut self, text: &str, literal: bool) {
        self.started = true;
        self.cur.extend_from_slice(text.as_bytes());
        for _ in 0..text.len() {
            self.lit.push(literal);
        }
    }
    fn mark(&mut self) {
        self.started = true;
    }
    fn break_field(&mut self) {
        if self.started {
            self.fields.push(Field {
                text: String::from_utf8_lossy(&self.cur).into_owned(),
                lit: core::mem::take(&mut self.lit),
            });
            self.cur.clear();
            self.started = false;
        }
    }
    fn split_append(&mut self, text: &str, ifs: &[u8]) {
        for &b in text.as_bytes() {
            if ifs.contains(&b) {
                if b == b' ' || b == b'\t' || b == b'\n' {
                    if self.started {
                        self.break_field();
                    }
                } else {
                    // Non-whitespace IFS delimiters create empty fields.
                    if self.started {
                        self.break_field();
                    } else {
                        self.fields.push(Field {
                            text: String::new(),
                            lit: Vec::new(),
                        });
                    }
                }
            } else {
                self.started = true;
                self.cur.push(b);
                self.lit.push(false);
            }
        }
    }
    fn finish(mut self) -> Vec<Field> {
        self.break_field();
        self.fields
    }
}

fn class_match(pat: &[u8], lit: &[bool], i: usize, c: u8) -> Option<usize> {
    // pat[i] == '['; return the index just past ']' when it is a valid class.
    let mut j = i + 1;
    let mut neg = false;
    if j < pat.len() && !lit.get(j).copied().unwrap_or(false) && (pat[j] == b'!' || pat[j] == b'^')
    {
        neg = true;
        j += 1;
    }
    if j >= pat.len() {
        return None;
    }
    let mut matched = false;
    let mut first = true;
    while j < pat.len() {
        if pat[j] == b']' && !first && !lit.get(j).copied().unwrap_or(false) {
            if matched != neg {
                return Some(j + 1);
            }
            return None;
        }
        first = false;
        let lo = pat[j];
        if j + 2 < pat.len()
            && pat[j + 1] == b'-'
            && !lit.get(j + 1).copied().unwrap_or(false)
            && pat[j + 2] != b']'
        {
            let hi = pat[j + 2];
            if c >= lo && c <= hi {
                matched = true;
            }
            j += 3;
        } else {
            if c == lo {
                matched = true;
            }
            j += 1;
        }
    }
    None
}

fn pat_match(pat: &[u8], lit: &[bool], s: &[u8]) -> bool {
    if pat.is_empty() {
        return s.is_empty();
    }
    let literal = lit.first().copied().unwrap_or(false);
    match pat[0] {
        b'*' if !literal => {
            let mut j = 1;
            while j < pat.len()
                && pat[j] == b'*'
                && !lit.get(j).copied().unwrap_or(false)
            {
                j += 1;
            }
            if j == pat.len() {
                return true;
            }
            for k in 0..=s.len() {
                if pat_match(&pat[j..], &lit[j..], &s[k..]) {
                    return true;
                }
            }
            false
        }
        b'?' if !literal => {
            if s.is_empty() {
                false
            } else {
                pat_match(&pat[1..], &lit[1..], &s[1..])
            }
        }
        b'[' if !literal => {
            if let Some(next) = class_match(pat, lit, 0, *s.first().unwrap_or(&0)) {
                if !s.is_empty() {
                    return pat_match(&pat[next..], &lit[next..], &s[1..]);
                }
            }
            false
        }
        _ => {
            if s.is_empty() || s[0] != pat[0] {
                false
            } else {
                pat_match(&pat[1..], &lit[1..], &s[1..])
            }
        }
    }
}

// ---------------------------------------------------------------------------
// arithmetic
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ATok {
    Num(i64),
    Var,
    Op(&'static str),
    LParen,
    RParen,
    End,
}

struct Arith<'a> {
    src: &'a [u8],
    pos: usize,
    tok: ATok,
    tok_text: String,
    last_var: Option<String>,
    depth: usize,
}

impl<'a> Arith<'a> {
    fn new(src: &'a str, depth: usize) -> Self {
        let mut a = Arith {
            src: src.as_bytes(),
            pos: 0,
            tok: ATok::End,
            tok_text: String::new(),
            last_var: None,
            depth,
        };
        a.next();
        a
    }

    fn next(&mut self) {
        while self.pos < self.src.len() && self.src[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
        if self.pos >= self.src.len() {
            self.tok = ATok::End;
            self.tok_text.clear();
            return;
        }
        let c = self.src[self.pos];
        if c.is_ascii_digit() {
            let start = self.pos;
            while self.pos < self.src.len()
                && (self.src[self.pos].is_ascii_alphanumeric() || self.src[self.pos] == b'x')
            {
                self.pos += 1;
            }
            let t = core::str::from_utf8(&self.src[start..self.pos]).unwrap_or("0");
            let v = parse_int(t).unwrap_or(0);
            self.tok = ATok::Num(v);
            self.tok_text = t.to_string();
            return;
        }
        if c == b'$' {
            self.pos += 1;
            self.next();
            return;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            let start = self.pos;
            while self.pos < self.src.len()
                && (self.src[self.pos].is_ascii_alphanumeric() || self.src[self.pos] == b'_')
            {
                self.pos += 1;
            }
            self.tok_text = core::str::from_utf8(&self.src[start..self.pos])
                .unwrap_or("")
                .to_string();
            self.tok = ATok::Var;
            return;
        }
        if c == b'(' {
            self.pos += 1;
            self.tok = ATok::LParen;
            return;
        }
        if c == b')' {
            self.pos += 1;
            self.tok = ATok::RParen;
            return;
        }
        let ops: [&'static str; 21] = [
            "<<=", ">>=", "==", "!=", "<=", ">=", "<<", ">>", "&&", "||", "+=", "-=", "*=", "/=",
            "%=", "&=", "|=", "^=", "=", "+", "-",
        ];
        // Longest match wins.
        let rest = &self.src[self.pos..];
        for op in ops {
            if rest.starts_with(op.as_bytes()) {
                self.pos += op.len();
                self.tok = ATok::Op(op);
                return;
            }
        }
        let one: &'static str = match c {
            b'*' => "*",
            b'/' => "/",
            b'%' => "%",
            b'<' => "<",
            b'>' => ">",
            b'&' => "&",
            b'|' => "|",
            b'^' => "^",
            b'!' => "!",
            b'~' => "~",
            b'?' => "?",
            b':' => ":",
            b',' => ",",
            _ => "",
        };
        if !one.is_empty() {
            self.pos += 1;
            self.tok = ATok::Op(one);
            return;
        }
        // Unknown byte: skip it and try again (the caller sees End for junk at
        // the end of a valid prefix, which is the POSIX "unspecified" case).
        self.pos += 1;
        self.next();
    }

    fn is_op(&self, s: &str) -> bool {
        matches!(self.tok, ATok::Op(o) if o == s)
    }

    fn expr(&mut self, sh: &mut Shell) -> Result<i64, String> {
        self.comma(sh)
    }

    fn comma(&mut self, sh: &mut Shell) -> Result<i64, String> {
        let mut v = self.assign(sh)?;
        while self.is_op(",") {
            self.next();
            v = self.assign(sh)?;
        }
        Ok(v)
    }

    fn assign(&mut self, sh: &mut Shell) -> Result<i64, String> {
        let v = self.ternary(sh)?;
        let op = match self.tok {
            ATok::Op(o)
                if matches!(
                    o,
                    "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "<<=" | ">>=" | "&=" | "|=" | "^="
                ) =>
            {
                Some(o)
            }
            _ => None,
        };
        if let Some(op) = op {
            let name = self.last_var.clone();
            self.next();
            let rhs = self.assign(sh)?;
            let name = match name {
                Some(n) if is_valid_name(&n) => n,
                _ => return Err("arithmetic assignment needs a variable".into()),
            };
            let old = arith_var(sh, &name, self.depth + 1)?;
            let nv = match op {
                "=" => rhs,
                "+=" => old.wrapping_add(rhs),
                "-=" => old.wrapping_sub(rhs),
                "*=" => old.wrapping_mul(rhs),
                "/=" => {
                    if rhs == 0 {
                        return Err("division by zero".into());
                    }
                    old / rhs
                }
                "%=" => {
                    if rhs == 0 {
                        return Err("division by zero".into());
                    }
                    old % rhs
                }
                "<<=" => old.wrapping_shl(rhs as u32),
                ">>=" => old.wrapping_shr(rhs as u32),
                "&=" => old & rhs,
                "|=" => old | rhs,
                "^=" => old ^ rhs,
                _ => rhs,
            };
            sh.set_var(&name, &nv.to_string());
            self.last_var = Some(name);
            return Ok(nv);
        }
        Ok(v)
    }

    fn ternary(&mut self, sh: &mut Shell) -> Result<i64, String> {
        let c = self.logor(sh)?;
        if self.is_op("?") {
            self.next();
            let a = self.assign(sh)?;
            if !self.is_op(":") {
                return Err("missing : in arithmetic ternary".into());
            }
            self.next();
            let b = self.assign(sh)?;
            return Ok(if c != 0 { a } else { b });
        }
        Ok(c)
    }

    fn logor(&mut self, sh: &mut Shell) -> Result<i64, String> {
        let mut v = self.logand(sh)?;
        while self.is_op("||") {
            self.next();
            let r = self.logand(sh)?;
            v = if v != 0 || r != 0 { 1 } else { 0 };
            self.last_var = None;
        }
        Ok(v)
    }
    fn logand(&mut self, sh: &mut Shell) -> Result<i64, String> {
        let mut v = self.bitor(sh)?;
        while self.is_op("&&") {
            self.next();
            let r = self.bitor(sh)?;
            v = if v != 0 && r != 0 { 1 } else { 0 };
            self.last_var = None;
        }
        Ok(v)
    }
    fn bitor(&mut self, sh: &mut Shell) -> Result<i64, String> {
        let mut v = self.bitxor(sh)?;
        while self.is_op("|") {
            self.next();
            v |= self.bitxor(sh)?;
            self.last_var = None;
        }
        Ok(v)
    }
    fn bitxor(&mut self, sh: &mut Shell) -> Result<i64, String> {
        let mut v = self.bitand(sh)?;
        while self.is_op("^") {
            self.next();
            v ^= self.bitand(sh)?;
            self.last_var = None;
        }
        Ok(v)
    }
    fn bitand(&mut self, sh: &mut Shell) -> Result<i64, String> {
        let mut v = self.equality(sh)?;
        while self.is_op("&") {
            self.next();
            v &= self.equality(sh)?;
            self.last_var = None;
        }
        Ok(v)
    }
    fn equality(&mut self, sh: &mut Shell) -> Result<i64, String> {
        let mut v = self.relational(sh)?;
        loop {
            let op = match self.tok {
                ATok::Op(o) if o == "==" || o == "!=" => o,
                _ => break,
            };
            self.next();
            let r = self.relational(sh)?;
            v = if (op == "==" && v == r) || (op == "!=" && v != r) {
                1
            } else {
                0
            };
            self.last_var = None;
        }
        Ok(v)
    }
    fn relational(&mut self, sh: &mut Shell) -> Result<i64, String> {
        let mut v = self.shift(sh)?;
        loop {
            let op = match self.tok {
                ATok::Op(o) if matches!(o, "<" | "<=" | ">" | ">=") => o,
                _ => break,
            };
            self.next();
            let r = self.shift(sh)?;
            v = if (op == "<" && v < r)
                || (op == "<=" && v <= r)
                || (op == ">" && v > r)
                || (op == ">=" && v >= r)
            {
                1
            } else {
                0
            };
            self.last_var = None;
        }
        Ok(v)
    }
    fn shift(&mut self, sh: &mut Shell) -> Result<i64, String> {
        let mut v = self.additive(sh)?;
        loop {
            let op = match self.tok {
                ATok::Op(o) if o == "<<" || o == ">>" => o,
                _ => break,
            };
            self.next();
            let r = self.additive(sh)?;
            v = if op == "<<" {
                v.wrapping_shl(r as u32)
            } else {
                v.wrapping_shr(r as u32)
            };
            self.last_var = None;
        }
        Ok(v)
    }
    fn additive(&mut self, sh: &mut Shell) -> Result<i64, String> {
        let mut v = self.multiplicative(sh)?;
        loop {
            let op = match self.tok {
                ATok::Op(o) if o == "+" || o == "-" => o,
                _ => break,
            };
            self.next();
            let r = self.multiplicative(sh)?;
            v = if op == "+" {
                v.wrapping_add(r)
            } else {
                v.wrapping_sub(r)
            };
            self.last_var = None;
        }
        Ok(v)
    }
    fn multiplicative(&mut self, sh: &mut Shell) -> Result<i64, String> {
        let mut v = self.unary(sh)?;
        loop {
            let op = match self.tok {
                ATok::Op(o) if o == "*" || o == "/" || o == "%" => o,
                _ => break,
            };
            self.next();
            let r = self.unary(sh)?;
            v = if op == "*" {
                v.wrapping_mul(r)
            } else if op == "/" {
                if r == 0 {
                    return Err("division by zero".into());
                }
                v / r
            } else {
                if r == 0 {
                    return Err("division by zero".into());
                }
                v % r
            };
            self.last_var = None;
        }
        Ok(v)
    }
    fn unary(&mut self, sh: &mut Shell) -> Result<i64, String> {
        if self.is_op("+") {
            self.next();
            return self.unary(sh);
        }
        if self.is_op("-") {
            self.next();
            return Ok(self.unary(sh)?.wrapping_neg());
        }
        if self.is_op("!") {
            self.next();
            return Ok(if self.unary(sh)? == 0 { 1 } else { 0 });
        }
        if self.is_op("~") {
            self.next();
            return Ok(!self.unary(sh)?);
        }
        self.primary(sh)
    }
    fn primary(&mut self, sh: &mut Shell) -> Result<i64, String> {
        match self.tok {
            ATok::Num(n) => {
                self.next();
                self.last_var = None;
                Ok(n)
            }
            ATok::Var => {
                let name = self.tok_text.clone();
                self.next();
                self.last_var = Some(name.clone());
                arith_var(sh, &name, self.depth + 1)
            }
            ATok::LParen => {
                self.next();
                let v = self.expr(sh)?;
                if !matches!(self.tok, ATok::RParen) {
                    return Err("missing ) in arithmetic".into());
                }
                self.next();
                self.last_var = None;
                Ok(v)
            }
            _ => Err("bad arithmetic expression".into()),
        }
    }
}

fn parse_int(s: &str) -> Option<i64> {
    if s.is_empty() {
        return None;
    }
    let neg = s.starts_with('-');
    let t = s.trim_start_matches('-');
    let v = if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        i64::from_str_radix(h, 16).ok()?
    } else if t.len() > 1 && t.starts_with('0') {
        i64::from_str_radix(&t[1..], 8).ok()?
    } else {
        t.parse::<i64>().ok()?
    };
    Some(if neg { -v } else { v })
}

fn arith_var(sh: &mut Shell, name: &str, depth: usize) -> Result<i64, String> {
    if depth > 32 {
        return Err("arithmetic recursion too deep".into());
    }
    match sh.get_var(name) {
        Some(v) if !v.trim().is_empty() => {
            let v = v.to_string();
            if let Some(n) = parse_int(v.trim()) {
                Ok(n)
            } else {
                let mut a = Arith::new(&v, depth);
                let r = a.expr(sh)?;
                if !matches!(a.tok, ATok::End) {
                    return Err(format!("bad arithmetic variable: {}", name));
                }
                Ok(r)
            }
        }
        _ => Ok(0),
    }
}

fn eval_arith(sh: &mut Shell, src: &str) -> Result<i64, String> {
    let mut a = Arith::new(src, 0);
    let v = a.expr(sh)?;
    if !matches!(a.tok, ATok::End) {
        return Err(format!("syntax error in arithmetic: {}", src));
    }
    Ok(v)
}

// ---------------------------------------------------------------------------
// expansion
// ---------------------------------------------------------------------------

impl Shell {
    fn param_value(&mut self, name: &str) -> Option<String> {
        match name {
            "?" => Some(self.status.to_string()),
            "#" => Some(self.positional.len().to_string()),
            "$" => Some(getpid().to_string()),
            "!" => Some(self.last_bg.to_string()),
            "0" => Some(self.arg0.clone()),
            "-" => Some(String::new()),
            "@" | "*" => None,
            _ if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) => {
                let n: usize = name.parse().unwrap_or(0);
                if n == 0 {
                    Some(self.arg0.clone())
                } else {
                    self.positional.get(n - 1).cloned()
                }
            }
            _ => self.get_var(name).map(|s| s.to_string()),
        }
    }

    fn apply_tilde(&self, w: &Word) -> Word {
        let mut out = w.clone();
        let Some(first) = out.parts.first_mut() else {
            return out;
        };
        if first.mode != QMode::Unquoted || !first.text.starts_with('~') {
            return out;
        }
        let after = &first.text[1..];
        if after.is_empty() || after.starts_with('/') {
            let home = self.get_var("HOME").unwrap_or("/").to_string();
            first.text = format!("{}{}", home, after);
        }
        out
    }

    fn emit_param(
        &mut self,
        name: &str,
        quoted: bool,
        fb: &mut FieldBuilder,
    ) -> Result<(), ()> {
        if name == "@" {
            if quoted {
                for (i, p) in self.positional.clone().iter().enumerate() {
                    fb.append(p, true);
                    if i + 1 != self.positional.len() {
                        fb.break_field();
                    }
                }
            } else {
                for p in self.positional.clone() {
                    fb.split_append(&p, &self.ifs());
                }
            }
            return Ok(());
        }
        if name == "*" {
            let sep = {
                let i = self.ifs();
                if i.is_empty() {
                    String::new()
                } else {
                    (i[0] as char).to_string()
                }
            };
            let joined = self.positional.clone().join(&sep);
            if quoted {
                fb.append(&joined, true);
            } else {
                fb.split_append(&joined, &self.ifs());
            }
            return Ok(());
        }
        let val = self.param_value(name);
        // nounset applies to named parameters, not the special parameters.
        if val.is_none() && self.nounset && is_valid_name(name) {
            self.exp_error = Some(format!("{}: parameter not set", name));
            return Err(());
        }
        let val = val.unwrap_or_default();
        if quoted {
            fb.append(&val, true);
        } else {
            fb.split_append(&val, &self.ifs());
        }
        Ok(())
    }

    /// Expand the body of `${...}`.
    fn expand_braced(
        &mut self,
        body: &str,
        quoted: bool,
        fb: &mut FieldBuilder,
    ) -> Result<(), ()> {
        if let Some(rest) = body.strip_prefix('#') {
            if is_valid_name(rest) {
                let v = self.get_var(rest).unwrap_or("");
                if quoted {
                    fb.append(&v.chars().count().to_string(), true);
                } else {
                    fb.split_append(&v.chars().count().to_string(), &self.ifs());
                }
                return Ok(());
            }
        }
        let (name, op, word) = split_param(body);
        if name.is_empty() {
            return Err(());
        }
        if name == "@" || name == "*" {
            if !op.is_empty() {
                // ${@:-word} is not meaningful; treat as plain expansion.
            }
            return self.emit_param(name, quoted, fb);
        }
        let value = self.param_value(name);
        let set = value.is_some();
        let nonempty = value.as_deref().map_or(false, |v| !v.is_empty());
        if op.is_empty() {
            if let Some(v) = value {
                if quoted {
                    fb.append(&v, true);
                } else {
                    fb.split_append(&v, &self.ifs());
                }
            } else if self.nounset && is_valid_name(name) {
                self.exp_error = Some(format!("{}: parameter not set", name));
                return Err(());
            }
            return Ok(());
        }
        let colon = op.starts_with(':');
        let opstr = if colon { &op[1..] } else { op };
        let use_default = if colon { !nonempty } else { !set };
        match opstr {
            "-" => {
                if use_default {
                    let v = self.expand_raw_string(word, quoted)?;
                    if quoted {
                        fb.append(&v, true);
                    } else {
                        fb.split_append(&v, &self.ifs());
                    }
                } else {
                    let v = value.unwrap_or_default();
                    if quoted {
                        fb.append(&v, true);
                    } else {
                        fb.split_append(&v, &self.ifs());
                    }
                }
            }
            "=" => {
                if use_default {
                    let v = self.expand_raw_string(word, quoted)?;
                    if is_valid_name(name) {
                        self.set_var(name, &v);
                    }
                    if quoted {
                        fb.append(&v, true);
                    } else {
                        fb.split_append(&v, &self.ifs());
                    }
                } else {
                    let v = value.unwrap_or_default();
                    if quoted {
                        fb.append(&v, true);
                    } else {
                        fb.split_append(&v, &self.ifs());
                    }
                }
            }
            "+" => {
                if !use_default {
                    let v = self.expand_raw_string(word, quoted)?;
                    if quoted {
                        fb.append(&v, true);
                    } else {
                        fb.split_append(&v, &self.ifs());
                    }
                }
            }
            "?" => {
                if use_default {
                    let msg = self.expand_raw_string(word, quoted).unwrap_or_default();
                    let msg = if msg.is_empty() {
                        format!("{}: parameter null or not set", name)
                    } else {
                        msg
                    };
                    self.exp_error = Some(msg);
                    return Err(());
                }
                let v = value.unwrap_or_default();
                if quoted {
                    fb.append(&v, true);
                } else {
                    fb.split_append(&v, &self.ifs());
                }
            }
            "#" | "##" | "%" | "%%" => {
                let v = value.unwrap_or_default();
                let pat = self.expand_raw_string(word, true)?;
                let out = if opstr.starts_with('#') {
                    strip_prefix_pat(&v, &pat, opstr.len() == 2)
                } else {
                    strip_suffix_pat(&v, &pat, opstr.len() == 2)
                };
                if quoted {
                    fb.append(&out, true);
                } else {
                    fb.split_append(&out, &self.ifs());
                }
            }
            _ => {
                self.exp_error = Some(format!("bad substitution: {}{}", name, op));
                return Err(());
            }
        }
        Ok(())
    }

    fn expand_raw_string(&mut self, text: &str, quoted: bool) -> Result<String, ()> {
        let mut fb = FieldBuilder::default();
        let mut tmp = Word::new();
        tmp.push(text, if quoted { QMode::Double } else { QMode::Unquoted });
        self.expand_parts(&tmp, quoted, &mut fb, true)?;
        let fields = fb.finish();
        let mut out = String::new();
        for (i, f) in fields.iter().enumerate() {
            if i != 0 {
                out.push(' ');
            }
            out.push_str(&f.text);
        }
        Ok(out)
    }

    /// Scan a raw text fragment for `$`/backtick substitutions.  Literal
    /// characters are appended with `literal` quoting; expansion results are
    /// field-split only for unquoted parameter/command/arithmetic expansion.
    fn scan_text(
        &mut self,
        text: &str,
        quoted: bool,
        fb: &mut FieldBuilder,
        allow_subst: bool,
    ) -> Result<(), ()> {
        let b = text.as_bytes();
        let mut i = 0usize;
        let mut lit_start = 0usize;
        while i < b.len() {
            if b[i] == b'$' {
                if i > lit_start {
                    fb.append(&text[lit_start..i], quoted);
                }
                let (consumed, kind) = self.parse_dollar(text, i, quoted, fb)?;
                if consumed == 0 {
                    fb.append("$", quoted);
                    i += 1;
                } else {
                    i += consumed;
                }
                lit_start = i;
                let _ = kind;
                continue;
            }
            if b[i] == b'`' && allow_subst {
                if i > lit_start {
                    fb.append(&text[lit_start..i], quoted);
                }
                let (inner, next) = match find_backtick(text, i + 1) {
                    Some(v) => v,
                    None => {
                        self.exp_error = Some("unterminated backquote".into());
                        return Err(());
                    }
                };
                let out = self.command_subst(&inner)?;
                if quoted {
                    fb.append(&out, true);
                } else {
                    fb.split_append(&out, &self.ifs());
                }
                i = next;
                lit_start = i;
                continue;
            }
            i += 1;
        }
        if lit_start < b.len() {
            fb.append(&text[lit_start..], quoted);
        }
        Ok(())
    }

    /// Parse one `$...` starting at `i`.  Returns bytes consumed (0 when the
    /// dollar is literal) and a marker describing the expansion kind.
    fn parse_dollar(
        &mut self,
        text: &str,
        i: usize,
        quoted: bool,
        fb: &mut FieldBuilder,
    ) -> Result<(usize, u8), ()> {
        let b = text.as_bytes();
        if i + 1 >= b.len() {
            return Ok((0, 0));
        }
        let c = b[i + 1];
        if c == b'(' {
            if i + 2 < b.len() && b[i + 2] == b'(' {
                if let Some((inner, end)) = find_arith(text, i + 3) {
                    let v = match eval_arith(self, &inner) {
                        Ok(v) => v,
                        Err(e) => {
                            self.exp_error = Some(e);
                            return Err(());
                        }
                    };
                    let s = v.to_string();
                    if quoted {
                        fb.append(&s, true);
                    } else {
                        fb.split_append(&s, &self.ifs());
                    }
                    return Ok((end - i, 2));
                }
            }
            if let Some((inner, end)) = find_cmd_subst(text, i + 2) {
                let out = self.command_subst(&inner)?;
                if quoted {
                    fb.append(&out, true);
                } else {
                    fb.split_append(&out, &self.ifs());
                }
                return Ok((end - i, 3));
            }
            return Ok((0, 0));
        }
        if c == b'{' {
            if let Some(end) = find_brace(text, i + 2) {
                let body = &text[i + 2..end];
                self.expand_braced(body, quoted, fb)?;
                return Ok((end + 1 - i, 4));
            }
            return Ok((0, 0));
        }
        if is_special_param(c as char) {
            let name = (c as char).to_string();
            self.emit_param(&name, quoted, fb)?;
            return Ok((2, 5));
        }
        if c.is_ascii_digit() {
            // POSIX: a bare `$1` is one digit; `${10}` is required for more.
            let name = (c as char).to_string();
            self.emit_param(&name, quoted, fb)?;
            return Ok((2, 7));
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            let mut j = i + 2;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            let name = &text[i + 1..j];
            self.emit_param(name, quoted, fb)?;
            return Ok((j - i, 6));
        }
        Ok((0, 0))
    }

    fn expand_parts(
        &mut self,
        w: &Word,
        no_split: bool,
        fb: &mut FieldBuilder,
        _allow_subst: bool,
    ) -> Result<(), ()> {
        for p in &w.parts {
            match p.mode {
                QMode::Single | QMode::Escaped => fb.append(&p.text, true),
                QMode::Double => self.scan_text(&p.text, true, fb, true)?,
                QMode::Unquoted => {
                    if no_split {
                        // Assignments and redirection words still perform
                        // parameter/command/arithmetic expansion, but their
                        // results are never split or globbed.
                        let mut tmp = FieldBuilder::default();
                        self.scan_text(&p.text, true, &mut tmp, true)?;
                        let fs = tmp.finish();
                        for f in fs {
                            fb.append(&f.text, true);
                        }
                    } else {
                        self.scan_text(&p.text, false, fb, true)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn expand_word_fields(&mut self, w: &Word) -> Result<Vec<Field>, ()> {
        let w = self.apply_tilde(w);
        let mut fb = FieldBuilder::default();
        self.expand_parts(&w, false, &mut fb, true)?;
        if w.parts.is_empty() && w.present {
            fb.mark();
        }
        Ok(fb.finish())
    }

    fn expand_word_string(&mut self, w: &Word) -> Result<String, ()> {
        let w = self.apply_tilde(w);
        let mut fb = FieldBuilder::default();
        self.expand_parts(&w, true, &mut fb, true)?;
        if w.parts.is_empty() && w.present {
            fb.mark();
        }
        let fields = fb.finish();
        let mut out = String::new();
        for (i, f) in fields.iter().enumerate() {
            if i != 0 {
                out.push(' ');
            }
            out.push_str(&f.text);
        }
        Ok(out)
    }

    fn expand_word_globbed(&mut self, w: &Word) -> Result<Vec<String>, ()> {
        let fields = self.expand_word_fields(w)?;
        let mut out = Vec::new();
        for f in fields {
            if f.has_glob() {
                let g = self.glob_field(&f);
                if g.is_empty() {
                    out.push(f.text);
                } else {
                    out.extend(g);
                }
            } else {
                out.push(f.text);
            }
        }
        Ok(out)
    }

    fn expand_here(&mut self, body: &str) -> String {
        // Here-document expansion: parameter, command and arithmetic
        // substitution, with no field splitting or pathname expansion.
        let mut fb = FieldBuilder::default();
        if self.scan_text(body, true, &mut fb, true).is_ok() {
            let fields = fb.finish();
            let mut out = String::new();
            for f in fields {
                out.push_str(&f.text);
            }
            out
        } else {
            String::new()
        }
    }

    fn glob_field(&mut self, f: &Field) -> Vec<String> {
        let pat = f.text.as_bytes();
        let lit = &f.lit;
        let absolute = pat.first() == Some(&b'/');
        let mut comps: Vec<(Vec<u8>, Vec<bool>)> = Vec::new();
        let mut start = if absolute { 1 } else { 0 };
        let mut i = start;
        while i <= pat.len() {
            if i == pat.len() || pat[i] == b'/' {
                if i > start {
                    comps.push((pat[start..i].to_vec(), lit[start..i].to_vec()));
                }
                start = i + 1;
            }
            i += 1;
        }
        if comps.is_empty() {
            return vec![f.text.clone()];
        }
        let mut displays = vec![if absolute { "/".to_string() } else { String::new() }];
        let mut paths = vec![if absolute {
            "/".to_string()
        } else {
            self.cwd.clone()
        }];
        let mut had_glob = false;
        for (comp, clit) in comps {
            let wild = comp.iter().enumerate().any(|(i, &c)| {
                !clit.get(i).copied().unwrap_or(false)
                    && (c == b'*' || c == b'?' || c == b'[')
            });
            if !wild {
                for d in displays.iter_mut() {
                    if !d.is_empty() && !d.ends_with('/') {
                        d.push('/');
                    }
                    d.push_str(&String::from_utf8_lossy(&comp));
                }
                for p in paths.iter_mut() {
                    if !p.ends_with('/') {
                        p.push('/');
                    }
                    p.push_str(&String::from_utf8_lossy(&comp));
                }
                continue;
            }
            had_glob = true;
            let mut nd = Vec::new();
            let mut np = Vec::new();
            for (di, disp) in displays.iter().enumerate() {
                let dir = &paths[di];
                // A v2 `Dirent` is 272 bytes: 32 entries is 8.5 KiB of stack
                // per glob expansion.  The old 64-entry v1 window was 5 KiB;
                // this keeps the frame smaller while still covering `/bin`.
                let mut ents = [const { DirEnt::zeroed() }; 32];
                let n = sys_readdir(dir, &mut ents);
                if n <= 0 {
                    continue;
                }
                let mut names: Vec<String> = Vec::new();
                for e in &ents[..n as usize] {
                    let name = e.name();
                    if name.is_empty() || name == b"." || name == b".." {
                        continue;
                    }
                    if name[0] == b'.'
                        && !(comp.first() == Some(&b'.')
                            && !clit.first().copied().unwrap_or(false))
                    {
                        continue;
                    }
                    if pat_match(&comp, &clit, name) {
                        names.push(String::from_utf8_lossy(name).into_owned());
                    }
                }
                names.sort();
                for name in names {
                    let mut d = disp.clone();
                    if !d.is_empty() && !d.ends_with('/') {
                        d.push('/');
                    }
                    d.push_str(&name);
                    let mut p = dir.clone();
                    if !p.ends_with('/') {
                        p.push('/');
                    }
                    p.push_str(&name);
                    nd.push(d);
                    np.push(p);
                }
            }
            if nd.is_empty() {
                return Vec::new();
            }
            displays = nd;
            paths = np;
        }
        let _ = had_glob;
        displays
    }
}

fn is_special_param(c: char) -> bool {
    matches!(
        c,
        '?' | '#' | '$' | '!' | '0' | '-' | '@' | '*'
    )
}

fn split_param(body: &str) -> (&str, &str, &str) {
    let b = body.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i].is_ascii_alphabetic() || b[i] == b'_') {
        i += 1;
        while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
            i += 1;
        }
    } else if i < b.len() {
        i += 1;
    }
    let name = &body[..i];
    let rest = &body[i..];
    for op in [":-", ":=", ":+", ":?", "##", "%%", "#", "%", "-", "=", "+", "?"] {
        if let Some(w) = rest.strip_prefix(op) {
            return (name, op, w);
        }
    }
    (name, "", rest)
}

fn find_brace(text: &str, start: usize) -> Option<usize> {
    let b = text.as_bytes();
    let mut depth = 1;
    let mut i = start;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            i += 2;
            continue;
        }
        if b[i] == b'$' && i + 1 < b.len() && b[i + 1] == b'{' {
            depth += 1;
            i += 2;
            continue;
        }
        if b[i] == b'}' {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn find_cmd_subst(text: &str, start: usize) -> Option<(String, usize)> {
    let b = text.as_bytes();
    let mut depth = 1;
    let mut i = start;
    let mut quote = 0u8;
    while i < b.len() {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' && quote == b'"' {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        if c == b'\'' || c == b'"' {
            quote = c;
        } else if c == b'\\' {
            i += 2;
            continue;
        } else if c == b'(' {
            depth += 1;
        } else if c == b')' {
            depth -= 1;
            if depth == 0 {
                return Some((text[start..i].to_string(), i + 1));
            }
        }
        i += 1;
    }
    None
}

fn find_arith(text: &str, start: usize) -> Option<(String, usize)> {
    let b = text.as_bytes();
    let mut depth = 0i32;
    let mut i = start;
    while i < b.len() {
        if b[i] == b'(' {
            depth += 1;
        } else if b[i] == b')' {
            if depth == 0 {
                if i + 1 < b.len() && b[i + 1] == b')' {
                    return Some((text[start..i].to_string(), i + 2));
                }
                return None;
            }
            depth -= 1;
        }
        i += 1;
    }
    None
}

fn find_backtick(text: &str, start: usize) -> Option<(String, usize)> {
    let b = text.as_bytes();
    let mut i = start;
    let mut out = String::new();
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            out.push(b[i + 1] as char);
            i += 2;
            continue;
        }
        if b[i] == b'`' {
            return Some((out, i + 1));
        }
        out.push(b[i] as char);
        i += 1;
    }
    None
}

fn strip_prefix_pat(s: &str, pat: &str, longest: bool) -> String {
    let sb = s.as_bytes();
    let pb = pat.as_bytes();
    let lit = vec![false; pb.len()];
    let mut best = 0usize;
    for i in 0..=sb.len() {
        if pat_match(pb, &lit, &sb[..i]) {
            best = i;
            if !longest {
                break;
            }
        }
    }
    String::from_utf8_lossy(&sb[best..]).into_owned()
}

fn strip_suffix_pat(s: &str, pat: &str, longest: bool) -> String {
    let sb = s.as_bytes();
    let pb = pat.as_bytes();
    let lit = vec![false; pb.len()];
    let mut best = sb.len();
    for i in 0..=sb.len() {
        if pat_match(pb, &lit, &sb[i..]) {
            best = i;
            if !longest {
                break;
            }
        }
    }
    String::from_utf8_lossy(&sb[..best]).into_owned()
}

// ---------------------------------------------------------------------------
// path helpers
// ---------------------------------------------------------------------------

fn join_logical(cwd: &str, path: &str) -> String {
    if path.is_empty() {
        return cwd.to_string();
    }
    let mut out = String::new();
    if path.starts_with('/') {
        out.push('/');
    } else {
        out.push_str(cwd);
    }
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp == ".." {
            if out.len() > 1 {
                let idx = out.rfind('/').unwrap_or(0);
                if idx == 0 {
                    out.truncate(1);
                } else {
                    out.truncate(idx);
                }
            }
            continue;
        }
        if !out.ends_with('/') {
            out.push('/');
        }
        out.push_str(comp);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

impl Shell {
    fn resolve(&self, path: &str) -> String {
        join_logical(&self.cwd, path)
    }

    fn find_in_path(&mut self, name: &str) -> Option<String> {
        if name.contains('/') {
            return Some(self.resolve(name));
        }
        if let Some(i) = self.path_cache.iter().position(|(n, _)| n == name) {
            let cached = self.path_cache[i].1.clone();
            if sys_stat(&cached).is_some() {
                return Some(cached);
            }
            self.path_cache.remove(i);
        }
        let path = self.get_var("PATH").unwrap_or("/bin:/disk/bin").to_string();
        for dir in path.split(':') {
            let d = if dir.is_empty() { "." } else { dir };
            let candidate = if d == "." {
                format!("{}/{}", self.cwd, name)
            } else if d.starts_with('/') {
                format!("{}/{}", d.trim_end_matches('/'), name)
            } else {
                self.resolve(&format!("{}/{}", d, name))
            };
            if sys_stat(&candidate).is_some() {
                if self.path_cache.len() >= 64 {
                    self.path_cache.remove(0);
                }
                self.path_cache.push((name.to_string(), candidate.clone()));
                return Some(candidate);
            }
        }
        None
    }

    fn is_function(&self, name: &str) -> bool {
        self.funcs.iter().any(|(n, _)| n == name)
    }

    fn function_body(&self, name: &str) -> Option<Command> {
        self.funcs
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, c)| c.clone())
    }

    fn alias_value(&self, name: &str) -> Option<String> {
        self.aliases
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    }

    fn capture_state(&self) -> SavedState {
        SavedState {
            vars: self.vars.clone(),
            positional: self.positional.clone(),
            status: self.status,
            cwd: self.cwd.clone(),
            oldpwd: self.oldpwd.clone(),
            funcs: self.funcs.clone(),
            umask: self.umask,
            last_bg: self.last_bg,
            exit_on_error: self.exit_on_error,
            xtrace: self.xtrace,
            nounset: self.nounset,
        }
    }
    fn restore_state(&mut self, s: SavedState) {
        self.vars = s.vars;
        self.positional = s.positional;
        self.status = s.status;
        // A subshell or command substitution runs in this process, so a `cd`
        // inside it moved the kernel cwd too.  Restore the kernel to the saved
        // logical directory, or the parent shell would keep resolving relative
        // operands in the subshell's directory.
        let moved = self.cwd != s.cwd;
        self.cwd = s.cwd;
        if moved {
            let _ = sys_chdir(&self.cwd);
        }
        self.oldpwd = s.oldpwd;
        self.funcs = s.funcs;
        self.umask = s.umask;
        self.last_bg = s.last_bg;
        self.exit_on_error = s.exit_on_error;
        self.xtrace = s.xtrace;
        self.nounset = s.nounset;
    }
}

struct SavedState {
    vars: Vec<(String, Var)>,
    positional: Vec<String>,
    status: i32,
    cwd: String,
    oldpwd: String,
    funcs: Vec<(String, Command)>,
    umask: u32,
    last_bg: u32,
    exit_on_error: bool,
    xtrace: bool,
    nounset: bool,
}

// ---------------------------------------------------------------------------
// command substitution and script execution
// ---------------------------------------------------------------------------

impl Shell {
    fn command_subst(&mut self, src: &str) -> Result<String, ()> {
        let path = self.temp_path("cmd");
        let fd = sys_open(&path, O_RDWR_BITS | O_CREAT | O_TRUNC);
        if fd < 0 {
            self.exp_error = Some(format!("cannot create command-substitution temp file (errno {})", fd));
            return Err(());
        }
        let saved = self.capture_state();
        let save_fd = 200 + self.redir_depth * 4;
        self.redir_depth += 1;
        if sys_dup2(1, save_fd as i32) < 0 || sys_dup2(fd as i32, 1) < 0 {
            self.redir_depth -= 1;
            sys_close(fd as i32);
            self.restore_state(saved);
            self.exp_error = Some("cannot redirect command substitution".into());
            return Err(());
        }
        sys_close(fd as i32);
        let old_status = self.status;
        let flow = match parse_script(src) {
            Ok(list) => self.exec_list(&list),
            Err(e) => {
                self.err(&format!("syntax error: {}", e));
                Flow::Normal
            }
        };
        let _ = flow;
        sys_dup2(save_fd as i32, 1);
        sys_close(save_fd as i32);
        self.redir_depth -= 1;
        self.restore_state(saved);
        self.status = old_status;
        let bytes = match read_file(&path) {
            Ok(b) => b,
            Err(_) => Vec::new(),
        };
        sys_unlink(&path);
        let mut end = bytes.len();
        while end > 0 && bytes[end - 1] == b'\n' {
            end -= 1;
        }
        Ok(String::from_utf8_lossy(&bytes[..end]).into_owned())
    }

    fn exec_script(&mut self, src: &str) -> Flow {
        match parse_script(src) {
            Ok(list) => self.exec_list(&list),
            Err(e) => {
                self.err(&format!("syntax error: {}", e));
                self.status = 2;
                Flow::Normal
            }
        }
    }

    fn exec_list(&mut self, list: &List) -> Flow {
        for item in &list.items {
            let f = self.exec_and_or(&item.and_or, item.background);
            match f {
                Flow::Normal => {}
                other => return other,
            }
            if self.exit_on_error && self.status != 0 {
                return Flow::Exit(self.status);
            }
        }
        Flow::Normal
    }

    fn exec_and_or(&mut self, a: &AndOr, background: bool) -> Flow {
        if background {
            if !a.rest.is_empty() {
                self.err("background lists with &&/|| require fork (unsupported)");
                self.status = 2;
                return Flow::Normal;
            }
            return self.exec_pipeline(&a.first, true);
        }
        let mut f = self.exec_pipeline(&a.first, false);
        if !matches!(f, Flow::Normal) {
            return f;
        }
        for (op, p) in &a.rest {
            let run = match op {
                AndOrOp::And => self.status == 0,
                AndOrOp::Or => self.status != 0,
            };
            if !run {
                continue;
            }
            f = self.exec_pipeline(p, false);
            if !matches!(f, Flow::Normal) {
                return f;
            }
        }
        Flow::Normal
    }

    fn exec_pipeline(&mut self, p: &Pipeline, background: bool) -> Flow {
        let flow;
        if p.commands.len() == 1 {
            if background {
                if self.static_external(&p.commands[0]).is_some() {
                    flow = self.exec_external_pipeline(p, true);
                } else {
                    self.err("background builtin/compound requires fork (unsupported)");
                    self.status = 2;
                    flow = Flow::Normal;
                }
            } else {
                flow = self.exec_command(&p.commands[0]);
            }
        } else if !background && self.all_static_external(&p.commands) {
            flow = self.exec_external_pipeline(p, background);
        } else {
            flow = self.exec_sequential_pipeline(p, background);
        }
        if !matches!(flow, Flow::Normal) {
            return flow;
        }
        if p.negate {
            self.status = if self.status == 0 { 1 } else { 0 };
        }
        Flow::Normal
    }

    fn all_static_external(&self, cmds: &[Command]) -> bool {
        cmds.iter().all(|c| self.static_external(c).is_some())
    }

    fn static_external<'a>(&self, c: &'a Command) -> Option<&'a SimpleCmd> {
        if let CmdKind::Simple(s) = &c.kind {
            if s.words.is_empty() {
                return None;
            }
            if let Some(name) = s.words[0].plain() {
                if is_builtin_name(name) || self.is_function(name) {
                    return None;
                }
                return Some(s);
            }
        }
        None
    }

    fn exec_sequential_pipeline(&mut self, p: &Pipeline, background: bool) -> Flow {
        if background {
            self.err("background pipelines with builtins/compounds require fork (unsupported)");
            self.status = 2;
            return Flow::Normal;
        }
        let mut pending: Option<String> = None;
        let n = p.commands.len();
        for (i, cmd) in p.commands.iter().enumerate() {
            let out_path = if i + 1 < n {
                let path = self.temp_path("pipe");
                Some(path)
            } else {
                None
            };
            let in_fd = match &pending {
                Some(path) => {
                    let fd = sys_open(path, 0);
                    if fd < 0 {
                        self.err("pipeline: cannot open intermediate input");
                        self.status = 1;
                        self.unlink_pending(&pending);
                        return Flow::Normal;
                    }
                    Some(fd as i32)
                }
                None => None,
            };
            let out_fd = match &out_path {
                Some(path) => {
                    let fd = sys_open(path, O_RDWR_BITS | O_CREAT | O_TRUNC);
                    if fd < 0 {
                        self.err("pipeline: cannot create intermediate output");
                        if let Some(fd) = in_fd {
                            sys_close(fd);
                        }
                        self.unlink_pending(&pending);
                        self.status = 1;
                        return Flow::Normal;
                    }
                    Some(fd as i32)
                }
                None => None,
            };
            let flow = self.with_std_overrides(in_fd, out_fd, |sh| sh.exec_command(cmd));
            if let Some(fd) = in_fd {
                sys_close(fd);
            }
            if let Some(fd) = out_fd {
                sys_close(fd);
            }
            self.unlink_pending(&pending);
            pending = out_path;
            if !matches!(flow, Flow::Normal) {
                self.unlink_pending(&pending);
                return flow;
            }
        }
        self.unlink_pending(&pending);
        Flow::Normal
    }

    fn unlink_pending(&mut self, p: &Option<String>) {
        if let Some(path) = p {
            sys_unlink(path);
        }
    }

    // -----------------------------------------------------------------------
    // interactive terminal / job control (native A55 surface)
    // -----------------------------------------------------------------------

    /// Acquire a controlling terminal and a foreground process group when
    /// possible.  Called once for `-i`.  A shell that is not the session
    /// leader only creates a new session when the PTY has no controlling
    /// session yet; joining/stealing a parent shell's terminal would turn
    /// this shell into a background reader with no way to hand the terminal
    /// back (the native ABI has no fork).
    fn init_job_control(&mut self) {
        if !self.interactive {
            return;
        }
        // POSIX interactive-shell dispositions.  SIGINT is caught so a
        // Ctrl-C at the prompt abandons the line; the job-control signals
        // must not stop the shell itself.
        let _ = signal(SIGINT, sh_sigint_handler as *const () as usize);
        let _ = signal(SIGQUIT, SIG_IGN);
        let _ = signal(SIGTSTP, SIG_IGN);
        let _ = signal(SIGTTIN, SIG_IGN);
        let _ = signal(SIGTTOU, SIG_IGN);

        let mut tio = Termios::zeroed();
        if ioctl_ptr(0, TCGETS, &mut tio) < 0 {
            return;
        }
        self.tty = true;
        self.shell_termios = tio;
        self.termios_saved = true;

        let pid = getpid();
        if pid <= 0 {
            return;
        }
        let pid = pid as u32;
        let mut fg = 0u32;
        let has_tty_pgrp = ioctl_ptr(0, TIOCGPGRP, &mut fg) == 0;
        if has_tty_pgrp {
            self.orig_fg = fg;
        }
        let sid = getsid(0);
        if sid == pid as isize {
            // Already a session leader: (re)acquire this slave explicitly.
            let _ = ioctl(0, TIOCSCTTY, 0);
        } else if !has_tty_pgrp || fg == 0 {
            // No session owns this PTY.  A fresh session is the correct
            // login-shell setup, and TIOCSCTTY then sets the foreground
            // group to our new pgrp.
            if setsid() == pid as isize {
                let _ = ioctl(0, TIOCSCTTY, 0);
            }
        }
        // Otherwise a parent session owns the terminal.  Stay in that
        // session and become a process group of our own; a nested shell can
        // take the foreground with TIOCSPGRP and hand it back on exit.
        let me = getpgrp();
        if me != pid as isize {
            let _ = setpgid(0, 0);
        }
        let pg = getpgrp();
        if pg > 0 && pg == pid as isize {
            let v = pg as u32;
            if ioctl(0, TIOCSPGRP, &v as *const u32 as usize) == 0 {
                self.job_control = true;
                self.shell_pgid = v;
            }
        }
    }

    /// Give the terminal to a native job group after restoring the shell's
    /// termios.  Ignored when job control was not acquired.
    fn take_terminal(&mut self, pgid: u32) {
        if !self.job_control {
            return;
        }
        if self.termios_saved {
            let _ = ioctl_ptr_const(0, TCSETS, &self.shell_termios);
        }
        let p = pgid;
        let _ = ioctl(0, TIOCSPGRP, &p as *const u32 as usize);
    }

    /// Take the terminal back after a foreground job exits or stops, then
    /// restore the shell's line discipline so a raw-mode child cannot leave
    /// the prompt unusable.
    fn reclaim_terminal(&mut self) {
        if !self.job_control {
            return;
        }
        let p = self.shell_pgid;
        let _ = ioctl(0, TIOCSPGRP, &p as *const u32 as usize);
        if self.termios_saved {
            let _ = ioctl_ptr_const(0, TCSETS, &self.shell_termios);
        }
    }

    /// Restore the pre-shell foreground group (nested shell) on exit.
    fn restore_terminal_on_exit(&mut self) {
        if !self.job_control {
            return;
        }
        let target = if self.orig_fg != 0 {
            self.orig_fg
        } else {
            self.shell_pgid
        };
        let p = target;
        let _ = ioctl(0, TIOCSPGRP, &p as *const u32 as usize);
        if self.termios_saved {
            let _ = ioctl_ptr_const(0, TCSETS, &self.shell_termios);
        }
    }

    // -----------------------------------------------------------------------
    // interactive line editor (M1: Emacs-ish subset, no completion)
    // -----------------------------------------------------------------------

    /// Put fd 0 into noncanonical input with ECHO off but ISIG on and return
    /// the exact previous termios.  With ISIG left enabled the PTY still turns
    /// ^C/^\\/^Z into signals; the editor only suppresses ICANON/ECHO, so it
    /// owns insertion, erase and history navigation.
    fn enter_line_edit(&mut self) -> Option<Termios> {
        let mut cur = Termios::zeroed();
        if ioctl_ptr(0, TCGETS, &mut cur) < 0 {
            self.tty = false;
            return None;
        }
        let saved = cur;
        let mut raw = cur;
        raw.lflag &= !(ICANON | ECHO);
        raw.lflag |= ISIG;
        if ioctl_ptr_const(0, TCSETS, &raw) < 0 {
            return None;
        }
        Some(saved)
    }

    fn restore_line_edit(&self, saved: &Termios) {
        let _ = ioctl_ptr_const(0, TCSETS, saved);
    }

    fn read_line_edited(&mut self, prompt: &str) -> LineRead {
        let saved = match self.enter_line_edit() {
            Some(t) => t,
            None => return LineRead::Unavailable,
        };
        let result = self.edit_line(prompt);
        self.restore_line_edit(&saved);
        result
    }

    fn history_prev(
        &self,
        buf: &mut String,
        cursor: &mut usize,
        index: &mut Option<usize>,
        saved: &mut Option<(String, usize)>,
    ) {
        if self.history.is_empty() {
            return;
        }
        let next = match *index {
            None => {
                *saved = Some((buf.clone(), *cursor));
                Some(self.history.len() - 1)
            }
            Some(0) => Some(0),
            Some(i) => Some(i - 1),
        };
        if let Some(i) = next {
            if let Some((_, cmd)) = self.history.get(i) {
                let recalled = cmd.clone();
                *buf = recalled;
                *cursor = buf.len();
                *index = Some(i);
            }
        }
    }

    fn history_next(
        &self,
        buf: &mut String,
        cursor: &mut usize,
        index: &mut Option<usize>,
        saved: &mut Option<(String, usize)>,
    ) {
        let Some(i) = *index else {
            return;
        };
        if i + 1 < self.history.len() {
            if let Some((_, cmd)) = self.history.get(i + 1) {
                let recalled = cmd.clone();
                *buf = recalled;
                *cursor = buf.len();
                *index = Some(i + 1);
            }
        } else {
            *index = None;
            if let Some((line, pos)) = saved.take() {
                *buf = line;
                *cursor = pos;
            }
        }
    }

    fn line_insert(buf: &mut String, cursor: &mut usize, text: &str) -> bool {
        if buf.len() + text.len() > LINE_MAX {
            write_str(1, "\x07");
            return false;
        }
        if *cursor >= buf.len() {
            buf.push_str(text);
        } else {
            buf.insert_str(*cursor, text);
        }
        *cursor += text.len();
        true
    }

    /// Insert one bracketed-paste data byte.  Paste is single-line input, so
    /// embedded CR/LF become one space (documented in docs/SHELL.md); other
    /// control bytes are dropped; valid UTF-8 is inserted at scalar
    /// boundaries.
    fn paste_insert_byte(
        b: u8,
        buf: &mut String,
        cursor: &mut usize,
        utf8: &mut [u8; 4],
        utf8_len: &mut usize,
        utf8_need: &mut usize,
    ) -> bool {
        if (0x20..=0x7e).contains(&b) {
            let s = [b];
            if let Ok(t) = core::str::from_utf8(&s) {
                return Shell::line_insert(buf, cursor, t);
            }
        } else if b == b'\r' || b == b'\n' {
            return Shell::line_insert(buf, cursor, " ");
        } else if b >= 0x80 {
            if *utf8_need == 0 {
                *utf8_need = utf8_sequence_len(b);
                if *utf8_need == 0 {
                    return false;
                }
                utf8[0] = b;
                *utf8_len = 1;
            } else {
                utf8[*utf8_len] = b;
                *utf8_len += 1;
                if *utf8_len == *utf8_need {
                    if let Ok(t) = core::str::from_utf8(&utf8[..*utf8_len]) {
                        let dirty = Shell::line_insert(buf, cursor, t);
                        *utf8_need = 0;
                        *utf8_len = 0;
                        return dirty;
                    }
                    *utf8_need = 0;
                    *utf8_len = 0;
                }
            }
        }
        false
    }

    fn line_delete_before(buf: &mut String, cursor: &mut usize) -> bool {
        if *cursor == 0 {
            return false;
        }
        let start = line_prev_boundary(buf, *cursor);
        buf.replace_range(start..*cursor, "");
        *cursor = start;
        true
    }

    fn line_delete_at(buf: &mut String, cursor: &mut usize) -> bool {
        if *cursor >= buf.len() {
            return false;
        }
        let end = line_next_boundary(buf, *cursor);
        buf.replace_range(*cursor..end, "");
        true
    }

    fn line_delete_word(buf: &mut String, cursor: &mut usize) -> bool {
        let mut start = *cursor;
        while start > 0 {
            let prev = line_prev_boundary(buf, start);
            if buf.as_bytes()[prev] == b' ' {
                break;
            }
            start = prev;
        }
        while start > 0 {
            let prev = line_prev_boundary(buf, start);
            if buf.as_bytes()[prev] != b' ' {
                break;
            }
            start = prev;
        }
        if start >= *cursor {
            return false;
        }
        buf.replace_range(start..*cursor, "");
        *cursor = start;
        true
    }

    fn edit_line(&mut self, prompt: &str) -> LineRead {
        let mut buf = String::new();
        let mut cursor = 0usize;
        let mut prev_total = prompt.chars().count();
        let mut hist_index: Option<usize> = None;
        let mut saved_line: Option<(String, usize)> = None;

        // Escape/UTF-8 state persists across `read` calls, so a CSI sequence
        // split by the PTY (ESC | [ | A) is never inserted as garbage.
        let mut esc_state = 0u8; // 0 normal, 1 ESC, 2 CSI, 3 ESC O
        let mut csi = [0u8; 24];
        let mut csi_len = 0usize;
        let mut utf8 = [0u8; 4];
        let mut utf8_len = 0usize;
        let mut utf8_need = 0usize;
        let mut paste = PasteFilter::new();

        loop {
            let mut byte = [0u8; 1];
            let n = raw_read(0, &mut byte);
            if n < 0 {
                if n == EINTR {
                    if take_sigint() {
                        write_str(1, "^C\n");
                        return LineRead::Interrupt;
                    }
                    continue;
                }
                if n == EAGAIN {
                    continue;
                }
                return LineRead::Eof;
            }
            if n == 0 {
                write_str(1, "\n");
                return LineRead::Eof;
            }
            let b = byte[0];
            let mut dirty = false;

            // Bracketed paste owns the byte stream until its exact end
            // marker.  This runs before the CSI/ESC parser so an ESC pasted
            // as data is not treated as a control sequence, and only
            // `ESC[201~` (never a partial prefix) terminates the paste.
            if paste.is_active() {
                match paste.feed(b) {
                    PasteFeed::Consumed => {}
                    PasteFeed::End => {}
                    PasteFeed::Text(x) => {
                        dirty |= Self::paste_insert_byte(
                            x, &mut buf, &mut cursor, &mut utf8, &mut utf8_len,
                            &mut utf8_need,
                        );
                    }
                    PasteFeed::Bytes(bytes, n) => {
                        for i in 0..n {
                            dirty |= Self::paste_insert_byte(
                                bytes[i], &mut buf, &mut cursor, &mut utf8, &mut utf8_len,
                                &mut utf8_need,
                            );
                        }
                    }
                }
                if dirty {
                    line_render(prompt, &buf, cursor, &mut prev_total);
                }
                continue;
            }

            if esc_state == 1 {
                esc_state = 0;
                if b == b'[' {
                    esc_state = 2;
                    csi_len = 0;
                } else if b == b'O' {
                    esc_state = 3;
                } else if b == 0x1b {
                    esc_state = 1;
                }
            } else if esc_state == 2 {
                if (0x20..=0x3f).contains(&b) {
                    if csi_len < csi.len() {
                        csi[csi_len] = b;
                        csi_len += 1;
                    }
                } else if (0x40..=0x7e).contains(&b) {
                    esc_state = 0;
                    let params = &csi[..csi_len];
                    match b {
                        b'A' => {
                            self.history_prev(
                                &mut buf, &mut cursor, &mut hist_index, &mut saved_line,
                            );
                            dirty = true;
                        }
                        b'B' => {
                            self.history_next(
                                &mut buf, &mut cursor, &mut hist_index, &mut saved_line,
                            );
                            dirty = true;
                        }
                        b'C' => {
                            cursor = line_next_boundary(&buf, cursor);
                            dirty = true;
                        }
                        b'D' => {
                            cursor = line_prev_boundary(&buf, cursor);
                            dirty = true;
                        }
                        b'H' => {
                            cursor = 0;
                            dirty = true;
                        }
                        b'F' => {
                            cursor = buf.len();
                            dirty = true;
                        }
                        b'~' => match csi_number(params) {
                            1 | 7 => {
                                cursor = 0;
                                dirty = true;
                            }
                            4 | 8 => {
                                cursor = buf.len();
                                dirty = true;
                            }
                            3 => {
                                if Self::line_delete_at(&mut buf, &mut cursor) {
                                    dirty = true;
                                }
                            }
                            200 => paste.begin(),
                            201 => {}
                            _ => {}
                        },
                        _ => {}
                    }
                } else {
                    // Malformed CSI: drop it rather than inserting bytes.
                    esc_state = 0;
                }
            } else if esc_state == 3 {
                esc_state = 0;
                if b == b'H' {
                    cursor = 0;
                    dirty = true;
                } else if b == b'F' {
                    cursor = buf.len();
                    dirty = true;
                }
            } else {
                // A UTF-8 sequence interrupted by a control/escape byte is
                // discarded.
                if utf8_need > 0 && b & 0xc0 != 0x80 {
                    utf8_need = 0;
                    utf8_len = 0;
                }

                if b == 0x1b {
                    esc_state = 1;
                } else if b == b'\r' || b == b'\n' {
                    cursor = buf.len();
                    line_render(prompt, &buf, cursor, &mut prev_total);
                    write_str(1, "\n");
                    return LineRead::Line(buf);
                } else if b == 0x7f || b == 0x08 {
                    dirty |= Self::line_delete_before(&mut buf, &mut cursor);
                } else if b == 0x01 {
                    cursor = 0;
                    dirty = true;
                } else if b == 0x02 {
                    cursor = line_prev_boundary(&buf, cursor);
                    dirty = true;
                } else if b == 0x03 {
                    write_str(1, "^C\n");
                    return LineRead::Interrupt;
                } else if b == 0x04 {
                    if buf.is_empty() {
                        write_str(1, "\n");
                        return LineRead::Eof;
                    }
                    dirty |= Self::line_delete_at(&mut buf, &mut cursor);
                } else if b == 0x05 {
                    cursor = buf.len();
                    dirty = true;
                } else if b == 0x06 {
                    cursor = line_next_boundary(&buf, cursor);
                    dirty = true;
                } else if b == 0x0b {
                    if cursor < buf.len() {
                        buf.truncate(cursor);
                        dirty = true;
                    }
                } else if b == 0x0c {
                    write_str(1, "\x1b[2J\x1b[H");
                    prev_total = 0;
                    dirty = true;
                } else if b == 0x15 {
                    if cursor > 0 {
                        buf.replace_range(0..cursor, "");
                        cursor = 0;
                        dirty = true;
                    }
                } else if b == 0x17 {
                    dirty |= Self::line_delete_word(&mut buf, &mut cursor);
                } else if (0x20..=0x7e).contains(&b) {
                    let s = [b];
                    if let Ok(t) = core::str::from_utf8(&s) {
                        dirty |= Self::line_insert(&mut buf, &mut cursor, t);
                    }
                } else if b >= 0x80 {
                    if utf8_need == 0 {
                        utf8_need = utf8_sequence_len(b);
                        if utf8_need == 0 {
                            continue;
                        }
                        utf8[0] = b;
                        utf8_len = 1;
                    } else {
                        utf8[utf8_len] = b;
                        utf8_len += 1;
                        if utf8_len == utf8_need {
                            if let Ok(t) = core::str::from_utf8(&utf8[..utf8_len]) {
                                dirty |= Self::line_insert(&mut buf, &mut cursor, t);
                            }
                            utf8_need = 0;
                            utf8_len = 0;
                        }
                    }
                }
                // Remaining C0 controls (tab, Ctrl-T, Ctrl-Z if the line
                // discipline did not consume it) are ignored on purpose; no
                // escape bytes or control names leak into the buffer.
            }

            if dirty {
                line_render(prompt, &buf, cursor, &mut prev_total);
            }
        }
    }

    fn add_job(&mut self, pids: Vec<u32>, pgid: u32, cmd: String, linux: bool, background: bool) -> usize {
        self.job_seq += 1;
        let num = self.job_seq;
        let last_pid = pids.last().copied().unwrap_or(0);
        let state = if pids.is_empty() {
            JobState::Done(0)
        } else {
            JobState::Running
        };
        self.jobs.push(Job {
            num,
            pids,
            stopped: Vec::new(),
            pgid,
            state,
            last_pid,
            last_status: 0,
            cmd,
            linux,
            background,
            disowned: false,
            stop_notified: false,
        });
        self.jobs.len() - 1
    }

    fn job_marks(&self) -> (u32, u32) {
        let mut last = 0u32;
        let mut prev = 0u32;
        for j in &self.jobs {
            if j.disowned {
                continue;
            }
            prev = last;
            last = j.num;
        }
        (last, prev)
    }

    fn job_state_text(job: &Job) -> String {
        match job.state {
            JobState::Running => "Running".to_string(),
            JobState::Stopped(sig) if sig == SIGTTIN => "Stopped (tty input)".to_string(),
            JobState::Stopped(sig) if sig == SIGTTOU => "Stopped (tty output)".to_string(),
            JobState::Stopped(_) => "Stopped".to_string(),
            JobState::Done(code) => {
                if code == 0 {
                    "Done".to_string()
                } else if code > 128 {
                    sig_label((code - 128) as usize).to_string()
                } else {
                    format!("Done({})", code)
                }
            }
        }
    }

    fn print_job_label(&self, idx: usize, fd: usize, label: &str, with_pids: bool) {
        let (cur, prev) = self.job_marks();
        let job = &self.jobs[idx];
        let mark = if job.num == cur {
            '+'
        } else if job.num == prev {
            '-'
        } else {
            ' '
        };
        let amp = if label == "Running" && job.background {
            " &"
        } else {
            ""
        };
        let mut line = format!("[{}]{} {:<10} {}{}", job.num, mark, label, job.cmd, amp);
        if with_pids {
            for p in &job.pids {
                line.push_str(&format!(" {}", p));
            }
        }
        line.push('\n');
        write_str(fd, &line);
    }

    fn print_job_line(&self, idx: usize, fd: usize, with_pids: bool) {
        let label = Shell::job_state_text(&self.jobs[idx]);
        self.print_job_label(idx, fd, &label, with_pids);
    }

    /// Find a job by `%n`, `%+`, `%-`, `%prefix`, a bare pid, or the default
    /// current job (most recent stopped job, else most recent job).
    fn find_job_spec(&self, spec: Option<&str>) -> Option<usize> {
        if let Some(s) = spec {
            if let Some(rest) = s.strip_prefix('%') {
                if rest.is_empty() || rest == "+" || rest == "%" {
                    return self.jobs.iter().rposition(|j| !j.disowned);
                }
                if rest == "-" {
                    let mut seen = 0usize;
                    for (i, j) in self.jobs.iter().enumerate().rev() {
                        if j.disowned {
                            continue;
                        }
                        if seen == 1 {
                            return Some(i);
                        }
                        seen += 1;
                    }
                    return None;
                }
                if let Ok(n) = rest.parse::<u32>() {
                    return self.jobs.iter().position(|j| !j.disowned && j.num == n);
                }
                let mut found = None;
                for (i, j) in self.jobs.iter().enumerate() {
                    if !j.disowned && j.cmd.starts_with(rest) {
                        if found.is_some() {
                            return None;
                        }
                        found = Some(i);
                    }
                }
                return found;
            }
            if let Ok(pid) = s.parse::<u32>() {
                return self
                    .jobs
                    .iter()
                    .position(|j| !j.disowned && j.pids.contains(&pid));
            }
            return None;
        }
        let mut last = None;
        let mut stopped = None;
        for (i, j) in self.jobs.iter().enumerate() {
            if j.disowned {
                continue;
            }
            last = Some(i);
            if matches!(j.state, JobState::Stopped(_)) {
                stopped = Some(i);
            }
        }
        stopped.or(last)
    }

    /// Drain queued wait-status events for native children.  Exits are reaped;
    /// stop/continue events are one-shot.  `notify` prints asynchronous
    /// `[n]+ Stopped/Terminated ...` notices (background jobs only).
    fn poll_job_events(&mut self, notify: bool) -> bool {
        self.poll_job_events_keep(notify, false)
    }

    /// `keep_done` leaves a fully-exited job in the table with
    /// `JobState::Done`; `wait_job` needs to observe and remove it itself.
    fn poll_job_events_keep(&mut self, notify: bool, keep_done: bool) -> bool {
        let mut any = false;
        loop {
            let mut st = 0u32;
            let r = wait_status(
                usize::MAX,
                WNOHANG | WUNTRACED | WCONTINUED,
                &mut st,
            );
            if r <= 0 {
                break;
            }
            any = true;
            self.apply_job_event(r as u32, st, notify, keep_done);
        }
        if !keep_done {
            // A foreground `wait_job` may have consumed the exit event of an
            // unrelated background job and left it in Done state (it must not
            // remove a job another waiter is observing).  The prompt/jobs
            // reaper reports and collects those here.
            loop {
                let Some(idx) = self
                    .jobs
                    .iter()
                    .position(|j| matches!(j.state, JobState::Done(_)) && j.pids.is_empty())
                else {
                    break;
                };
                if notify && !self.jobs[idx].disowned {
                    self.print_job_line(idx, 2, false);
                }
                self.jobs.remove(idx);
            }
        }
        any
    }

    fn apply_job_event(&mut self, pid: u32, status: u32, notify: bool, keep_done: bool) {
        let Some(idx) = self.jobs.iter().position(|j| j.pids.contains(&pid)) else {
            return;
        };
        let mut done = false;
        let mut stopped_now = false;
        let mut continued_now = false;
        {
            let job = &mut self.jobs[idx];
            // Order matters: 0xffff (continued) and `(sig<<8)|0x7f`
            // (stopped) both satisfy the naive WIFSIGNALED test because their
            // low seven bits are 0x7f.  The one-shot encodings are exact.
            if wifcontinued(status) {
                job.stopped.retain(|p| *p != pid);
                continued_now = job.stop_notified;
                if job.stopped.is_empty() {
                    job.state = JobState::Running;
                    job.stop_notified = false;
                }
            } else if wifstopped(status) {
                let sig = wstopsig(status) as usize;
                if !job.stopped.contains(&pid) {
                    job.stopped.push(pid);
                }
                let was_stopped = matches!(job.state, JobState::Stopped(_));
                job.state = JobState::Stopped(sig);
                if pid == job.last_pid {
                    job.last_status = 128 + sig as i32;
                }
                stopped_now = !was_stopped;
            } else {
                let code = if wifexited(status) {
                    wexitstatus(status) as i32
                } else if wifsignaled(status) {
                    128 + wtermsig(status) as i32
                } else {
                    127
                };
                if pid == job.last_pid {
                    job.last_status = code;
                }
                job.pids.retain(|p| *p != pid);
                job.stopped.retain(|p| *p != pid);
                if job.pids.is_empty() {
                    job.state = JobState::Done(job.last_status);
                    done = true;
                }
            }
        }
        if notify && !self.jobs[idx].disowned {
            if stopped_now && !self.jobs[idx].stop_notified {
                self.print_job_line(idx, 2, false);
                self.jobs[idx].stop_notified = true;
            }
            if continued_now {
                // Only report a continuation the user did not request via
                // fg/bg (those clear stop_notified before SIGCONT).
                self.print_job_label(idx, 2, "Continued", false);
            }
            if done {
                self.print_job_line(idx, 2, false);
            }
        }
        if done && !keep_done {
            self.jobs.remove(idx);
        }
    }

    /// Job-control `wait` must not let the prompt-time reaper remove a Done
    /// job before it can read its status.
    fn poll_job_events_wait(&mut self) -> bool {
        self.poll_job_events_keep(false, true)
    }

    /// Wait for job `idx` to exit or (when every remaining process is
    /// stopped) to stop.  Returns the shell status: exit code, `128+sig` for
    /// a signal death or a stop.  The caller owns terminal hand-back.
    fn wait_job(&mut self, idx: usize, foreground: bool) -> i32 {
        let _ = foreground;
        let num = self.jobs[idx].num;
        loop {
            self.poll_job_events_wait();
            let Some(idx) = self.jobs.iter().position(|j| j.num == num) else {
                return 127;
            };
            match self.jobs[idx].state {
                JobState::Done(code) => {
                    self.jobs.remove(idx);
                    return code;
                }
                JobState::Stopped(sig) => {
                    let all_stopped = !self.jobs[idx].pids.is_empty()
                        && self.jobs[idx].stopped.len() == self.jobs[idx].pids.len();
                    if all_stopped {
                        if !self.jobs[idx].stop_notified && self.job_control {
                            self.print_job_line(idx, 2, false);
                            self.jobs[idx].stop_notified = true;
                        }
                        return 128 + sig as i32;
                    }
                }
                JobState::Running => {}
            }
            sleep(10);
        }
    }

    /// Move a native job to the foreground, resume it if stopped, print its
    /// command and wait.  Returns the job status.
    fn foreground_job(&mut self, idx: usize) -> i32 {
        let num = self.jobs[idx].num;
        let pgid = self.jobs[idx].pgid;
        if pgid == 0 || self.jobs[idx].linux {
            self.err("fg: job has Linux-ABI children (no native pgrp handling)");
            return 1;
        }
        self.take_terminal(pgid);
        write_str(1, &self.jobs[idx].cmd);
        write_str(1, "\n");
        if matches!(self.jobs[idx].state, JobState::Stopped(_)) {
            let _ = kill_sig(-(pgid as i32), SIGCONT);
            self.jobs[idx].state = JobState::Running;
            self.jobs[idx].stopped.clear();
            self.jobs[idx].stop_notified = false;
        }
        let status = self.wait_job_by_num(num);
        self.reclaim_terminal();
        status
    }

    fn wait_job_by_num(&mut self, num: u32) -> i32 {
        match self.jobs.iter().position(|j| j.num == num) {
            Some(idx) => self.wait_job(idx, true),
            None => 127,
        }
    }

    /// Literal-ish command text for `jobs`/`fg` notices.  Expansion is not
    /// repeated (it can run command substitution or change state).
    fn pipeline_display(p: &Pipeline) -> String {
        let mut stages: Vec<String> = Vec::new();
        for c in &p.commands {
            if let CmdKind::Simple(s) = &c.kind {
                let mut words: Vec<String> = Vec::new();
                for w in &s.words {
                    let mut t = String::new();
                    for part in &w.parts {
                        t.push_str(&part.text);
                    }
                    if t.is_empty() && w.present {
                        t.push_str("''");
                    }
                    words.push(t);
                }
                stages.push(words.join(" "));
            } else {
                stages.push("(compound)".to_string());
            }
        }
        stages.join(" | ")
    }

    fn exec_external_pipeline(&mut self, p: &Pipeline, background: bool) -> Flow {
        let cleanup_mark = self.cleanup_mark();
        let cmd_name = Shell::pipeline_display(p);
        let n = p.commands.len();
        let mut pipes: Vec<[i32; 2]> = Vec::new();
        for _ in 0..n.saturating_sub(1) {
            let mut fds = [0i32; 2];
            if sys_pipe(&mut fds) < 0 {
                self.err("pipeline: pipe failed");
                self.status = 1;
                return Flow::Normal;
            }
            pipes.push(fds);
        }
        let mut pids: Vec<u32> = Vec::new();
        for (i, cmd) in p.commands.iter().enumerate() {
            let simple = match self.static_external(cmd) {
                Some(s) => s.clone(),
                None => {
                    // Should not happen: the caller classified first.
                    for pp in &pipes {
                        sys_close(pp[0]);
                        sys_close(pp[1]);
                    }
                    self.status = 2;
                    return Flow::Normal;
                }
            };
            let default_in = if i > 0 { pipes[i - 1][0] } else { -1 };
            let default_out = if i + 1 < n { pipes[i][1] } else { -1 };
            let mut io = ExtIo {
                stdin_fd: default_in,
                stdout_fd: default_out,
                stderr_fd: -1,
                extra: Vec::new(),
            };
            let opened = match self.apply_ext_redirs(&simple.redirs, &mut io) {
                Ok(v) => v,
                Err(e) => {
                    self.err(&e);
                    for pp in &pipes {
                        sys_close(pp[0]);
                        sys_close(pp[1]);
                    }
                    self.status = 1;
                    return Flow::Normal;
                }
            };
            match self.spawn_simple_external(&simple, io.stdin_fd, io.stdout_fd, io.stderr_fd) {
                Ok(pid) => pids.push(pid),
                Err(e) => {
                    self.err(&e);
                    self.status = 127;
                }
            }
            for fd in opened {
                sys_close(fd);
            }
            if i > 0 {
                sys_close(pipes[i - 1][0]);
            }
            if i + 1 < n {
                sys_close(pipes[i][1]);
            }
        }
        // Close every remaining parent copy (some were closed above).
        for pp in &pipes {
            sys_close(pp[0]);
            sys_close(pp[1]);
        }
        // With job control, every native pipeline is one process group led by
        // the first stage.  The kernel has no pgid argument on spawn_ex, so
        // the parent installs the group immediately after each spawn; see the
        // race note in docs/SHELL.md.
        let job_pgid = if self.job_control {
            if let Some(&leader) = pids.first() {
                let _ = setpgid(leader as usize, leader as usize);
                for &pid in pids.iter().skip(1) {
                    let _ = setpgid(pid as usize, leader as usize);
                }
                leader
            } else {
                0
            }
        } else {
            0
        };
        if background {
            if let Some(&last) = pids.last() {
                self.last_bg = last;
            }
            if !pids.is_empty() {
                let idx = self.add_job(pids, job_pgid, cmd_name, false, true);
                if self.job_control {
                    let num = self.jobs[idx].num;
                    write_str(2, &format!("[{}] {}\n", num, job_pgid));
                }
            }
            self.status = 0;
            // A background child may still hold the heredoc; unlink at exit.
            return Flow::Normal;
        }
        if !pids.is_empty() && self.job_control {
            let idx = self.add_job(pids, job_pgid, cmd_name, false, false);
            if job_pgid != 0 {
                self.take_terminal(job_pgid);
            }
            let status = self.wait_job(idx, true);
            self.reclaim_terminal();
            self.status = status;
        } else {
            let mut status = 0i32;
            for pid in pids {
                let r = sys_wait(pid);
                status = if r < 0 { 127 } else { r as i32 };
            }
            self.status = status;
        }
        self.cleanup_since(cleanup_mark);
        Flow::Normal
    }

    fn apply_ext_redirs(&mut self, redirs: &[Redir], io: &mut ExtIo) -> Result<Vec<i32>, String> {
        let mut opened = Vec::new();
        for r in redirs {
            match &r.op {
                RedirOp::Read(w) => {
                    let path = self.expand_word_string(w).map_err(|_| "redirection expansion".to_string())?;
                    let fd = sys_open(&path, 0);
                    if fd < 0 {
                        return Err(format!("cannot open {}", path));
                    }
                    opened.push(fd as i32);
                    match r.fd {
                        0 => io.stdin_fd = fd as i32,
                        1 => io.stdout_fd = fd as i32,
                        2 => io.stderr_fd = fd as i32,
                        _ => io.extra.push((r.fd, fd as i32)),
                    }
                }
                RedirOp::Write(w) | RedirOp::Append(w) => {
                    let path = self.expand_word_string(w).map_err(|_| "redirection expansion".to_string())?;
                    let append = matches!(r.op, RedirOp::Append(_));
                    let mut flags = 1 | O_CREAT;
                    if append {
                        flags |= O_APPEND;
                    } else {
                        flags |= O_TRUNC;
                    }
                    let fd = sys_open(&path, flags);
                    if fd < 0 {
                        return Err(format!("cannot create {}", path));
                    }
                    opened.push(fd as i32);
                    match r.fd {
                        0 => io.stdin_fd = fd as i32,
                        1 => io.stdout_fd = fd as i32,
                        2 => io.stderr_fd = fd as i32,
                        _ => io.extra.push((r.fd, fd as i32)),
                    }
                }
                RedirOp::DupIn(w) | RedirOp::DupOut(w) => {
                    let t = self.expand_word_string(w).map_err(|_| "redirection expansion".to_string())?;
                    let src = if t == "-" { -1 } else { t.parse::<i32>().unwrap_or(-1) };
                    let dst = r.fd;
                    match dst {
                        0 => io.stdin_fd = src,
                        1 => io.stdout_fd = src,
                        2 => io.stderr_fd = src,
                        _ => io.extra.push((dst, src)),
                    }
                }
                RedirOp::HereDoc { body, expand } => {
                    let data = if *expand {
                        self.expand_here(body)
                    } else {
                        body.clone()
                    };
                    let path = self.temp_path("heredoc");
                    let fd = sys_open(&path, O_RDWR_BITS | O_CREAT | O_TRUNC);
                    if fd < 0 {
                        return Err("cannot create here-document".into());
                    }
                    write_all(fd as usize, data.as_bytes());
                    sys_close(fd as i32);
                    let rfd = sys_open(&path, 0);
                    self.cleanup.push(path.clone());
                    if rfd < 0 {
                        return Err("cannot open here-document".into());
                    }
                    opened.push(rfd as i32);
                    match r.fd {
                        0 => io.stdin_fd = rfd as i32,
                        1 => io.stdout_fd = rfd as i32,
                        2 => io.stderr_fd = rfd as i32,
                        _ => io.extra.push((r.fd, rfd as i32)),
                    }
                }
            }
        }
        Ok(opened)
    }

    fn spawn_simple_external(
        &mut self,
        s: &SimpleCmd,
        stdin_fd: i32,
        stdout_fd: i32,
        stderr_fd: i32,
    ) -> Result<u32, String> {
        let mut prefixes = Vec::new();
        for (n, w) in &s.assigns {
            let v = self.expand_word_string(w).map_err(|_| "assignment expansion".to_string())?;
            prefixes.push(format!("{}={}", n, v));
        }
        let mut words: Vec<String> = Vec::new();
        for w in &s.words {
            words.extend(self.expand_word_globbed(w).map_err(|_| "word expansion".to_string())?);
        }
        if words.is_empty() {
            return Err("empty command".into());
        }
        let name = words[0].clone();
        let path = match self.find_in_path(&name) {
            Some(p) => p,
            None => return Err(format!("{}: not found", name)),
        };
        let mut argv: Vec<String> = vec![name];
        for w in words.iter().skip(1) {
            argv.push(w.clone());
        }
        let mut env = self.exported_env();
        for p in prefixes {
            if let Some(pos) = env.iter().position(|e| {
                e.split_once('=').map(|(n, _)| n) == p.split_once('=').map(|(n, _)| n)
            }) {
                env[pos] = p;
            } else {
                env.push(p);
            }
        }
        self.spawn_native(&path, &argv, &env, stdin_fd, stdout_fd, stderr_fd)
    }

    fn spawn_native(
        &mut self,
        path: &str,
        argv: &[String],
        env: &[String],
        stdin_fd: i32,
        stdout_fd: i32,
        stderr_fd: i32,
    ) -> Result<u32, String> {
        let mut a = Vec::new();
        for s in argv {
            a.push(SpawnString {
                ptr: s.as_ptr() as u64,
                len: s.len() as u64,
            });
        }
        let mut e = Vec::new();
        for s in env {
            e.push(SpawnString {
                ptr: s.as_ptr() as u64,
                len: s.len() as u64,
            });
        }
        let req = SpawnReq {
            path_ptr: path.as_ptr() as u64,
            path_len: path.len() as u64,
            argv_ptr: a.as_ptr() as u64,
            argc: a.len() as u64,
            envp_ptr: e.as_ptr() as u64,
            envc: e.len() as u64,
            stdin_fd,
            stdout_fd,
            stderr_fd,
            flags: 0,
        };
        let r = unsafe { sc1(NR_SPAWN_EX, &req as *const SpawnReq as usize) };
        if r > 0 {
            Ok(r as u32)
        } else {
            let msg = match r {
                -3 => "not found",
                -13 => "permission denied",
                -8 => "not executable",
                _ => "spawn failed",
            };
            Err(format!("{}: {}", path, msg))
        }
    }

    /// Fallback for non-native ELF children: the kernel's native spawn loader
    /// only accepts static native ET_EXEC images, so dash/coreutils and other
    /// Linux-ABI ELFs are launched through `SYS_SPAWN_LINUX`.
    fn spawn_linux_child(
        &mut self,
        path: &str,
        argv: &[String],
        env: &[String],
        stdin_fd: i32,
        stdout_fd: i32,
        stderr_fd: i32,
    ) -> Result<u32, String> {
        let mut a: Vec<ExecString> = Vec::new();
        for s in argv {
            a.push(ExecString {
                ptr: s.as_ptr() as usize,
                len: s.len(),
            });
        }
        let mut e: Vec<ExecString> = Vec::new();
        for s in env {
            e.push(ExecString {
                ptr: s.as_ptr() as usize,
                len: s.len(),
            });
        }
        let r = spawn_linux(
            path.as_bytes(), &a, &e, stdin_fd, stdout_fd, stderr_fd,
        );
        if r > 0 {
            Ok(r as u32)
        } else {
            let msg = match r {
                -3 => "not found",
                -13 => "permission denied",
                -8 => "not executable",
                _ => "linux spawn failed",
            };
            Err(format!("{}: {}", path, msg))
        }
    }

    fn with_std_overrides<F>(&mut self, in_fd: Option<i32>, out_fd: Option<i32>, f: F) -> Flow
    where
        F: FnOnce(&mut Shell) -> Flow,
    {
        let base = 200 + self.redir_depth * 4;
        self.redir_depth += 1;
        let mut saved = Vec::new();
        for (dst, slot) in [(0i32, 0i32), (1, 1), (2, 2)] {
            let slot_fd = base as i32 + slot;
            if sys_dup2(dst, slot_fd) >= 0 {
                saved.push(slot_fd);
            }
        }
        if let Some(fd) = in_fd {
            sys_dup2(fd, 0);
        }
        if let Some(fd) = out_fd {
            sys_dup2(fd, 1);
        }
        let flow = f(self);
        for slot in &saved {
            let dst = *slot - base as i32;
            sys_dup2(*slot, dst);
            sys_close(*slot);
        }
        self.redir_depth -= 1;
        flow
    }

    fn with_redirs<F>(&mut self, redirs: &[Redir], f: F) -> Flow
    where
        F: FnOnce(&mut Shell) -> Flow,
    {
        if redirs.is_empty() {
            return f(self);
        }
        let base = 200 + self.redir_depth * 4;
        let cleanup_mark = self.cleanup_mark();
        self.redir_depth += 1;
        let mut saved = Vec::new();
        for (dst, slot) in [(0i32, 0i32), (1, 1), (2, 2)] {
            let slot_fd = base as i32 + slot;
            if sys_dup2(dst, slot_fd) >= 0 {
                saved.push(slot_fd);
            }
        }
        let mut failed = None;
        for r in redirs {
            match self.apply_one_redir(r) {
                Ok(()) => {}
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        let flow = if failed.is_none() {
            f(self)
        } else {
            let e = failed.unwrap();
            self.err(&e);
            self.status = 1;
            Flow::Normal
        };
        for slot in &saved {
            let dst = *slot - base as i32;
            sys_dup2(*slot, dst);
            sys_close(*slot);
        }
        self.redir_depth -= 1;
        self.cleanup_since(cleanup_mark);
        flow
    }

    fn apply_one_redir(&mut self, r: &Redir) -> Result<(), String> {
        match &r.op {
            RedirOp::Read(w) => {
                let path = self.expand_word_string(w).map_err(|_| "redirection expansion".to_string())?;
                if path.is_empty() {
                    return Err("empty redirection path".into());
                }
                let fd = sys_open(&path, 0);
                if fd < 0 {
                    return Err(format!("{}: cannot open (errno {})", path, fd));
                }
                if r.fd != fd as i32 {
                    sys_dup2(fd as i32, r.fd);
                    sys_close(fd as i32);
                }
            }
            RedirOp::Write(w) | RedirOp::Append(w) => {
                let path = self.expand_word_string(w).map_err(|_| "redirection expansion".to_string())?;
                if path.is_empty() {
                    return Err("empty redirection path".into());
                }
                let append = matches!(r.op, RedirOp::Append(_));
                let mut flags = 1 | O_CREAT;
                if append {
                    flags |= O_APPEND;
                } else {
                    flags |= O_TRUNC;
                }
                let fd = sys_open(&path, flags);
                if fd < 0 {
                    return Err(format!("{}: cannot create (errno {})", path, fd));
                }
                if r.fd != fd as i32 {
                    sys_dup2(fd as i32, r.fd);
                    sys_close(fd as i32);
                }
            }
            RedirOp::DupIn(w) | RedirOp::DupOut(w) => {
                let t = self.expand_word_string(w).map_err(|_| "redirection expansion".to_string())?;
                if t == "-" {
                    sys_close(r.fd);
                    return Ok(());
                }
                let src = t
                    .parse::<i32>()
                    .map_err(|_| format!("{}: bad file descriptor", t))?;
                if sys_dup2(src, r.fd) < 0 {
                    return Err(format!("{}: bad file descriptor", t));
                }
            }
            RedirOp::HereDoc { body, expand } => {
                let data = if *expand {
                    self.expand_here(body)
                } else {
                    body.clone()
                };
                let path = self.temp_path("here");
                let fd = sys_open(&path, O_RDWR_BITS | O_CREAT | O_TRUNC);
                if fd < 0 {
                    return Err("cannot create here-document".into());
                }
                write_all(fd as usize, data.as_bytes());
                sys_close(fd as i32);
                let rfd = sys_open(&path, 0);
                self.cleanup.push(path.clone());
                if rfd < 0 {
                    return Err("cannot open here-document".into());
                }
                if r.fd != rfd as i32 {
                    sys_dup2(rfd as i32, r.fd);
                    sys_close(rfd as i32);
                }
            }
        }
        Ok(())
    }

    fn exec_command(&mut self, cmd: &Command) -> Flow {
        let redirs = cmd.redirs.clone();
        self.with_redirs(&redirs, |sh| sh.exec_kind(&cmd.kind))
    }

    fn exec_kind(&mut self, kind: &CmdKind) -> Flow {
        match kind {
            CmdKind::Simple(s) => self.exec_simple(s),
            CmdKind::Subshell(list) => {
                let saved = self.capture_state();
                let f = self.exec_list(list);
                let status = self.status;
                // A readonly/special-builtin error is fatal to the subshell,
                // not to the parent shell (dash: `(R=2)` status 2 continues).
                self.pending_fatal = None;
                self.restore_state(saved);
                match f {
                    Flow::Exit(n) => {
                        self.status = n;
                        Flow::Normal
                    }
                    Flow::Return(_) => {
                        self.status = status;
                        Flow::Normal
                    }
                    _ => {
                        self.status = status;
                        Flow::Normal
                    }
                }
            }
            CmdKind::Brace(list) => self.exec_list(list),
            CmdKind::If { arms, else_body } => {
                for (cond, body) in arms {
                    let save_errexit = self.exit_on_error;
                    self.exit_on_error = false;
                    let cf = self.exec_list(cond);
                    self.exit_on_error = save_errexit;
                    if !matches!(cf, Flow::Normal) {
                        return cf;
                    }
                    if self.status == 0 {
                        return self.exec_list(body);
                    }
                }
                if let Some(b) = else_body {
                    return self.exec_list(b);
                }
                self.status = 0;
                Flow::Normal
            }
            CmdKind::While { cond, body, until } => {
                loop {
                    let save_errexit = self.exit_on_error;
                    self.exit_on_error = false;
                    let cf = self.exec_list(cond);
                    self.exit_on_error = save_errexit;
                    if !matches!(cf, Flow::Normal) {
                        return cf;
                    }
                    let ok = self.status == 0;
                    if (*until && ok) || (!*until && !ok) {
                        break;
                    }
                    match self.exec_list(body) {
                        Flow::Normal => {}
                        Flow::Break(n) => {
                            if n > 1 {
                                return Flow::Break(n - 1);
                            }
                            break;
                        }
                        Flow::Continue(n) => {
                            if n > 1 {
                                return Flow::Continue(n - 1);
                            }
                            continue;
                        }
                        other => return other,
                    }
                }
                self.status = 0;
                Flow::Normal
            }
            CmdKind::For { var, words, body } => {
                let mut items = Vec::new();
                if let Some(ws) = words {
                    for w in ws {
                        match self.expand_word_globbed(w) {
                            Ok(v) => items.extend(v),
                            Err(()) => {
                                self.status = 1;
                                return Flow::Normal;
                            }
                        }
                    }
                } else {
                    items = self.positional.clone();
                }
                for item in items {
                    self.set_var(var, &item);
                    match self.exec_list(body) {
                        Flow::Normal => {}
                        Flow::Break(n) => {
                            if n > 1 {
                                return Flow::Break(n - 1);
                            }
                            break;
                        }
                        Flow::Continue(n) => {
                            if n > 1 {
                                return Flow::Continue(n - 1);
                            }
                            continue;
                        }
                        other => return other,
                    }
                }
                self.status = 0;
                Flow::Normal
            }
            CmdKind::Case { word, arms } => {
                let subject = match self.expand_word_string(word) {
                    Ok(s) => s,
                    Err(()) => {
                        self.status = 1;
                        return Flow::Normal;
                    }
                };
                for (pats, body) in arms {
                    for p in pats {
                        let pstr = match self.expand_word_string(p) {
                            Ok(s) => s,
                            Err(()) => continue,
                        };
                        let lit = vec![false; pstr.len()];
                        if pat_match(pstr.as_bytes(), &lit, subject.as_bytes()) {
                            return self.exec_list(body);
                        }
                    }
                }
                self.status = 0;
                Flow::Normal
            }
            CmdKind::FuncDef { name, body } => {
                self.funcs.retain(|(n, _)| n != name);
                self.funcs.push((name.clone(), (**body).clone()));
                self.status = 0;
                Flow::Normal
            }
        }
    }

    fn exec_simple(&mut self, s: &SimpleCmd) -> Flow {
        let mut assigns = Vec::new();
        for (n, w) in &s.assigns {
            let v = match self.expand_word_string(w) {
                Ok(v) => v,
                Err(()) => {
                    self.expansion_failed();
                    return Flow::Normal;
                }
            };
            assigns.push((n.clone(), v));
        }
        let mut words = Vec::new();
        for w in &s.words {
            match self.expand_word_globbed(w) {
                Ok(v) => words.extend(v),
                Err(()) => {
                    self.expansion_failed();
                    return Flow::Normal;
                }
            }
        }
        if self.exp_error.is_some() {
            self.expansion_failed();
            return Flow::Normal;
        }
        if words.is_empty() {
            for (n, v) in assigns {
                if !self.assign_var(&n, &v) {
                    if let Some(code) = self.pending_fatal.take() {
                        return Flow::Exit(code);
                    }
                }
            }
            self.status = 0;
            return Flow::Normal;
        }
        // Alias substitution: only the command word is replaced, iteratively,
        // and the replacement is lexed and expanded like typed words.  A
        // loop (a='a x') is an error, never an infinite expander.
        let mut alias_depth = 0usize;
        loop {
            let Some(first) = words.first().cloned() else {
                break;
            };
            let Some(value) = self.alias_value(&first) else {
                break;
            };
            let alias_words = match lex_alias_words(&value) {
                Ok(v) => v,
                Err(e) => {
                    self.err(&format!("alias {}: {}", first, e));
                    self.status = 2;
                    return Flow::Normal;
                }
            };
            let mut expanded: Vec<String> = Vec::new();
            for w in &alias_words {
                match self.expand_word_globbed(w) {
                    Ok(mut v) => expanded.append(&mut v),
                    Err(()) => {
                        self.expansion_failed();
                        return Flow::Normal;
                    }
                }
            }
            if expanded.is_empty() {
                self.err(&format!("alias {}: empty expansion", first));
                self.status = 2;
                return Flow::Normal;
            }
            expanded.extend(words.drain(1..));
            words = expanded;
            alias_depth += 1;
            if alias_depth >= 16 {
                self.err("alias expansion loop");
                self.status = 2;
                return Flow::Normal;
            }
        }
        let name = words[0].clone();
        if self.xtrace {
            let mut line = String::from("+ ");
            line.push_str(&words.join(" "));
            write_str(2, &line);
            write_str(2, "\n");
        }
        // A readonly variable cannot be re-assigned even as a temporary
        // command prefix.  POSIX makes this fatal for a non-interactive
        // shell, which is what the oracle (dash) does.
        for (n, _) in &assigns {
            if self.is_readonly(n) {
                self.err(&format!("{}: is read only", n));
                self.status = 2;
                if !self.interactive {
                    return Flow::Exit(2);
                }
                return Flow::Normal;
            }
        }
        if let Some(body) = self.function_body(&name) {
            let saved_pos = self.positional.clone();
            let saved_vars = self.push_temp_assigns(&assigns);
            self.positional = words.iter().skip(1).cloned().collect();
            self.locals.push(Vec::new());
            let f = self.exec_command(&body);
            self.pop_local_frame();
            let status = self.status;
            self.positional = saved_pos;
            self.pop_temp_assigns(saved_vars);
            if let Some(code) = self.pending_fatal.take() {
                return Flow::Exit(code);
            }
            let ret = match f {
                Flow::Return(n) => n,
                Flow::Exit(n) => return Flow::Exit(n),
                _ => status,
            };
            self.status = ret;
            return Flow::Normal;
        }
        if let Some(id) = builtin_id(&name) {
            // POSIX regular builtins see assignment prefixes as temporary;
            // the builtin's own variable/cwd/umask changes persist.
            let saved_vars = self.push_temp_assigns(&assigns);
            let f = self.run_builtin(id, &words);
            let status = self.status;
            self.pop_temp_assigns(saved_vars);
            if let Some(code) = self.pending_fatal.take() {
                return Flow::Exit(code);
            }
            match f {
                Flow::Exit(n) => return Flow::Exit(n),
                Flow::Return(n) => return Flow::Return(n),
                Flow::Break(n) => return Flow::Break(n),
                Flow::Continue(n) => return Flow::Continue(n),
                Flow::Normal => {}
            }
            self.status = status;
            return Flow::Normal;
        }
        // External command: assignment prefixes only enter the child env.
        let simple = SimpleCmd {
            assigns: assigns
                .iter()
                .map(|(n, v)| {
                    let mut w = Word::new();
                    w.push(v, QMode::Single);
                    (n.clone(), w)
                })
                .collect(),
            words: s.words.clone(),
            redirs: Vec::new(),
        };
        let _ = &simple;
        let mut argv = words.clone();
        let env_prefixes: Vec<String> = assigns.iter().map(|(n, v)| format!("{}={}", n, v)).collect();
        let path = match self.find_in_path(&name) {
            Some(p) => p,
            None => {
                self.cmd_not_found(&name);
                self.status = 127;
                return Flow::Normal;
            }
        };
        let mut env = self.exported_env();
        for p in env_prefixes {
            let pn = p.split_once('=').map(|(n, _)| n).unwrap_or("");
            if let Some(pos) = env.iter().position(|e| e.split_once('=').map(|(n, _)| n) == Some(pn)) {
                env[pos] = p;
            } else {
                env.push(p);
            }
        }
        let mut args = vec![name.clone()];
        args.extend(argv.drain(1..));
        // `(pid, linux_child)`; Linux-ABI images cannot join a native pgrp
        // (spawn_linux gives them a fresh session), so they stay a plain
        // synchronous child.
        let spawned = match self.spawn_native(&path, &args, &env, -1, -1, -1) {
            Ok(pid) => Ok((pid, false)),
            Err(native_err) => match self.spawn_linux_child(&path, &args, &env, -1, -1, -1) {
                Ok(pid) => Ok((pid, true)),
                Err(linux_err) => Err(format!(
                    "{} (native: {}; linux: {})", name, native_err, linux_err
                )),
            },
        };
        match spawned {
            Ok((pid, false)) => {
                if self.job_control {
                    let _ = setpgid(pid as usize, pid as usize);
                    let idx = self.add_job(
                        vec![pid],
                        pid,
                        args.join(" "),
                        false,
                        false,
                    );
                    self.take_terminal(pid);
                    let status = self.wait_job(idx, true);
                    self.reclaim_terminal();
                    self.status = status;
                } else {
                    let r = sys_wait(pid);
                    self.status = if r < 0 { 127 } else { r as i32 };
                }
            }
            Ok((pid, true)) => {
                // No native pgrp/TIOCSPGRP for a foreign-ABI task; keep the
                // shell's group in the foreground and wait synchronously.
                let r = sys_wait(pid);
                self.status = if r < 0 { 127 } else { r as i32 };
            }
            Err(e) => {
                self.err(&e);
                self.status = 126;
            }
        }
        Flow::Normal
    }

    fn expansion_failed(&mut self) {
        let msg = self.exp_error.take().unwrap_or_else(|| "expansion failed".into());
        self.err(&msg);
        self.status = 1;
    }

    /// Apply assignment prefixes, keeping enough state to undo only those
    /// names.  Builtin/function side effects such as `cd`, `export` and
    /// `umask` must survive; a blanket Shell clone/restore would silently
    /// throw them away.
    fn push_temp_assigns(&mut self, assigns: &[(String, String)]) -> Vec<(String, Option<Var>)> {
        let mut saved = Vec::new();
        for (n, v) in assigns {
            let old = self
                .vars
                .iter()
                .find(|(name, _)| name == n)
                .map(|(_, var)| var.clone());
            saved.push((n.clone(), old));
            self.set_var(n, v);
        }
        saved
    }
    fn pop_temp_assigns(&mut self, saved: Vec<(String, Option<Var>)>) {
        for (n, old) in saved.into_iter().rev() {
            match old {
                Some(v) => {
                    if let Some(slot) = self.vars.iter_mut().find(|(name, _)| *name == n) {
                        slot.1 = v;
                    } else {
                        self.vars.push((n, v));
                    }
                }
                None => self.unset_var(&n),
            }
        }
    }

    /// Restore the variables declared `local` in the function call that is
    /// returning.  Dynamic scoping matches dash/POSIX shell practice.
    fn pop_local_frame(&mut self) {
        let Some(frame) = self.locals.pop() else {
            return;
        };
        for (n, old) in frame.into_iter().rev() {
            match old {
                Some(v) => {
                    if let Some(slot) = self.vars.iter_mut().find(|(name, _)| *name == n) {
                        slot.1 = v;
                    } else {
                        self.vars.push((n, v));
                    }
                }
                None => self.unset_var(&n),
            }
        }
    }

    fn cleanup_mark(&self) -> usize {
        self.cleanup.len()
    }
    fn cleanup_since(&mut self, mark: usize) {
        while self.cleanup.len() > mark {
            if let Some(p) = self.cleanup.pop() {
                sys_unlink(&p);
            }
        }
    }
}

struct ExtIo {
    stdin_fd: i32,
    stdout_fd: i32,
    stderr_fd: i32,
    extra: Vec<(i32, i32)>,
}

// ---------------------------------------------------------------------------
// builtins
// ---------------------------------------------------------------------------

fn sig_label(sig: usize) -> &'static str {
    match sig {
        SIGHUP => "Hangup",
        SIGINT => "Interrupt",
        SIGQUIT => "Quit",
        SIGKILL => "Killed",
        SIGTERM => "Terminated",
        SIGSTOP | SIGTSTP => "Stopped",
        SIGCONT => "Continued",
        SIGSEGV => "Segmentation fault",
        _ => "Signaled",
    }
}

fn parse_signal(s: &str) -> Option<usize> {
    let t = s.trim();
    let t = t.strip_prefix("SIG").unwrap_or(t);
    if let Ok(n) = t.parse::<usize>() {
        return if n <= 64 { Some(n) } else { None };
    }
    let up = t.to_ascii_uppercase();
    let sig = match up.as_str() {
        "HUP" => SIGHUP,
        "INT" => SIGINT,
        "QUIT" => SIGQUIT,
        "ILL" => 4,
        "TRAP" => 5,
        "ABRT" | "IOT" => 6,
        "BUS" => 7,
        "FPE" => 8,
        "KILL" => SIGKILL,
        "USR1" => SIGUSR1,
        "SEGV" => SIGSEGV,
        "PIPE" => 13,
        "ALRM" => 14,
        "TERM" => SIGTERM,
        "CHLD" | "CLD" => SIGCHLD,
        "CONT" => SIGCONT,
        "STOP" => SIGSTOP,
        "TSTP" => SIGTSTP,
        "TTIN" => SIGTTIN,
        "TTOU" => SIGTTOU,
        "WINCH" => SIGWINCH,
        _ => return None,
    };
    Some(sig)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Builtin {
    Colon,
    Dot,
    Alias,
    Unalias,
    Break,
    Continue,
    Cd,
    Pwd,
    Echo,
    Printf,
    Export,
    Readonly,
    Local,
    Unset,
    Set,
    Shift,
    Test,
    Bracket,
    Eval,
    Exit,
    Return,
    Read,
    Getopts,
    Umask,
    Type,
    Command,
    Hash,
    Pushd,
    Popd,
    Dirs,
    Trap,
    Wait,
    Exec,
    History,
    Jobs,
    Fg,
    Bg,
    Kill,
    Disown,
    True,
    False,
    Help,
    Clear,
}

fn builtin_id(name: &str) -> Option<Builtin> {
    Some(match name {
        ":" => Builtin::Colon,
        "." => Builtin::Dot,
        "alias" => Builtin::Alias,
        "unalias" => Builtin::Unalias,
        "break" => Builtin::Break,
        "continue" => Builtin::Continue,
        "cd" => Builtin::Cd,
        "pwd" => Builtin::Pwd,
        "echo" => Builtin::Echo,
        "printf" => Builtin::Printf,
        "export" => Builtin::Export,
        "readonly" => Builtin::Readonly,
        "local" => Builtin::Local,
        "unset" => Builtin::Unset,
        "set" => Builtin::Set,
        "shift" => Builtin::Shift,
        "test" => Builtin::Test,
        "[" => Builtin::Bracket,
        "eval" => Builtin::Eval,
        "exit" => Builtin::Exit,
        "return" => Builtin::Return,
        "read" => Builtin::Read,
        "getopts" => Builtin::Getopts,
        "umask" => Builtin::Umask,
        "type" => Builtin::Type,
        "command" => Builtin::Command,
        "hash" => Builtin::Hash,
        "pushd" => Builtin::Pushd,
        "popd" => Builtin::Popd,
        "dirs" => Builtin::Dirs,
        "trap" => Builtin::Trap,
        "wait" => Builtin::Wait,
        "exec" => Builtin::Exec,
        "history" => Builtin::History,
        "jobs" => Builtin::Jobs,
        "fg" => Builtin::Fg,
        "bg" => Builtin::Bg,
        "kill" => Builtin::Kill,
        "disown" => Builtin::Disown,
        "true" => Builtin::True,
        "false" => Builtin::False,
        "help" => Builtin::Help,
        "clear" => Builtin::Clear,
        _ => return None,
    })
}

fn is_builtin_name(name: &str) -> bool {
    builtin_id(name).is_some()
}

/// Concise, honest help for every native builtin.  The top-level `help`
/// command derives its name list from this table; keep additions in
/// `builtin_id` and this table in sync.
const BUILTIN_DOCS: &[(&str, &str, &str)] = &[
    (":", ": [ARG...]", "do nothing and return success"),
    (".", ". FILE [ARG...]", "execute FILE in the current shell"),
    ("[", "[ EXPR ]", "test EXPR (same as test)"),
    ("alias", "alias [NAME[=VALUE]...]", "list aliases, or define/query NAME"),
    ("bg", "bg [%JOB]", "resume a stopped native job in the background"),
    ("break", "break [N]", "leave N enclosing loops (default 1)"),
    ("cd", "cd [DIR|-]", "change directory; no DIR is HOME, '-' is OLDPWD"),
    ("clear", "clear", "clear screen and scrollback (ANSI; safe on serial)"),
    ("command", "command [-v|-V] NAME...", "run NAME without functions; describe it with -v/-V"),
    ("continue", "continue [N]", "resume the Nth enclosing loop (default 1)"),
    ("dirs", "dirs", "print the directory stack"),
    ("disown", "disown [%JOB]", "stop reporting a job by name"),
    ("echo", "echo [-n] [ARG...]", "write arguments separated by spaces"),
    ("eval", "eval [ARG...]", "parse and execute the arguments as shell input"),
    ("exec", "exec [-a NAME] [COMMAND [ARG...]]", "replace this shell; redirections alone are applied"),
    ("exit", "exit [STATUS]", "exit the shell with STATUS or the last status"),
    ("export", "export [-p] [NAME[=VALUE]...]", "print or mark names for child environments"),
    ("false", "false", "return status 1"),
    ("fg", "fg [%JOB]", "move a native job to the foreground"),
    ("getopts", "getopts OPTSTRING NAME [ARG...]", "POSIX option parser using OPTIND/OPTARG"),
    ("hash", "hash [-r] [NAME...]", "show/clear the PATH cache; NAME resolves it now"),
    ("help", "help [NAME...]", "list builtins and PATH commands, or show NAME usage"),
    ("history", "history [-c|-w|-a|-r] [N]", "print history; -c clear, -w rewrite, -a append, -r reload"),
    ("jobs", "jobs [-l] [%JOB]", "list jobs; -l adds pids; %N, %+, %-, %prefix accepted"),
    ("kill", "kill [-s SIG|-SIG] PID|%JOB", "send a signal; -l lists signal names"),
    ("local", "local [NAME[=VALUE]...]", "declare function-local variables"),
    ("popd", "popd", "remove the top directory-stack entry and cd there"),
    ("printf", "printf FORMAT [ARG...]", "format %s %b %c %d %i %u %o %x %X with width/precision"),
    ("pushd", "pushd DIR", "push the current directory and cd to DIR"),
    ("pwd", "pwd", "print the logical current directory"),
    ("read", "read [-r] [NAME...]", "read one line into REPLY or NAME...; -r keeps backslashes"),
    ("readonly", "readonly [-p] [NAME[=VALUE]...]", "print or mark names read-only"),
    ("return", "return [STATUS]", "return from a function or sourced file"),
    ("set", "set [-eux] [+eux] [--] [ARG...]", "print variables, set positional parameters or shell flags"),
    ("shift", "shift [N]", "drop N positional parameters (default 1)"),
    ("test", "test EXPR", "file and string/numeric tests; -e -f -d -s -r -w -x"),
    ("trap", "trap [ACTION] EXIT | trap - EXIT", "set, print or clear the single EXIT trap"),
    ("true", "true", "return status 0"),
    ("type", "type [-a] [-p] NAME...", "show how NAME resolves; -a all matches, -p path only"),
    ("umask", "umask [MASK]", "print or set the shell's octal umask"),
    ("unalias", "unalias [-a] NAME...", "remove aliases; -a removes all"),
    ("unset", "unset [-v|-f] NAME...", "remove variables or functions"),
    ("wait", "wait [PID|%JOB]", "wait for a native job or child pid"),
];

/// Usage lines for common PATH programs.  The overview only prints a name if
/// it actually resolves through PATH, so this table can never advertise a
/// binary that is absent from the running image.
const EXTERNAL_DOCS: &[(&str, &str, &str)] = &[
    ("browser", "browser URL|FILE", "native graphical browser"),
    ("cat", "cat [FILE...]", "copy files to stdout; '-' reads stdin"),
    ("date", "date", "print the RTC wall-clock time"),
    ("df", "df", "show mounts and free space"),
    ("env", "env", "print the exported environment"),
    ("free", "free", "report physical-memory use"),
    ("grep", "grep PATTERN [FILE...]", "fixed-string search (no regular expressions)"),
    ("head", "head [-n N] [FILE...]", "print the first N lines (default 10)"),
    ("hostname", "hostname", "print /etc/hostname"),
    ("id", "id", "print uid/gid and resolved names"),
    ("ifconfig", "ifconfig", "report network interface state"),
    ("ping", "ping [-c N] [-s SIZE] [-W MS] [-i MS] [-6] HOST", "ICMP/ICMPv6 probe (numeric address, no resolver)"),
    ("ls", "ls [-a] [-l] [PATH...]", "list a directory (/bin/ls); -a dotfiles, -l size"),
    ("mount", "mount | mount SOURCE TARGET [ro]", "list or mount a filesystem"),
    ("ps", "ps", "list live tasks"),
    ("sh", "sh [-c COMMAND] [-i] [SCRIPT [ARG...]]", "this native POSIX-style shell"),
    ("sleep", "sleep SECONDS...", "sleep in 20 ms slices so signals stay responsive"),
    ("tail", "tail [-n N] [FILE...]", "print the final N lines from a 256 KiB window"),
    ("umount", "umount TARGET", "unmount TARGET"),
    ("uname", "uname", "print the FerrumOS identity"),
    ("uptime", "uptime", "print uptime and task count"),
    ("wc", "wc [FILE...]", "count lines, words and bytes"),
    ("whoami", "whoami", "print the effective user name"),
];

/// Bound the builtin `help` listing so a hostile PATH cannot make one help
/// invocation allocate and print without limit.
const HELP_MAX_COMMANDS: usize = 96;

fn help_push_unique(out: &mut Vec<String>, name: &str) {
    if !out.iter().any(|n| n == name) {
        out.push(name.to_string());
    }
}

/// Print a `  a b c` list wrapped at 78 columns.  Names are ASCII in current
/// images; the byte count is therefore the display width.
fn help_write_list(title: &str, names: &[String]) {
    write_str(1, title);
    write_str(1, "\n");
    let mut line = String::from("  ");
    for name in names {
        let sep = if line.len() > 2 { 1 } else { 0 };
        if line.len() + sep + name.len() > 78 {
            write_str(1, &line);
            write_str(1, "\n");
            line.clear();
            line.push_str("  ");
        }
        if line.len() > 2 {
            line.push(' ');
        }
        line.push_str(name);
    }
    if line.len() > 2 {
        write_str(1, &line);
        write_str(1, "\n");
    }
}

/// Resolve a uid through /etc/passwd for the default prompt.  Only called
/// once at interactive startup.  The authenticated euid wins over `USER`:
/// an inherited environment variable must not choose the prompt identity.
fn passwd_name_for_uid(uid: u32) -> Option<String> {
    let data = read_file("/etc/passwd").ok()?;
    for line in data.split(|&b| b == b'\n') {
        let mut fields = line.split(|&b| b == b':');
        let name = match fields.next() {
            Some(v) => v,
            None => continue,
        };
        if fields.next().is_none() {
            continue;
        }
        let id = match fields.next() {
            Some(v) => v,
            None => continue,
        };
        if id.is_empty() || !id.iter().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let mut value = 0u32;
        for &b in id {
            value = value.saturating_mul(10).saturating_add((b - b'0') as u32);
        }
        if value == uid {
            return Some(String::from_utf8_lossy(name).into_owned());
        }
    }
    None
}

fn configured_hostname() -> Option<String> {
    // The kernel UTS nodename is the single source of truth: it is loaded from
    // `/etc/hostname` at boot, then overridden by `/bin/settings`/the Settings
    // GUI and the bounded `netd` boot apply.
    let mut buf = [0u8; 64];
    if let Ok(n) = hostname_get(&mut buf) {
        if n > 0 {
            return Some(String::from_utf8_lossy(&buf[..n]).into_owned());
        }
    }
    let data = read_file("/etc/hostname").ok()?;
    let line = data.split(|&b| b == b'\n').next()?;
    let mut start = 0usize;
    let mut end = line.len();
    while start < end && (line[start] == b' ' || line[start] == b'\t' || line[start] == b'\r') {
        start += 1;
    }
    while end > start
        && (line[end - 1] == b' ' || line[end - 1] == b'\t' || line[end - 1] == b'\r')
    {
        end -= 1;
    }
    if end == start {
        return None;
    }
    Some(String::from_utf8_lossy(&line[start..end]).into_owned())
}

impl Shell {
    fn run_builtin(&mut self, id: Builtin, words: &[String]) -> Flow {
        let args = &words[1..];
        match id {
            Builtin::Colon | Builtin::True => {
                self.status = 0;
                Flow::Normal
            }
            Builtin::False => {
                self.status = 1;
                Flow::Normal
            }
            Builtin::Exit => {
                let n = if args.is_empty() {
                    self.status
                } else {
                    parse_status(&args[0]).unwrap_or(2)
                };
                Flow::Exit(n & 0xff)
            }
            Builtin::Return => {
                let n = if args.is_empty() {
                    self.status
                } else {
                    parse_status(&args[0]).unwrap_or(2)
                };
                Flow::Return(n & 0xff)
            }
            Builtin::Break => {
                let n = if args.is_empty() {
                    1
                } else {
                    args[0].parse::<usize>().unwrap_or(1).max(1)
                };
                Flow::Break(n)
            }
            Builtin::Continue => {
                let n = if args.is_empty() {
                    1
                } else {
                    args[0].parse::<usize>().unwrap_or(1).max(1)
                };
                Flow::Continue(n)
            }
            Builtin::Cd => {
                self.builtin_cd(args);
                Flow::Normal
            }
            Builtin::Pwd => {
                // POSIX `pwd` reports the logical directory (`$PWD`): that is
                // what the user typed, including through symlinks.  The kernel
                // cwd is tracked in parallel; if the two ever disagree (an
                // external `chdir`, or a directory that vanished) say so on
                // stderr rather than silently printing a path the shell is not
                // actually working in.  There is no `-P` yet.
                let mut buf = [0u8; 512];
                let k = sys_getcwd(&mut buf);
                if k > 0 && k as usize <= buf.len() {
                    if let Ok(kcwd) = core::str::from_utf8(&buf[..k as usize]) {
                        if kcwd != self.cwd {
                            write_str(2, "sh: pwd: kernel cwd ");
                            write_str(2, kcwd);
                            write_str(2, " != logical ");
                            write_str(2, &self.cwd);
                            write_str(2, "\n");
                        }
                    }
                }
                write_str(1, &self.cwd);
                write_str(1, "\n");
                self.status = 0;
                Flow::Normal
            }
            Builtin::Echo => {
                self.builtin_echo(args);
                Flow::Normal
            }
            Builtin::Printf => {
                self.status = self.builtin_printf(args);
                Flow::Normal
            }
            Builtin::Export => {
                self.builtin_export(args);
                Flow::Normal
            }
            Builtin::Readonly => {
                self.builtin_readonly(args);
                Flow::Normal
            }
            Builtin::Local => {
                self.builtin_local(args);
                Flow::Normal
            }
            Builtin::Alias => {
                self.builtin_alias(args);
                Flow::Normal
            }
            Builtin::Unalias => {
                self.builtin_unalias(args);
                Flow::Normal
            }
            Builtin::Getopts => {
                self.status = self.builtin_getopts(args);
                Flow::Normal
            }
            Builtin::Hash => {
                self.status = self.builtin_hash(args);
                Flow::Normal
            }
            Builtin::Pushd => {
                self.status = self.builtin_pushd(args);
                Flow::Normal
            }
            Builtin::Popd => {
                self.status = self.builtin_popd(args);
                Flow::Normal
            }
            Builtin::Dirs => {
                self.builtin_dirs(args);
                Flow::Normal
            }
            Builtin::Trap => {
                self.builtin_trap(args);
                Flow::Normal
            }
            Builtin::Unset => {
                let functions = args.first().map(|s| s.as_str()) == Some("-f");
                for a in args {
                    if *a == "-v" || *a == "-f" || *a == "--" {
                        continue;
                    }
                    if functions {
                        self.funcs.retain(|(n, _)| n != a);
                    } else if self.is_readonly(a) {
                        self.err(&format!("{}: is read only", a));
                        self.status = 2;
                        if !self.interactive {
                            self.pending_fatal = Some(2);
                        }
                        return Flow::Normal;
                    } else {
                        self.unset_var(a);
                    }
                }
                self.status = 0;
                Flow::Normal
            }
            Builtin::Set => {
                self.builtin_set(args);
                Flow::Normal
            }
            Builtin::Shift => {
                let n = if args.is_empty() {
                    1
                } else {
                    args[0].parse::<usize>().unwrap_or(1)
                };
                if n > self.positional.len() {
                    self.err("shift: count exceeds positional parameters");
                    self.status = 1;
                } else {
                    self.positional.drain(0..n);
                    self.status = 0;
                }
                Flow::Normal
            }
            Builtin::Test => {
                self.status = self.builtin_test(args);
                Flow::Normal
            }
            Builtin::Bracket => {
                let mut a: Vec<String> = args.to_vec();
                if a.last().map(|s| s.as_str()) != Some("]") {
                    self.err("[: missing ]");
                    self.status = 2;
                } else {
                    a.pop();
                    self.status = self.builtin_test(&a);
                }
                Flow::Normal
            }
            Builtin::Eval => {
                let src = args.join(" ");
                if src.trim().is_empty() {
                    self.status = 0;
                    return Flow::Normal;
                }
                self.exec_script(&src)
            }
            Builtin::Read => {
                self.status = self.builtin_read(args);
                Flow::Normal
            }
            Builtin::Umask => {
                if args.is_empty() {
                    let s = format!("{:04o}", self.umask);
                    write_str(1, &s);
                    write_str(1, "\n");
                    self.status = 0;
                } else {
                    match u32::from_str_radix(args[0].trim_start_matches('0'), 8) {
                        Ok(v) if v <= 0o777 => {
                            self.umask = v;
                            self.status = 0;
                        }
                        _ => {
                            self.err("umask: bad mask");
                            self.status = 1;
                        }
                    }
                }
                Flow::Normal
            }
            Builtin::Type => {
                self.builtin_type(args);
                Flow::Normal
            }
            Builtin::Command => self.builtin_command(args),
            Builtin::Wait => {
                self.builtin_wait(args);
                Flow::Normal
            }
            Builtin::Jobs => {
                self.builtin_jobs(args);
                Flow::Normal
            }
            Builtin::Fg => {
                self.builtin_fg(args);
                Flow::Normal
            }
            Builtin::Bg => {
                self.builtin_bg(args);
                Flow::Normal
            }
            Builtin::Kill => {
                self.builtin_kill(args);
                Flow::Normal
            }
            Builtin::Disown => {
                self.builtin_disown(args);
                Flow::Normal
            }
            Builtin::Dot => self.builtin_source(args),
            Builtin::Exec => self.builtin_exec(args),
            Builtin::History => self.builtin_history(args),
            Builtin::Help => {
                self.builtin_help(args);
                Flow::Normal
            }
            Builtin::Clear => {
                self.builtin_clear();
                Flow::Normal
            }
        }
    }

    /// Resolve NAME through PATH without touching the `hash` cache.  `help`
    /// must not change what `hash` reports.
    fn path_command(&self, name: &str) -> Option<String> {
        if name.contains('/') {
            let p = self.resolve(name);
            return if sys_stat(&p).is_some() { Some(p) } else { None };
        }
        let path = self.get_var("PATH").unwrap_or("/bin:/disk/bin").to_string();
        for dir in path.split(':') {
            let d = if dir.is_empty() { "." } else { dir };
            let candidate = if d == "." {
                format!("{}/{}", self.cwd, name)
            } else if d.starts_with('/') {
                format!("{}/{}", d.trim_end_matches('/'), name)
            } else {
                self.resolve(&format!("{}/{}", d, name))
            };
            if sys_stat(&candidate).is_some() {
                return Some(candidate);
            }
        }
        None
    }

    /// Executable names visible in PATH.  This scans one bounded readdir
    /// window (32 × 272-byte v2 `Dirent` = 8.5 KiB) per PATH directory, so a
    /// directory with more than 32 entries is a real but partial scan; the
    /// EXTERNAL_DOCS names are added independently when present so core
    /// utilities such as `ls` are always found.
    fn help_path_commands(&self) -> (Vec<String>, bool) {
        let mut out: Vec<String> = Vec::new();
        for (name, _, _) in EXTERNAL_DOCS {
            if self.path_command(name).is_some() {
                help_push_unique(&mut out, name);
            }
        }
        let path = self.get_var("PATH").unwrap_or("/bin:/disk/bin").to_string();
        for dir in path.split(':') {
            let d = if dir.is_empty() { "." } else { dir };
            let dir_path = if d == "." {
                self.cwd.clone()
            } else if d.starts_with('/') {
                d.to_string()
            } else {
                self.resolve(d)
            };
            let mut ents = [const { DirEnt::zeroed() }; 32];
            let n = sys_readdir(&dir_path, &mut ents);
            if n <= 0 {
                continue;
            }
            for e in &ents[..n as usize] {
                let name = e.name();
                if name.is_empty()
                    || name == b"."
                    || name == b".."
                    || name[0] == b'.'
                    || e.kind != 0
                {
                    continue;
                }
                let name = String::from_utf8_lossy(name).into_owned();
                help_push_unique(&mut out, &name);
                if out.len() >= HELP_MAX_COMMANDS {
                    out.sort();
                    return (out, true);
                }
            }
        }
        out.sort();
        (out, false)
    }

    fn help_overview(&mut self) {
        let builtins: Vec<String> = BUILTIN_DOCS
            .iter()
            .map(|(name, _, _)| (*name).to_string())
            .collect();
        write_str(1, "FerrumOS sh help\n");
        help_write_list(&format!("Builtins ({}):", builtins.len()), &builtins);
        let (commands, truncated) = self.help_path_commands();
        help_write_list(
            &format!("External commands in PATH ({}):", commands.len()),
            &commands,
        );
        if truncated {
            write_str(
                1,
                "  (bounded scan; 'type NAME' searches every PATH component)\n",
            );
        }
        write_str(
            1,
            "Prompt: PS1 default 'ferrum:\\u@\\h:\\w\\$ ' = user@host:cwd and #/$;\n",
        );
        write_str(
            1,
            "  \\u=user \\h=host \\w=cwd \\W=basename \\$=#/$ \\?=last status.\n",
        );
        write_str(
            1,
            "Run 'help NAME' for one command; 'type NAME' shows how a name resolves.\n",
        );
        self.status = 0;
    }

    /// Print help for one name.  Returns false when the name is neither a
    /// builtin nor a command visible through PATH.
    fn help_one(&mut self, name: &str) -> bool {
        if let Some((_, usage, desc)) = BUILTIN_DOCS.iter().find(|(n, _, _)| *n == name) {
            write_str(1, &format!("{}: {}\n  {}\n", name, usage, desc));
            return true;
        }
        if let Some((_, usage, desc)) = EXTERNAL_DOCS.iter().find(|(n, _, _)| *n == name) {
            if let Some(path) = self.path_command(name) {
                write_str(
                    1,
                    &format!("{}: {}\n  {} (external: {})\n", name, usage, desc, path),
                );
                return true;
            }
        }
        if let Some(value) = self.alias_value(name) {
            let value = value.to_string();
            write_str(
                1,
                &format!("{} is an alias for '{}'\n", name, value.replace('\'', "'\\''")),
            );
            return true;
        }
        if self.is_function(name) {
            write_str(
                1,
                &format!(
                    "{} is a shell function (help does not print function bodies)\n",
                    name
                ),
            );
            return true;
        }
        if let Some(path) = self.path_command(name) {
            write_str(
                1,
                &format!(
                    "{} is an external command at {}\n  No concise usage is built in; run it without arguments or see docs/USERLAND.md.\n",
                    name, path
                ),
            );
            return true;
        }
        self.err(&format!("help: {}: no such builtin or PATH command", name));
        false
    }

    fn builtin_help(&mut self, args: &[String]) {
        if args.is_empty() {
            self.help_overview();
            return;
        }
        let mut status = 0;
        for name in args {
            if name == "--" {
                continue;
            }
            if !self.help_one(name) {
                status = 1;
            }
        }
        self.status = status;
    }

    /// ANSI clear + home + erase-saved-lines.  The kernel's ANSI console
    /// implements H/2J/3J; its serial mirror drops escape sequences, so a
    /// serial console sees no garbage and simply keeps its scrollback.
    fn builtin_clear(&mut self) {
        let seq = "\x1b[H\x1b[2J\x1b[3J";
        let n = write_all(1, seq.as_bytes());
        self.status = if n == seq.len() { 0 } else { 1 };
    }

    fn cmd_not_found(&mut self, name: &str) {
        self.err(&format!("{}: not found", name));
        if self.interactive {
            self.err("hint: run 'help' for builtins and PATH commands, or 'type NAME' to search");
        }
    }

    fn cd_to(&mut self, target: &str) -> i32 {
        let new = self.resolve(target);
        match sys_stat(&new) {
            Some(st) if st.kind == 1 => {
                // Move the kernel cwd as well as the logical one.  Every child
                // this shell spawns inherits it, so a relative operand it
                // passes to a tool resolves against the directory the user
                // sees.  The logical path is still what `-`, `CDPATH`,
                // `pushd`/`popd` and prompt `\w` use.
                if !sys_chdir(&new) {
                    // The kernel refused a directory the shell just stat'ed
                    // (for example a concurrent unlink).  Report it and keep
                    // the previous directory rather than claiming success.
                    self.err(&format!("cd: {}: cannot change directory", target));
                    self.status = 2;
                    return 2;
                }
                self.oldpwd = self.cwd.clone();
                self.cwd = new;
                self.set_var("OLDPWD", &self.oldpwd.clone());
                self.set_var("PWD", &self.cwd.clone());
                self.path_cache.clear();
                self.status = 0;
                0
            }
            _ => {
                self.err(&format!("cd: {}: no such directory", target));
                self.status = 2;
                2
            }
        }
    }

    fn builtin_cd(&mut self, args: &[String]) {
        let mut print = false;
        let mut target = if args.is_empty() {
            self.get_var("HOME").unwrap_or("/").to_string()
        } else if args[0] == "-" {
            print = true;
            self.oldpwd.clone()
        } else {
            args[0].clone()
        };
        // POSIX CDPATH: a relative operand is searched in each CDPATH
        // component before the current directory.
        let mut used_cdpath = false;
        if !target.starts_with('/')
            && target != "."
            && target != ".."
            && !target.starts_with("./")
            && !target.starts_with("../")
        {
            if let Some(cdpath) = self.get_var("CDPATH").map(|s| s.to_string()) {
                for part in cdpath.split(':') {
                    let candidate = if part.is_empty() {
                        target.clone()
                    } else {
                        format!("{}/{}", part, target)
                    };
                    let full = self.resolve(&candidate);
                    if sys_stat(&full).map(|st| st.kind == 1).unwrap_or(false) {
                        target = candidate;
                        used_cdpath = true;
                        break;
                    }
                }
            }
        }
        let code = self.cd_to(&target);
        if code == 0 {
            if print || (used_cdpath && target != ".") {
                write_str(1, &self.cwd);
                write_str(1, "\n");
            }
            self.status = 0;
        }
    }

    fn builtin_echo(&mut self, args: &[String]) {
        let mut newline = true;
        let mut i = 0;
        if !args.is_empty() && args[0] == "-n" {
            newline = false;
            i = 1;
        }
        let mut out = String::new();
        let mut first = true;
        for a in &args[i..] {
            if !first {
                out.push(' ');
            }
            first = false;
            out.push_str(a);
        }
        let (text, stop) = echo_escapes(&out, !newline);
        write_str(1, &text);
        if newline && !stop {
            write_str(1, "\n");
        }
        self.status = 0;
    }

    fn builtin_export(&mut self, args: &[String]) {
        if args.is_empty() {
            let mut lines: Vec<String> = Vec::new();
            for (n, v) in &self.vars {
                if v.exported {
                    lines.push(format!("export {}={}", n, quote_value(&v.value)));
                }
            }
            lines.sort();
            for l in lines {
                write_str(1, &l);
                write_str(1, "\n");
            }
            self.status = 0;
            return;
        }
        let mut status = 0;
        for a in args {
            if a == "-p" {
                continue;
            }
            if let Some((n, v)) = a.split_once('=') {
                if !is_valid_name(n) {
                    self.err(&format!("export: {}: bad name", a));
                    status = 1;
                    continue;
                }
                if !self.assign_var(n, v) {
                    return;
                }
                if let Some(var) = self.var_mut(n) {
                    var.exported = true;
                }
            } else if is_valid_name(a) {
                if self.get_var(a).is_none() {
                    self.set_var(a, "");
                }
                if let Some(var) = self.var_mut(a) {
                    var.exported = true;
                }
            } else {
                self.err(&format!("export: {}: bad name", a));
                status = 1;
            }
        }
        self.status = status;
    }

    fn builtin_readonly(&mut self, args: &[String]) {
        if args.is_empty() {
            let mut lines: Vec<String> = Vec::new();
            for (n, v) in &self.vars {
                if v.readonly {
                    lines.push(format!("readonly {}='{}'", n, v.value.replace('\'', "'\\''")));
                }
            }
            lines.sort();
            for l in lines {
                write_str(1, &l);
                write_str(1, "\n");
            }
            self.status = 0;
            return;
        }
        for a in args {
            if a == "-p" {
                continue;
            }
            let (name, value) = match a.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (a.as_str(), None),
            };
            if !is_valid_name(name) {
                self.err(&format!("readonly: {}: bad name", a));
                self.status = 1;
                continue;
            }
            if let Some(v) = value {
                if !self.assign_var(name, v) {
                    return;
                }
            } else if self.get_var(name).is_none() {
                self.set_var(name, "");
            }
            if let Some(var) = self.var_mut(name) {
                var.readonly = true;
            }
        }
        self.status = 0;
    }

    fn builtin_local(&mut self, args: &[String]) {
        if self.locals.is_empty() {
            self.err("local: not in a function");
            self.status = 2;
            return;
        }
        if args.is_empty() {
            self.status = 0;
            return;
        }
        let frame = self.locals.len() - 1;
        for a in args {
            if a == "--" {
                continue;
            }
            let (name, value) = match a.split_once('=') {
                Some((n, v)) => (n, v),
                None => (a.as_str(), ""),
            };
            if !is_valid_name(name) {
                self.err(&format!("local: {}: bad name", a));
                self.status = 1;
                return;
            }
            let already = self.locals[frame].iter().any(|(n, _)| n == name);
            if !already {
                let old = self
                    .vars
                    .iter()
                    .find(|(n, _)| n == name)
                    .map(|(_, v)| v.clone());
                self.locals[frame].push((name.to_string(), old));
            }
            if self.is_readonly(name) {
                self.err(&format!("{}: is read only", name));
                self.status = 2;
                if !self.interactive {
                    self.pending_fatal = Some(2);
                }
                return;
            }
            self.set_var(name, value);
        }
        self.status = 0;
    }

    fn builtin_alias(&mut self, args: &[String]) {
        if args.is_empty() {
            let mut entries = self.aliases.clone();
            entries.sort();
            for (n, v) in entries {
                write_str(1, &format!("{}='{}'\n", n, v.replace('\'', "'\\''")));
            }
            self.status = 0;
            return;
        }
        let mut status = 0;
        for a in args {
            if let Some((name, value)) = a.split_once('=') {
                if !valid_alias_name(name) {
                    self.err(&format!("alias: {}: bad name", name));
                    status = 1;
                    continue;
                }
                if let Some(slot) = self.aliases.iter_mut().find(|(n, _)| n == name) {
                    slot.1 = value.to_string();
                } else {
                    self.aliases.push((name.to_string(), value.to_string()));
                }
            } else if let Some((_, v)) = self.aliases.iter().find(|(n, _)| n == a) {
                let v = v.clone();
                write_str(1, &format!("{}='{}'\n", a, v.replace('\'', "'\\''")));
            } else {
                self.err(&format!("alias: {}: not found", a));
                status = 1;
            }
        }
        self.status = status;
    }

    fn builtin_unalias(&mut self, args: &[String]) {
        if args.is_empty() {
            self.err("unalias: usage: unalias [-a] name...");
            self.status = 2;
            return;
        }
        if args.iter().any(|a| a == "-a") {
            self.aliases.clear();
            self.status = 0;
            return;
        }
        let mut status = 0;
        for a in args {
            if a == "--" {
                continue;
            }
            let before = self.aliases.len();
            self.aliases.retain(|(n, _)| n != a);
            if self.aliases.len() == before {
                self.err(&format!("unalias: {}: not found", a));
                status = 1;
            }
        }
        self.status = status;
    }

    fn builtin_getopts(&mut self, args: &[String]) -> i32 {
        if args.len() < 2 {
            self.err("getopts: usage: getopts optstring name [arg...]");
            return 2;
        }
        let optstring = args[0].clone();
        let name = args[1].clone();
        if !is_valid_name(&name) {
            self.err(&format!("getopts: {}: bad variable name", name));
            return 2;
        }
        if self.is_readonly(&name) {
            self.err(&format!("{}: is read only", name));
            self.status = 2;
            if !self.interactive {
                self.pending_fatal = Some(2);
            }
            return 2;
        }
        let silent = optstring.starts_with(':');
        let opts = if silent { &optstring[1..] } else { &optstring[..] };
        let argv: Vec<String> = if args.len() > 2 {
            args[2..].to_vec()
        } else {
            self.positional.clone()
        };
        let mut optind = self
            .get_var("OPTIND")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(1)
            .max(1);
        if optind != self.getopts_optind {
            self.getopts_pos = 0;
            self.getopts_optind = optind;
        }
        loop {
            if optind > argv.len() {
                self.set_var("OPTIND", &optind.to_string());
                return 1;
            }
            let arg = argv[optind - 1].clone();
            if self.getopts_pos == 0 {
                if arg == "--" {
                    optind += 1;
                    self.set_var("OPTIND", &optind.to_string());
                    return 1;
                }
                if arg.len() < 2 || !arg.starts_with('-') {
                    return 1;
                }
                self.getopts_pos = 1;
            }
            if self.getopts_pos >= arg.len() {
                optind += 1;
                self.getopts_pos = 0;
                self.set_var("OPTIND", &optind.to_string());
                self.getopts_optind = optind;
                continue;
            }
            let c = arg.as_bytes()[self.getopts_pos] as char;
            self.getopts_pos += 1;
            let bytes = opts.as_bytes();
            let mut found: Option<usize> = None;
            let mut k = 0usize;
            while k < bytes.len() {
                if bytes[k] as char == c {
                    found = Some(k);
                    break;
                }
                k += 1;
            }
            let Some(idx) = found else {
                self.set_var(&name, "?");
                self.vars.retain(|(n, _)| n != "OPTARG");
                if silent {
                    self.set_var("OPTARG", &c.to_string());
                } else {
                    self.err(&format!("Illegal option -{}", c));
                }
                if self.getopts_pos >= arg.len() {
                    optind += 1;
                    self.getopts_pos = 0;
                }
                self.set_var("OPTIND", &optind.to_string());
                self.getopts_optind = optind;
                return 0;
            };
            let needs_arg = idx + 1 < bytes.len() && bytes[idx + 1] == b':';
            if !needs_arg {
                self.set_var(&name, &c.to_string());
                if self.getopts_pos >= arg.len() {
                    optind += 1;
                    self.getopts_pos = 0;
                }
                self.set_var("OPTIND", &optind.to_string());
                self.getopts_optind = optind;
                return 0;
            }
            let value = if self.getopts_pos < arg.len() {
                let v = arg[self.getopts_pos..].to_string();
                self.getopts_pos = 0;
                optind += 1;
                Some(v)
            } else if optind < argv.len() {
                let v = argv[optind].clone();
                self.getopts_pos = 0;
                optind += 2;
                Some(v)
            } else {
                self.getopts_pos = 0;
                optind += 1;
                None
            };
            match value {
                Some(v) => {
                    self.set_var(&name, &c.to_string());
                    self.set_var("OPTARG", &v);
                }
                None => {
                    self.vars.retain(|(n, _)| n != "OPTARG");
                    if silent {
                        self.set_var(&name, ":");
                        self.set_var("OPTARG", &c.to_string());
                    } else {
                        self.set_var(&name, "?");
                        self.err(&format!("No arg for -{} option", c));
                    }
                }
            }
            self.set_var("OPTIND", &optind.to_string());
            self.getopts_optind = optind;
            return 0;
        }
    }

    fn builtin_hash(&mut self, args: &[String]) -> i32 {
        if args.is_empty() {
            let mut entries = self.path_cache.clone();
            entries.sort();
            for (n, p) in entries {
                write_str(1, &format!("{} {}\n", n, p));
            }
            return 0;
        }
        let mut status = 0;
        for a in args {
            if a == "-r" {
                self.path_cache.clear();
                continue;
            }
            if a.starts_with('-') && a.len() > 1 {
                self.err(&format!("hash: unknown option {}", a));
                status = 2;
                continue;
            }
            match self.find_in_path(a) {
                Some(_) => {}
                None => {
                    self.err(&format!("hash: {}: not found", a));
                    status = 1;
                }
            }
        }
        status
    }

    fn print_dirs(&self) {
        let mut out = self.cwd.clone();
        for d in &self.dir_stack {
            out.push(' ');
            out.push_str(d);
        }
        write_str(1, &out);
        write_str(1, "\n");
    }

    fn builtin_pushd(&mut self, args: &[String]) -> i32 {
        if args.is_empty() {
            if self.dir_stack.is_empty() {
                self.print_dirs();
                return 0;
            }
            let top = self.dir_stack.remove(0);
            self.dir_stack.insert(0, self.cwd.clone());
            return self.cd_to(&top);
        }
        if args.len() != 1 {
            self.err("pushd: usage: pushd [dir]");
            return 2;
        }
        self.dir_stack.insert(0, self.cwd.clone());
        let r = self.cd_to(&args[0]);
        if r != 0 {
            self.dir_stack.remove(0);
            return r;
        }
        self.print_dirs();
        0
    }

    fn builtin_popd(&mut self, args: &[String]) -> i32 {
        if !args.is_empty() {
            self.err("popd: takes no arguments");
            return 2;
        }
        if self.dir_stack.is_empty() {
            self.err("popd: directory stack empty");
            return 1;
        }
        let target = self.dir_stack.remove(0);
        let r = self.cd_to(&target);
        if r == 0 {
            self.print_dirs();
        }
        r
    }

    fn builtin_dirs(&mut self, args: &[String]) {
        if !args.is_empty() && args[0] != "-p" && args[0] != "-v" {
            self.err("dirs: usage: dirs [-p|-v]");
            self.status = 2;
            return;
        }
        self.print_dirs();
        self.status = 0;
    }

    fn builtin_trap(&mut self, args: &[String]) {        if args.is_empty() {
            if let Some(t) = self.exit_trap.clone() {
                write_str(1, &format!("trap -- '{}' EXIT\n", t.replace('\'', "'\\''")));
            }
            self.status = 0;
            return;
        }
        let action = args[0].clone();
        if args.len() < 2 {
            self.err("trap: usage: trap [action] signal...");
            self.status = 2;
            return;
        }
        let mut status = 0;
        for sig in &args[1..] {
            let up = sig.to_ascii_uppercase();
            if up == "EXIT" || up == "0" {
                if action == "-" {
                    self.exit_trap = None;
                } else {
                    self.exit_trap = Some(action.clone());
                }
            } else {
                self.err(&format!(
                    "trap: {}: only EXIT is supported by the native shell",
                    sig
                ));
                status = 1;
            }
        }
        self.status = status;
    }

    /// Run the single EXIT trap at real shell termination.  The trap action
    /// inherits the current status unless it explicitly calls `exit`.
    fn run_exit_trap(&mut self) {
        let Some(src) = self.exit_trap.take() else {
            return;
        };
        let saved = self.status;
        let flow = self.exec_script(&src);
        if let Flow::Exit(n) = flow {
            self.status = n;
        } else {
            self.status = saved;
        }
    }

    fn builtin_set(&mut self, args: &[String]) {
        if args.is_empty() {
            let mut lines: Vec<String> = Vec::new();
            for (n, v) in &self.vars {
                lines.push(format!("{}={}", n, quote_value(&v.value)));
            }
            lines.sort();
            for l in lines {
                write_str(1, &l);
                write_str(1, "\n");
            }
            self.status = 0;
            return;
        }
        let mut i = 0;
        let mut end_opts = false;
        let mut positional: Option<Vec<String>> = None;
        while i < args.len() {
            let a = &args[i];
            if !end_opts && a == "--" {
                end_opts = true;
                i += 1;
                continue;
            }
            if !end_opts && a.starts_with('-') && a.len() > 1 {
                for c in a[1..].chars() {
                    match c {
                        'e' => self.exit_on_error = true,
                        'x' => self.xtrace = true,
                        'u' => self.nounset = true,
                        'a' => {}
                        _ => {
                            self.err(&format!("set: unknown option -{}", c));
                            self.status = 2;
                            return;
                        }
                    }
                }
                i += 1;
                continue;
            }
            if !end_opts && a.starts_with('+') && a.len() > 1 {
                for c in a[1..].chars() {
                    match c {
                        'e' => self.exit_on_error = false,
                        'x' => self.xtrace = false,
                        'u' => self.nounset = false,
                        'a' => {}
                        _ => {
                            self.err(&format!("set: unknown option +{}", c));
                            self.status = 2;
                            return;
                        }
                    }
                }
                i += 1;
                continue;
            }
            positional = Some(args[i..].to_vec());
            break;
        }
        if let Some(p) = positional {
            self.positional = p;
        }
        self.status = 0;
    }

    fn builtin_read(&mut self, args: &[String]) -> i32 {
        let mut raw_mode = false;
        let mut i = 0;
        while i < args.len() && args[i].starts_with('-') && args[i].len() > 1 {
            if args[i] == "-r" {
                raw_mode = true;
                i += 1;
            } else if args[i] == "--" {
                i += 1;
                break;
            } else {
                self.err(&format!("read: unknown option {}", args[i]));
                return 2;
            }
        }
        let names: Vec<String> = args[i..].to_vec();
        let mut line = String::new();
        let mut byte = [0u8; 1];
        let mut eof = false;
        loop {
            let n = raw_read(0, &mut byte);
            if n < 0 {
                if n == EINTR {
                    continue;
                }
                eof = true;
                break;
            }
            if n == 0 {
                eof = true;
                break;
            }
            let c = byte[0];
            if c == b'\n' {
                break;
            }
            if c == b'\\' && !raw_mode {
                let n2 = raw_read(0, &mut byte);
                if n2 <= 0 {
                    eof = true;
                    break;
                }
                if byte[0] == b'\n' {
                    continue;
                }
                line.push(byte[0] as char);
                continue;
            }
            line.push(c as char);
        }
        let fields = split_ifs_fields(&line, &self.ifs());
        if names.is_empty() {
            if !self.assign_var("REPLY", &line) {
                return 2;
            }
        } else {
            for (idx, name) in names.iter().enumerate() {
                if idx + 1 == names.len() {
                    let rest = fields[idx.min(fields.len())..].join(" ");
                    if !self.assign_var(name, &rest) {
                        return 2;
                    }
                } else {
                    let v = fields.get(idx).cloned().unwrap_or_default();
                    if !self.assign_var(name, &v) {
                        return 2;
                    }
                }
            }
        }
        if eof && line.is_empty() {
            1
        } else {
            0
        }
    }

    /// POSIX `exec`: replace this process image in place.  Redirections and
    /// temporary assignments have already been applied by the caller.  On
    /// success `SYS_EXEC` never returns; on failure the shell stays alive.
    fn builtin_exec(&mut self, args: &[String]) -> Flow {
        if args.is_empty() {
            // `exec` with only redirections keeps the shell and succeeds.
            self.status = 0;
            return Flow::Normal;
        }
        // Minimal POSIX `exec -a NAME COMMAND ...` argv[0] override.
        let mut argv0: Option<&str> = None;
        let mut idx = 0usize;
        if args[0] == "-a" && args.len() >= 3 {
            argv0 = Some(args[1].as_str());
            idx = 2;
        }
        let name = args[idx].clone();
        if is_builtin_name(&name) || self.is_function(&name) {
            self.err(&format!("exec: {}: builtin or function cannot replace the shell", name));
            self.status = 126;
            return Flow::Normal;
        }
        let path = match self.find_in_path(&name) {
            Some(p) => p,
            None => {
                self.cmd_not_found(&name);
                self.status = 127;
                return Flow::Normal;
            }
        };
        let mut argv: Vec<String> = Vec::new();
        argv.push(argv0.map(|s| s.to_string()).unwrap_or_else(|| name.clone()));
        for a in &args[idx + 1..] {
            argv.push(a.clone());
        }
        let env = self.exported_env();
        let mut av: Vec<ExecString> = Vec::new();
        for a in &argv {
            av.push(ExecString {
                ptr: a.as_ptr() as usize,
                len: a.len(),
            });
        }
        let mut ev: Vec<ExecString> = Vec::new();
        for e in &env {
            ev.push(ExecString {
                ptr: e.as_ptr() as usize,
                len: e.len(),
            });
        }
        let rc = exec(path.as_bytes(), &av, &ev);
        // SYS_EXEC returns only on failure; the old image is still intact.
        self.err(&format!("exec: {}: cannot execute ({})", name, rc));
        self.status = 126;
        Flow::Normal
    }

    /// Resolve the authenticated user and configured hostname once at
    /// interactive startup.  `/etc/passwd` for the live euid and
    /// `/etc/hostname` are authoritative; an inherited USER/HOSTNAME value is
    /// only a last-resort fallback when those files are unreadable, so an
    /// untrusted environment cannot spoof the prompt identity.  PS1 itself
    /// remains a normal override.
    fn init_prompt(&mut self) {
        if self.get_var("PS1").is_none() {
            self.set_var("PS1", DEFAULT_PS1);
        }
        if self.prompt_user.is_empty() {
            let uid = getuid();
            self.prompt_user = if uid == 0 {
                String::from("root")
            } else {
                passwd_name_for_uid(uid).unwrap_or_else(|| {
                    let env = self.get_var("USER").filter(|u| !u.is_empty());
                    match env {
                        Some(user) => user.to_string(),
                        None => format!("uid{}", Dec(uid as i64)),
                    }
                })
            };
        }
        if self.prompt_host.is_empty() {
            self.prompt_host = configured_hostname()
                .or_else(|| {
                    self.get_var("HOSTNAME")
                        .filter(|h| !h.is_empty())
                        .map(|h| h.to_string())
                })
                .unwrap_or_else(|| String::from("ferrum"));
        }
    }

    /// Expand the interactive PS1 prompt.  Supported escapes: \u \h \H \w
    /// \W \$ \! \# \? \n \s \v \\ and the non-printing markers \[ \].
    /// Unsupported escapes are left literal.  No PS2 continuation prompt.
    fn expand_prompt(&self) -> String {
        let raw = self.get_var("PS1").unwrap_or(DEFAULT_PS1).to_string();
        let bytes = raw.as_bytes();
        let mut out = String::new();
        let mut i = 0usize;
        let next_hist = self.hist_count + 1;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 1;
                match bytes[i] {
                    b'u' => {
                        let user = self.prompt_user.as_str();
                        out.push_str(if user.is_empty() { "root" } else { user });
                    }
                    b'h' | b'H' => {
                        let host = self.prompt_host.as_str();
                        out.push_str(if host.is_empty() { "ferrum" } else { host });
                    }
                    b'w' => {
                        let cwd = self.cwd.as_str();
                        let home = self.get_var("HOME").unwrap_or("");
                        if !home.is_empty()
                            && (cwd == home || cwd.starts_with(&format!("{}/", home)))
                        {
                            out.push('~');
                            out.push_str(&cwd[home.len()..]);
                        } else {
                            out.push_str(cwd);
                        }
                    }
                    b'W' => {
                        let base = self.cwd.rsplit('/').next().unwrap_or(self.cwd.as_str());
                        out.push_str(if base.is_empty() { "/" } else { base });
                    }
                    b'$' => {
                        out.push(if getuid() == 0 { '#' } else { '$' });
                    }
                    b'!' | b'#' => {
                        out.push_str(&format!("{}", Dec(next_hist as i64)));
                    }
                    b'?' => {
                        out.push_str(&format!("{}", Dec(self.status as i64)));
                    }
                    b'n' => out.push('\n'),
                    b's' => out.push_str("sh"),
                    b'v' => out.push_str("0.1"),
                    b'\\' => out.push('\\'),
                    b'[' | b']' => {}
                    other => {
                        out.push('\\');
                        out.push(other as char);
                    }
                }
                i += 1;
            } else {
                out.push(bytes[i] as char);
                i += 1;
            }
        }
        out
    }

    fn hist_size_limit(&self) -> usize {
        self.get_var("HISTSIZE")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(1000)
            .min(HIST_LINES_MAX)
    }

    fn hist_file_limit(&self) -> usize {
        self.get_var("HISTFILESIZE")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or_else(|| self.hist_size_limit())
            .min(HIST_LINES_MAX)
    }

    fn truncate_history_line(line: &str) -> &str {
        if line.len() <= LINE_MAX {
            return line;
        }
        let mut end = LINE_MAX;
        while end > 0 && !line.is_char_boundary(end) {
            end -= 1;
        }
        &line[..end]
    }

    fn hist_candidates(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Some(hf) = self.get_var("HISTFILE") {
            // An explicitly empty HISTFILE disables file history, matching
            // the common shell convention.  An unset HISTFILE uses HOME.
            if hf.is_empty() {
                return out;
            }
            out.push(hf.to_string());
        }
        let home = self.get_var("HOME").unwrap_or("").trim_end_matches('/');
        if !home.is_empty() {
            let p = format!("{}/.sh_history", home);
            if !out.contains(&p) {
                out.push(p);
            }
        } else if self.get_var("HOME").is_some() {
            if !out.contains(&"/.sh_history".to_string()) {
                out.push("/.sh_history".to_string());
            }
        }
        for p in ["/disk/.sh_history", "/tmp/.sh_history"] {
            if !out.iter().any(|q| q == p) {
                out.push(p.to_string());
            }
        }
        out
    }

    fn hist_probe(path: &str) -> bool {
        let fd = open(
            path.as_bytes(),
            O_WRONLY | O_CREAT | O_APPEND,
        );
        if fd < 0 {
            return false;
        }
        close(fd as usize);
        true
    }

    /// Resolve a writable history path once.  A home path that exists but is
    /// read-only (the common `/` initrd case) falls through to `/disk` and
    /// then `/tmp`; if nothing is writable, history stays in memory only.
    fn history_path(&mut self) -> Option<String> {
        if let Some(p) = &self.hist_file {
            return Some(p.clone());
        }
        for candidate in self.hist_candidates() {
            if Self::hist_probe(&candidate) {
                self.hist_file = Some(candidate.clone());
                return Some(candidate);
            }
        }
        None
    }

    fn push_history_line(&mut self, line: &str) {
        let max = self.hist_size_limit();
        if max == 0 {
            return;
        }
        let line = Self::truncate_history_line(line);
        self.hist_count = self.hist_count.saturating_add(1);
        self.history.push((self.hist_count, line.to_string()));
        while self.history.len() > max {
            self.history.remove(0);
            self.hist_persisted = self.hist_persisted.saturating_sub(1);
        }
    }

    fn hist_load_file(&mut self, path: &str, append: bool) -> Result<(), &'static str> {
        let data = read_file(path)?;
        let text = String::from_utf8_lossy(&data);
        let mut lines: Vec<&str> = Vec::new();
        for raw in text.split('\n') {
            let line = raw.strip_suffix('\r').unwrap_or(raw);
            if !line.is_empty() && line.len() <= LINE_MAX {
                lines.push(line);
            }
        }
        if !append {
            self.history.clear();
            self.hist_count = 0;
        }
        let limit = self.hist_file_limit();
        let start = lines.len().saturating_sub(limit);
        for line in &lines[start..] {
            self.push_history_line(line);
        }
        Ok(())
    }

    fn hist_serialize(&self, max_lines: usize, max_bytes: usize) -> String {
        if max_lines == 0 || max_bytes == 0 {
            return String::new();
        }
        let start = self.history.len().saturating_sub(max_lines);
        let mut chosen: Vec<&str> = Vec::new();
        let mut bytes = 0usize;
        for (_, cmd) in self.history[start..].iter().rev() {
            let need = cmd.len() + 1;
            if bytes + need > max_bytes && !chosen.is_empty() {
                break;
            }
            if need > max_bytes {
                continue;
            }
            bytes += need;
            chosen.push(cmd.as_str());
        }
        let mut out = String::new();
        for cmd in chosen.into_iter().rev() {
            out.push_str(cmd);
            out.push('\n');
        }
        out
    }

    /// Replace the history file through a same-directory temporary file and
    /// rename.  The native VFS rename replaces an existing file; filesystems
    /// without cross-directory rename are not used here because the temp path
    /// is a suffix of the destination.
    fn hist_rewrite(&mut self) -> Result<(), &'static str> {
        let path = match self.history_path() {
            Some(p) => p,
            None => return Err("no writable history file"),
        };
        let data = self.hist_serialize(self.hist_file_limit(), HIST_BYTES_MAX);
        let tmp = format!("{}.tmp.{}", path, getpid());
        let fd = open(tmp.as_bytes(), O_WRONLY | O_CREAT | O_TRUNC);
        if fd < 0 {
            return Err("cannot create history temp file");
        }
        let wrote = write_all(fd as usize, data.as_bytes());
        close(fd as usize);
        if wrote != data.len() {
            let _ = unlink(tmp.as_bytes());
            return Err("short history write");
        }
        if rename(tmp.as_bytes(), path.as_bytes()) < 0 {
            // The native memfs (`/tmp`, initrd) only supports same-directory
            // rename when the destination does not exist; FerrumFS/FAT32
            // replace it in one rename.  Fall back to unlink+rename so the
            // temp file is still fully written before the old one disappears.
            let _ = unlink(path.as_bytes());
            if rename(tmp.as_bytes(), path.as_bytes()) < 0 {
                let _ = unlink(tmp.as_bytes());
                return Err("cannot replace history file");
            }
        }
        self.hist_persisted = self.history.len();
        Ok(())
    }

    fn hist_append_new(&mut self) -> Result<(), &'static str> {
        let start = self.hist_persisted.min(self.history.len());
        if start == self.history.len() {
            return Ok(());
        }
        let path = match self.history_path() {
            Some(p) => p,
            None => return Err("no writable history file"),
        };
        let mut data = String::new();
        for (_, cmd) in &self.history[start..] {
            data.push_str(cmd);
            data.push('\n');
        }
        let fd = open(path.as_bytes(), O_WRONLY | O_CREAT | O_APPEND);
        if fd < 0 {
            // Drop the cached path so the next command can re-probe the
            // fallback candidates instead of failing forever.
            self.hist_file = None;
            return Err("cannot open history file");
        }
        let wrote = write_all(fd as usize, data.as_bytes());
        close(fd as usize);
        if wrote != data.len() {
            self.hist_file = None;
            return Err("short history append");
        }
        self.hist_persisted = self.history.len();
        // Keep a small HISTFILESIZE bounded during a long-lived session, not
        // only at exit.  Rewriting trims old lines and re-applies the 256 KiB
        // byte cap; append remains the cheap fast path until the limit is hit.
        if self.history.len() > self.hist_file_limit() {
            let _ = self.hist_rewrite();
        }
        Ok(())
    }

    /// Load persistent history once for an interactive shell that owns a TTY.
    /// Piped `-i` input keeps the old in-memory-only numbering, so existing
    /// non-interactive automation and oracle tests are unchanged.
    fn init_history(&mut self) {
        if !self.interactive || !self.tty {
            return;
        }
        if let Some(path) = self.history_path() {
            let _ = self.hist_load_file(&path, false);
            self.hist_persisted = self.history.len();
        }
    }

    fn history_shutdown(&mut self) {
        if !self.interactive || !self.tty {
            return;
        }
        let _ = self.hist_rewrite();
    }

    fn add_history(&mut self, line: &str) {
        let ctrl = self.get_var("HISTCONTROL").unwrap_or("").to_string();
        if ctrl.contains("ignorespace") && line.as_bytes().first() == Some(&b' ') {
            return;
        }
        if ctrl.contains("ignoredups") {
            if let Some((_, last)) = self.history.last() {
                if last.as_str() == line {
                    return;
                }
            }
        }
        if self.hist_size_limit() == 0 {
            return;
        }
        self.push_history_line(line);
        let _ = self.hist_append_new();
    }

    fn print_history(&self, last: Option<usize>) {
        let start = match last {
            Some(n) => self.history.len().saturating_sub(n),
            None => 0,
        };
        for (num, cmd) in &self.history[start..] {
            write_str(1, &format!("{}  {}\n", Dec(*num as i64), cmd));
        }
    }

    fn builtin_history(&mut self, args: &[String]) -> Flow {
        if args.is_empty() {
            self.print_history(None);
            self.status = 0;
        } else if args[0] == "-c" {
            self.history.clear();
            self.hist_count = 0;
            self.hist_persisted = 0;
            self.status = 0;
        } else if args[0] == "-w" {
            match self.hist_rewrite() {
                Ok(()) => self.status = 0,
                Err(e) => {
                    self.err(&format!("history: -w: {}", e));
                    self.status = 1;
                }
            }
        } else if args[0] == "-a" {
            match self.hist_append_new() {
                Ok(()) => self.status = 0,
                Err(e) => {
                    self.err(&format!("history: -a: {}", e));
                    self.status = 1;
                }
            }
        } else if args[0] == "-r" {
            let path = match self.history_path() {
                Some(p) => p,
                None => {
                    self.err("history: -r: no readable history file");
                    self.status = 1;
                    return Flow::Normal;
                }
            };
            match self.hist_load_file(&path, true) {
                Ok(()) => {
                    self.hist_persisted = self.history.len();
                    self.status = 0;
                }
                Err(e) => {
                    self.err(&format!("history: -r: {}", e));
                    self.status = 1;
                }
            }
        } else if let Ok(n) = args[0].parse::<usize>() {
            self.print_history(Some(n));
            self.status = 0;
        } else {
            self.err("history: usage: history [-c|-w|-a|-r] [N]");
            self.status = 2;
        }
        Flow::Normal
    }

    fn builtin_type(&mut self, args: &[String]) {
        let mut all = false;
        let mut path_only = false;
        let mut names: Vec<String> = Vec::new();
        for a in args {
            if a == "-a" {
                all = true;
            } else if a == "-p" || a == "-P" {
                path_only = true;
            } else if a == "--" {
                continue;
            } else {
                names.push(a.clone());
            }
        }
        let mut status = 0;
        for name in &names {
            if path_only {
                if is_builtin_name(name) || self.is_function(name) {
                    status = 1;
                    continue;
                }
                if let Some(p) = self.find_in_path(name) {
                    write_str(1, &format!("{}\n", p));
                } else {
                    status = 1;
                }
                continue;
            }
            let mut printed = false;
            if let Some(v) = self.alias_value(name) {
                write_str(
                    1,
                    &format!("{} is an alias for '{}'\n", name, v.replace('\'', "'\\''")),
                );
                printed = true;
                if !all {
                    continue;
                }
            }
            if self.is_function(name) {
                write_str(1, &format!("{} is a function\n", name));
                printed = true;
                if !all {
                    continue;
                }
            }
            if is_builtin_name(name) {
                write_str(1, &format!("{} is a shell builtin\n", name));
                printed = true;
                if !all {
                    continue;
                }
            }
            if all {
                let path = self.get_var("PATH").unwrap_or("/bin:/disk/bin").to_string();
                let mut found_any = false;
                for dir in path.split(':') {
                    let d = if dir.is_empty() { "." } else { dir };
                    let candidate = if d == "." {
                        format!("{}/{}", self.cwd, name)
                    } else if d.starts_with('/') {
                        format!("{}/{}", d.trim_end_matches('/'), name)
                    } else {
                        self.resolve(&format!("{}/{}", d, name))
                    };
                    if sys_stat(&candidate).is_some() {
                        write_str(1, &format!("{} is {}\n", name, candidate));
                        found_any = true;
                        printed = true;
                    }
                }
                if !found_any && !printed {
                    status = 1;
                }
            } else if let Some(p) = self.find_in_path(name) {
                write_str(1, &format!("{} is {}\n", name, p));
                printed = true;
            }
            if !printed {
                write_str(2, &format!("type: {}: not found\n", name));
                status = 1;
            }
        }
        self.status = status;
    }

    fn builtin_command(&mut self, args: &[String]) -> Flow {
        if args.is_empty() {
            self.status = 0;
            return Flow::Normal;
        }
        let mut i = 0;
        let mut verbose = 0u8;
        while i < args.len() && args[i].starts_with('-') {
            match args[i].as_str() {
                "-v" => verbose = 1,
                "-V" => verbose = 2,
                "--" => {
                    i += 1;
                    break;
                }
                _ => break,
            }
            i += 1;
        }
        if i >= args.len() {
            self.status = 0;
            return Flow::Normal;
        }
        if verbose != 0 {
            let mut status = 0;
            for name in &args[i..] {
                if verbose == 1 {
                    if is_builtin_name(name) {
                        write_str(1, &format!("{}\n", name));
                    } else if let Some(p) = self.find_in_path(name) {
                        write_str(1, &format!("{}\n", p));
                    } else {
                        status = 1;
                    }
                } else if is_builtin_name(name) {
                    write_str(1, &format!("{} is a shell builtin\n", name));
                } else {
                    match self.find_in_path(name) {
                        Some(p) => write_str(1, &format!("{} is {}\n", name, p)),
                        None => {
                            write_str(2, &format!("command: {}: not found\n", name));
                            status = 1;
                        }
                    }
                }
            }
            self.status = status;
            return Flow::Normal;
        }
        let name = args[i].clone();
        // `command` bypasses functions but still uses builtins for utility
        // names, matching dash's behaviour for `command echo`.
        let mut words: Vec<String> = vec![name.clone()];
        words.extend_from_slice(&args[i + 1..]);
        if let Some(id) = builtin_id(&name) {
            return self.run_builtin(id, &words);
        }
        let path = match self.find_in_path(&name) {
            Some(p) => p,
            None => {
                self.cmd_not_found(&name);
                self.status = 127;
                return Flow::Normal;
            }
        };
        let env = self.exported_env();
        match self.spawn_native(&path, &words, &env, -1, -1, -1) {
            Ok(pid) => {
                let r = sys_wait(pid);
                self.status = if r < 0 { 127 } else { r as i32 };
            }
            Err(e) => {
                self.err(&e);
                self.status = 126;
            }
        }
        Flow::Normal
    }

    fn builtin_jobs(&mut self, args: &[String]) {
        let with_pids = args.iter().any(|a| a == "-l");
        let mut filter: Option<u32> = None;
        for a in args {
            if a == "-l" || a == "--" {
                continue;
            }
            match self.find_job_spec(Some(a)) {
                Some(idx) => filter = Some(self.jobs[idx].num),
                None => {
                    self.err(&format!("jobs: {}: no such job", a));
                    self.status = 1;
                    return;
                }
            }
        }
        if self.job_control {
            self.poll_job_events(true);
        }
        let idxs: Vec<usize> = (0..self.jobs.len())
            .filter(|&i| {
                !self.jobs[i].disowned && filter.map(|n| n == self.jobs[i].num).unwrap_or(true)
            })
            .collect();
        for i in idxs {
            self.print_job_line(i, 1, with_pids);
        }
        self.status = 0;
    }

    fn builtin_fg(&mut self, args: &[String]) {
        if !self.job_control {
            self.err("fg: job control is not active (stdin is not a controlling terminal)");
            self.status = 1;
            return;
        }
        if args.len() > 1 {
            self.err("fg: usage: fg [%job]");
            self.status = 2;
            return;
        }
        let idx = match self.find_job_spec(args.first().map(|s| s.as_str())) {
            Some(i) => i,
            None => {
                self.err("fg: no such job");
                self.status = 1;
                return;
            }
        };
        self.status = self.foreground_job(idx);
    }

    fn builtin_bg(&mut self, args: &[String]) {
        if !self.job_control {
            self.err("bg: job control is not active (stdin is not a controlling terminal)");
            self.status = 1;
            return;
        }
        if args.len() > 1 {
            self.err("bg: usage: bg [%job]");
            self.status = 2;
            return;
        }
        let idx = match self.find_job_spec(args.first().map(|s| s.as_str())) {
            Some(i) => i,
            None => {
                self.err("bg: no such job");
                self.status = 1;
                return;
            }
        };
        if self.jobs[idx].pgid == 0 || self.jobs[idx].linux {
            self.err("bg: job has Linux-ABI children (no native pgrp handling)");
            self.status = 1;
            return;
        }
        let pgid = self.jobs[idx].pgid;
        let num = self.jobs[idx].num;
        let cmd = self.jobs[idx].cmd.clone();
        if matches!(self.jobs[idx].state, JobState::Done(_)) {
            self.err("bg: job has already terminated");
            self.status = 1;
            return;
        }
        let _ = kill_sig(-(pgid as i32), SIGCONT);
        self.jobs[idx].state = JobState::Running;
        self.jobs[idx].stopped.clear();
        self.jobs[idx].background = true;
        self.jobs[idx].stop_notified = false;
        self.jobs[idx].last_status = 0;
        write_str(1, &format!("[{}]+ {} &\n", num, cmd));
        self.status = 0;
    }

    fn builtin_kill(&mut self, args: &[String]) {
        if args.is_empty() {
            self.err("kill: usage: kill [-s SIG|-SIG] pid|%job ...");
            self.status = 2;
            return;
        }
        if args[0] == "-l" {
            // Bounded POSIX list; the native table has no RT signals.
            write_str(
                1,
                "HUP INT QUIT ILL TRAP ABRT BUS FPE KILL USR1 SEGV PIPE ALRM TERM CHLD CONT STOP TSTP TTIN TTOU WINCH\n",
            );
            self.status = 0;
            return;
        }
        let mut sig = SIGTERM;
        let mut start = 0usize;
        if args[0] == "-s" {
            if args.len() < 2 {
                self.err("kill: -s requires a signal");
                self.status = 2;
                return;
            }
            match parse_signal(&args[1]) {
                Some(s) => sig = s,
                None => {
                    self.err(&format!("kill: {}: unknown signal", args[1]));
                    self.status = 1;
                    return;
                }
            }
            start = 2;
        } else if args[0].starts_with('-') && args[0].len() > 1 {
            match parse_signal(&args[0][1..]) {
                Some(s) => sig = s,
                None => {
                    self.err(&format!("kill: {}: unknown signal", args[0]));
                    self.status = 1;
                    return;
                }
            }
            start = 1;
        }
        if start >= args.len() {
            self.err("kill: no target");
            self.status = 2;
            return;
        }
        let mut status = 0;
        for a in &args[start..] {
            if a.starts_with('%') {
                let Some(idx) = self.find_job_spec(Some(a)) else {
                    self.err(&format!("kill: {}: no such job", a));
                    status = 1;
                    continue;
                };
                let pids = self.jobs[idx].pids.clone();
                let pgid = self.jobs[idx].pgid;
                let linux = self.jobs[idx].linux;
                let r = if !linux && pgid != 0 {
                    kill_sig(-(pgid as i32), sig)
                } else {
                    let mut rc = if pids.is_empty() { -3 } else { 0 };
                    for pid in pids {
                        if kill_sig(pid as i32, sig) < 0 {
                            rc = -3;
                        }
                    }
                    rc
                };
                if r < 0 {
                    self.err(&format!("kill: {}: no such process", a));
                    status = 1;
                }
            } else {
                match a.parse::<i32>() {
                    Ok(pid) if pid > 0 => {
                        if kill_sig(pid, sig) < 0 {
                            self.err(&format!("kill: {}: no such process", pid));
                            status = 1;
                        }
                    }
                    _ => {
                        self.err(&format!("kill: {}: bad pid", a));
                        status = 1;
                    }
                }
            }
        }
        self.status = status;
    }

    fn builtin_disown(&mut self, args: &[String]) {
        if args.is_empty() {
            let Some(idx) = self.find_job_spec(None) else {
                self.err("disown: no current job");
                self.status = 1;
                return;
            };
            self.jobs[idx].disowned = true;
            self.status = 0;
            return;
        }
        let mut status = 0;
        for a in args {
            if a == "-h" || a == "-a" {
                continue;
            }
            match self.find_job_spec(Some(a)) {
                Some(idx) => self.jobs[idx].disowned = true,
                None => {
                    self.err(&format!("disown: {}: no such job", a));
                    status = 1;
                }
            }
        }
        self.status = status;
    }

    fn builtin_wait(&mut self, args: &[String]) {
        if self.job_control {
            if args.is_empty() {
                let nums: Vec<u32> = self
                    .jobs
                    .iter()
                    .filter(|j| !j.disowned)
                    .map(|j| j.num)
                    .collect();
                let mut status = 0;
                for num in nums {
                    if let Some(idx) = self.jobs.iter().position(|j| j.num == num) {
                        status = self.wait_job(idx, false);
                    }
                }
                self.status = status;
                return;
            }
            let mut status = 0;
            for a in args {
                if a.starts_with('%') || !a.chars().all(|c| c.is_ascii_digit()) {
                    match self.find_job_spec(Some(a)) {
                        Some(idx) => {
                            let num = self.jobs[idx].num;
                            status = self.wait_job_by_num(num);
                        }
                        None => {
                            self.err(&format!("wait: {}: no such job", a));
                            status = 127;
                        }
                    }
                } else {
                    let pid = a.parse::<u32>().unwrap_or(0);
                    if let Some(idx) = self.jobs.iter().position(|j| j.pids.contains(&pid)) {
                        let num = self.jobs[idx].num;
                        status = self.wait_job_by_num(num);
                    } else {
                        let r = sys_wait(pid);
                        if r < 0 {
                            self.err(&format!("wait: {}: not a child", pid));
                            status = 127;
                        } else {
                            status = r as i32;
                        }
                    }
                }
            }
            self.status = status;
            return;
        }
        if args.is_empty() {
            let jobs = core::mem::take(&mut self.jobs);
            let mut status = 0;
            for j in jobs {
                for pid in j.pids {
                    let r = sys_wait(pid);
                    status = if r < 0 { 127 } else { r as i32 };
                }
            }
            self.status = status;
            return;
        }
        let mut status = 0;
        for a in args {
            match a.parse::<u32>() {
                Ok(pid) => {
                    let r = sys_wait(pid);
                    if r < 0 {
                        self.err(&format!("wait: {}: not a child", pid));
                        status = 127;
                    } else {
                        status = r as i32;
                    }
                    for j in self.jobs.iter_mut() {
                        j.pids.retain(|p| *p != pid);
                    }
                    self.jobs.retain(|j| !j.pids.is_empty());
                }
                Err(_) => {
                    self.err(&format!("wait: {}: bad pid", a));
                    status = 127;
                }
            }
        }
        self.status = status;
    }

    fn builtin_source(&mut self, args: &[String]) -> Flow {
        if args.is_empty() {
            self.err(".: filename argument required");
            self.status = 2;
            return Flow::Normal;
        }
        let path = self.resolve(&args[0]);
        let data = match read_file(&path) {
            Ok(d) => d,
            Err(e) => {
                self.err(&format!(".: {}: {}", path, e));
                self.status = 1;
                return Flow::Normal;
            }
        };
        if self.source_depth > 16 {
            self.err(".: source nesting too deep");
            self.status = 1;
            return Flow::Normal;
        }
        let src = String::from_utf8_lossy(&data).into_owned();
        let saved_pos = self.positional.clone();
        if args.len() > 1 {
            self.positional = args[1..].to_vec();
        }
        self.source_depth += 1;
        let f = self.exec_script(&src);
        self.source_depth -= 1;
        self.positional = saved_pos;
        match f {
            Flow::Return(n) => {
                self.status = n;
                Flow::Normal
            }
            other => other,
        }
    }

    fn builtin_test(&mut self, args: &[String]) -> i32 {
        if args.is_empty() {
            return 1;
        }
        let mut p = TestParser { args, pos: 0 };
        match p.parse_expr(self) {
            Ok(v) => {
                if p.pos != args.len() {
                    self.err("test: too many arguments");
                    2
                } else if v {
                    0
                } else {
                    1
                }
            }
            Err(e) => {
                self.err(&format!("test: {}", e));
                2
            }
        }
    }
}

fn parse_status(s: &str) -> Option<i32> {
    let (neg, t) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else {
        (false, s)
    };
    let v: i64 = t.parse().ok()?;
    Some(if neg { -v as i32 } else { v as i32 })
}

fn quote_value(v: &str) -> String {
    if v.contains(' ')
        || v.contains('\t')
        || v.contains('\n')
        || v.contains('\'')
        || v.contains('"')
        || v.contains('$')
        || v.contains('\\')
    {
        format!("'{}'", v.replace('\'', "'\\''"))
    } else {
        v.to_string()
    }
}

fn echo_escapes(s: &str, _resume: bool) -> (String, bool) {
    let b = s.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' || i + 1 >= b.len() {
            out.push(b[i] as char);
            i += 1;
            continue;
        }
        i += 1;
        let c = b[i];
        i += 1;
        match c {
            b'a' => out.push('\x07'),
            b'b' => out.push('\x08'),
            b'c' => return (out, true),
            b'f' => out.push('\x0c'),
            b'n' => out.push('\n'),
            b'r' => out.push('\r'),
            b't' => out.push('\t'),
            b'v' => out.push('\x0b'),
            b'\\' => out.push('\\'),
            b'0' => {
                let mut v = 0u32;
                let mut n = 0;
                while i < b.len() && n < 3 && (b'0'..=b'7').contains(&b[i]) {
                    v = v * 8 + (b[i] - b'0') as u32;
                    i += 1;
                    n += 1;
                }
                out.push(char::from_u32(v).unwrap_or('\u{fffd}'));
            }
            _ => {
                out.push('\\');
                out.push(c as char);
            }
        }
    }
    (out, false)
}

fn split_ifs_fields(s: &str, ifs: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for &b in s.as_bytes() {
        if ifs.contains(&b) {
            if !cur.is_empty() {
                out.push(core::mem::take(&mut cur));
            }
        } else {
            cur.push(b as char);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

struct TestParser<'a> {
    args: &'a [String],
    pos: usize,
}

impl<'a> TestParser<'a> {
    fn peek(&self) -> Option<&str> {
        self.args.get(self.pos).map(|s| s.as_str())
    }
    fn parse_expr(&mut self, sh: &mut Shell) -> Result<bool, String> {
        let mut v = self.parse_and(sh)?;
        while self.peek() == Some("-o") {
            self.pos += 1;
            let r = self.parse_and(sh)?;
            v = v || r;
        }
        Ok(v)
    }
    fn parse_and(&mut self, sh: &mut Shell) -> Result<bool, String> {
        let mut v = self.parse_not(sh)?;
        while self.peek() == Some("-a") {
            self.pos += 1;
            let r = self.parse_not(sh)?;
            v = v && r;
        }
        Ok(v)
    }
    fn parse_not(&mut self, sh: &mut Shell) -> Result<bool, String> {
        if self.peek() == Some("!") {
            self.pos += 1;
            return Ok(!self.parse_not(sh)?);
        }
        self.parse_primary(sh)
    }
    fn parse_primary(&mut self, sh: &mut Shell) -> Result<bool, String> {
        let Some(a) = self.args.get(self.pos).cloned() else {
            return Err("argument expected".into());
        };
        if a == "(" {
            self.pos += 1;
            let v = self.parse_expr(sh)?;
            if self.peek() != Some(")") {
                return Err("missing )".into());
            }
            self.pos += 1;
            return Ok(v);
        }
        if is_test_unary(&a) {
            self.pos += 1;
            let Some(v) = self.args.get(self.pos).cloned() else {
                return Err("argument expected after unary operator".into());
            };
            self.pos += 1;
            return Ok(test_unary(sh, &a, &v));
        }
        // Binary operators take the next token when it is an operator.
        if self.pos + 2 < self.args.len() {
            let op = self.args[self.pos + 1].clone();
            if is_test_binary(&op) {
                let l = self.args[self.pos].clone();
                let r = self.args[self.pos + 2].clone();
                self.pos += 3;
                return Ok(test_binary(sh, &l, &op, &r));
            }
        }
        self.pos += 1;
        Ok(!a.is_empty())
    }
}

fn is_test_unary(s: &str) -> bool {
    matches!(
        s,
        "-e" | "-f" | "-d" | "-r" | "-w" | "-x" | "-s" | "-L" | "-h" | "-n" | "-z"
    )
}
fn is_test_binary(s: &str) -> bool {
    matches!(
        s,
        "=" | "==" | "!=" | "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" | "-nt" | "-ot" | "-ef"
    )
}

fn test_unary(sh: &Shell, op: &str, v: &str) -> bool {
    match op {
        "-n" => !v.is_empty(),
        "-z" => v.is_empty(),
        "-e" | "-f" | "-d" | "-r" | "-w" | "-x" | "-s" | "-L" | "-h" => {
            let path = sh.resolve(v);
            match sys_stat(&path) {
                Some(st) => match op {
                    "-f" => st.kind == 0,
                    "-d" => st.kind == 1,
                    "-s" => st.size > 0,
                    "-L" | "-h" => false,
                    // The native stat result has no mode bits.  Existence is
                    // the honest approximation; access(2) is not in the
                    // native ABI yet.
                    _ => true,
                },
                None => false,
            }
        }
        _ => false,
    }
}

fn test_binary(sh: &Shell, l: &str, op: &str, r: &str) -> bool {
    match op {
        "=" | "==" => l == r,
        "!=" => l != r,
        "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" => {
            let a = parse_int(l).unwrap_or(0);
            let b = parse_int(r).unwrap_or(0);
            match op {
                "-eq" => a == b,
                "-ne" => a != b,
                "-lt" => a < b,
                "-le" => a <= b,
                "-gt" => a > b,
                "-ge" => a >= b,
                _ => false,
            }
        }
        "-nt" | "-ot" | "-ef" => {
            let a = sys_stat(&sh.resolve(l));
            let b = sys_stat(&sh.resolve(r));
            match op {
                "-nt" => a.is_some() && b.is_none(),
                "-ot" => a.is_none() && b.is_some(),
                "-ef" => match (a, b) {
                    (Some(_), Some(_)) => l == r,
                    _ => false,
                },
                _ => false,
            }
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// printf
// ---------------------------------------------------------------------------

impl Shell {
    fn builtin_printf(&mut self, args: &[String]) -> i32 {
        if args.is_empty() {
            self.err("printf: usage: printf format [arguments]");
            return 2;
        }
        let fmt = args[0].clone();
        let mut ai = 1usize;
        let mut out: Vec<u8> = Vec::new();
        let mut status = 0;
        let mut first = true;
        loop {
            let before = ai;
            let (conv, stop) = printf_once(&fmt, args, &mut ai, &mut out, &mut status);
            if stop {
                break;
            }
            if conv == 0 {
                break;
            }
            if ai >= args.len() {
                break;
            }
            if !first && ai == before {
                break;
            }
            first = false;
            if ai == before && conv > 0 {
                // The format used no arguments but the caller supplied more;
                // avoid an infinite repeat and emit once, like dash.
                break;
            }
        }
        write_all(1, &out);
        status
    }
}

fn printf_once(
    fmt: &str,
    args: &[String],
    ai: &mut usize,
    out: &mut Vec<u8>,
    status: &mut i32,
) -> (usize, bool) {
    let b = fmt.as_bytes();
    let mut i = 0usize;
    let mut conv = 0usize;
    while i < b.len() {
        if b[i] == b'\\' {
            i += 1;
            if i >= b.len() {
                out.push(b'\\');
                break;
            }
            match b[i] {
                b'a' => out.push(7),
                b'b' => out.push(8),
                b'f' => out.push(12),
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'v' => out.push(11),
                b'\\' => out.push(b'\\'),
                b'c' => return (conv, true),
                b'0'..=b'7' => {
                    let mut v = 0u32;
                    let mut n = 0;
                    while i < b.len() && n < 3 && (b'0'..=b'7').contains(&b[i]) {
                        v = v * 8 + (b[i] - b'0') as u32;
                        i += 1;
                        n += 1;
                    }
                    i -= 1;
                    out.push(char::from_u32(v).unwrap_or('\u{fffd}') as u8);
                }
                b'x' => {
                    let mut v = 0u32;
                    let mut n = 0;
                    i += 1;
                    while i < b.len() && n < 2 && b[i].is_ascii_hexdigit() {
                        v = v * 16 + hexval(b[i]) as u32;
                        i += 1;
                        n += 1;
                    }
                    i -= 1;
                    out.push(char::from_u32(v).unwrap_or('\u{fffd}') as u8);
                }
                c => {
                    out.push(b'\\');
                    out.push(c);
                }
            }
            i += 1;
            continue;
        }
        if b[i] != b'%' {
            out.push(b[i]);
            i += 1;
            continue;
        }
        i += 1;
        if i >= b.len() {
            out.push(b'%');
            break;
        }
        if b[i] == b'%' {
            out.push(b'%');
            i += 1;
            continue;
        }
        conv += 1;
        // flags
        let mut left = false;
        let mut plus = false;
        let mut space = false;
        let mut zero = false;
        let mut alt = false;
        while i < b.len() {
            match b[i] {
                b'-' => left = true,
                b'+' => plus = true,
                b' ' => space = true,
                b'0' => zero = true,
                b'#' => alt = true,
                _ => break,
            }
            i += 1;
        }
        // width
        let mut width: usize = 0;
        if i < b.len() && b[i] == b'*' {
            i += 1;
            let w = args.get(*ai).cloned().unwrap_or_default();
            *ai += 1;
            let n = parse_int(&w).unwrap_or(0);
            if n < 0 {
                left = true;
                width = (-n) as usize;
            } else {
                width = n as usize;
            }
        } else {
            while i < b.len() && b[i].is_ascii_digit() {
                width = width * 10 + (b[i] - b'0') as usize;
                i += 1;
            }
        }
        // precision
        let mut prec: Option<usize> = None;
        if i < b.len() && b[i] == b'.' {
            i += 1;
            if i < b.len() && b[i] == b'*' {
                i += 1;
                let p = args.get(*ai).cloned().unwrap_or_default();
                *ai += 1;
                let n = parse_int(&p).unwrap_or(0);
                prec = Some(if n < 0 { 0 } else { n as usize });
            } else {
                let mut p = 0usize;
                while i < b.len() && b[i].is_ascii_digit() {
                    p = p * 10 + (b[i] - b'0') as usize;
                    i += 1;
                }
                prec = Some(p);
            }
        }
        if i >= b.len() {
            out.push(b'%');
            break;
        }
        let c = b[i];
        i += 1;
        match c {
            b's' => {
                let s = args.get(*ai).cloned().unwrap_or_default();
                *ai += 1;
                let mut s = s;
                if let Some(p) = prec {
                    if s.len() > p {
                        s.truncate(p);
                    }
                }
                pad_text(out, &s, width, left, false);
            }
            b'b' => {
                let s = args.get(*ai).cloned().unwrap_or_default();
                *ai += 1;
                let (text, stop) = echo_escapes(&s, false);
                let mut t = text;
                if let Some(p) = prec {
                    if t.len() > p {
                        t.truncate(p);
                    }
                }
                pad_text(out, &t, width, left, false);
                if stop {
                    return (conv, true);
                }
            }
            b'c' => {
                let s = args.get(*ai).cloned().unwrap_or_default();
                *ai += 1;
                let t = s.chars().next().map(|c| c.to_string()).unwrap_or_default();
                pad_text(out, &t, width, left, false);
            }
            b'd' | b'i' | b'u' | b'o' | b'x' | b'X' => {
                let s = args.get(*ai).cloned().unwrap_or_default();
                *ai += 1;
                let mut n = if let Some(rest) = s.strip_prefix('\'') {
                    rest.chars().next().map(|c| c as i64).unwrap_or(0)
                } else {
                    match parse_int(&s) {
                        Some(v) => v,
                        None => {
                            *status = 1;
                            0
                        }
                    }
                };
                if c == b'u' {
                    let u = n as u64;
                    let digits = format_unsigned(u, 10, false);
                    let text = apply_prec(&digits, prec);
                    pad_text(out, &text, width, left, zero);
                } else if c == b'o' || c == b'x' || c == b'X' {
                    let u = n as u64;
                    let base = if c == b'o' { 8 } else { 16 };
                    let mut digits = format_unsigned(u, base, c == b'X');
                    if alt {
                        if c == b'o' {
                            if !digits.starts_with('0') {
                                digits.insert(0, '0');
                            }
                        } else if c == b'x' {
                            digits.insert_str(0, "0x");
                        } else {
                            digits.insert_str(0, "0X");
                        }
                    }
                    let text = apply_prec(&digits, prec);
                    pad_text(out, &text, width, left, zero);
                } else {
                    let neg = n < 0;
                    if neg {
                        n = n.wrapping_neg();
                    }
                    let digits = format_unsigned(n as u64, 10, false);
                    let digits = apply_prec(&digits, prec);
                    let sign = if neg {
                        "-"
                    } else if plus {
                        "+"
                    } else if space {
                        " "
                    } else {
                        ""
                    };
                    pad_number(out, sign, &digits, width, left, zero);
                }
            }
            _ => {
                out.push(b'%');
                out.push(c);
            }
        }
    }
    (conv, false)
}

fn hexval(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        b'A'..=b'F' => c - b'A' + 10,
        _ => 0,
    }
}

fn format_unsigned(mut v: u64, base: u64, upper: bool) -> String {
    if v == 0 {
        return "0".to_string();
    }
    let mut buf = Vec::new();
    while v != 0 {
        let d = (v % base) as u8;
        buf.push(if d < 10 {
            b'0' + d
        } else if upper {
            b'A' + d - 10
        } else {
            b'a' + d - 10
        });
        v /= base;
    }
    buf.reverse();
    String::from_utf8(buf).unwrap_or_default()
}

fn apply_prec(digits: &str, prec: Option<usize>) -> String {
    match prec {
        Some(p) if digits.len() < p => {
            let mut s = "0".repeat(p - digits.len());
            s.push_str(digits);
            s
        }
        Some(0) => String::new(),
        _ => digits.to_string(),
    }
}

fn pad_text(out: &mut Vec<u8>, s: &str, width: usize, left: bool, _zero: bool) {
    let n = s.chars().count();
    if n >= width {
        out.extend_from_slice(s.as_bytes());
        return;
    }
    let pad = width - n;
    if left {
        out.extend_from_slice(s.as_bytes());
        out.extend(core::iter::repeat(b' ').take(pad));
    } else {
        out.extend(core::iter::repeat(b' ').take(pad));
        out.extend_from_slice(s.as_bytes());
    }
}

fn pad_number(out: &mut Vec<u8>, sign: &str, digits: &str, width: usize, left: bool, zero: bool) {
    let total = sign.len() + digits.len();
    if total >= width {
        out.extend_from_slice(sign.as_bytes());
        out.extend_from_slice(digits.as_bytes());
        return;
    }
    let pad = width - total;
    if left {
        out.extend_from_slice(sign.as_bytes());
        out.extend_from_slice(digits.as_bytes());
        out.extend(core::iter::repeat(b' ').take(pad));
    } else if zero {
        out.extend_from_slice(sign.as_bytes());
        out.extend(core::iter::repeat(b'0').take(pad));
        out.extend_from_slice(digits.as_bytes());
    } else {
        out.extend(core::iter::repeat(b' ').take(pad));
        out.extend_from_slice(sign.as_bytes());
        out.extend_from_slice(digits.as_bytes());
    }
}

// ---------------------------------------------------------------------------
// built-in parser/expansion self-test (`sh --selftest`)
// ---------------------------------------------------------------------------

fn selftest() -> i32 {
    let mut pass = 0u32;
    let mut fail = 0u32;
    let mut sh = Shell::new();
    macro_rules! check {
        ($name:expr, $cond:expr) => {{
            if $cond {
                pass += 1;
                write_str(1, "PASS ");
                write_str(1, $name);
                write_str(1, "\n");
            } else {
                fail += 1;
                write_str(1, "FAIL ");
                write_str(1, $name);
                write_str(1, "\n");
            }
        }};
    }

    // --- lexer / parser ---------------------------------------------------
    check!("parse-simple", parse_script("echo hi").map(|l| l.items.len() == 1).unwrap_or(false));
    check!(
        "parse-pipeline",
        parse_script("a | b | c").map(|l| l.items[0].and_or.first.commands.len() == 3).unwrap_or(false)
    );
    check!(
        "parse-andor",
        parse_script("a && b || c").map(|l| l.items[0].and_or.rest.len() == 2).unwrap_or(false)
    );
    check!(
        "parse-if",
        parse_script("if a; then b; elif c; then d; else e; fi").is_ok()
    );
    check!(
        "parse-loops",
        parse_script("while a; do b; done; until c; do d; done; for x in 1 2; do echo $x; done").is_ok()
    );
    check!(
        "parse-case",
        parse_script("case $x in a|b) echo one;; c) echo two;; *) echo other;; esac").is_ok()
    );
    check!(
        "parse-func",
        parse_script("f() { echo hi; }; f one").is_ok()
    );
    check!(
        "parse-redir",
        parse_script("echo hi > /tmp/x 2>&1 < /etc/motd").is_ok()
    );
    check!(
        "parse-heredoc",
        parse_script("cat <<EOF\nhello $x\nEOF\n").is_ok()
    );
    check!(
        "parse-quotes",
        parse_script("echo 'a b' \"c $x\" d\\ e").is_ok()
    );
    check!(
        "parse-syntax-error",
        parse_script("if true; then echo hi").is_err()
    );
    // Bracketed paste: only the exact ESC[201~ ends paste; embedded ESC and
    // partial markers are data.
    {
        let mut pf = PasteFilter::new();
        pf.begin();
        let mut text = String::new();
        let mut ended = false;
        for b in b"a\x1b[201~".iter().copied() {
            match pf.feed(b) {
                PasteFeed::Text(x) => text.push(x as char),
                PasteFeed::Bytes(bs, n) => {
                    for i in 0..n {
                        text.push(bs[i] as char);
                    }
                }
                PasteFeed::End => ended = true,
                PasteFeed::Consumed => {}
            }
        }
        check!("paste-end-marker", ended && text == "a" && !pf.is_active());
        let mut pf = PasteFilter::new();
        pf.begin();
        let first = pf.feed(0x1b);
        let second = pf.feed(b'x');
        let literal = matches!(first, PasteFeed::Consumed)
            && matches!(second, PasteFeed::Bytes(_, 2));
        check!("paste-literal-esc", literal && pf.is_active());
        let mut pf = PasteFilter::new();
        pf.begin();
        for b in b"\x1b[201X".iter().copied() {
            let _ = pf.feed(b);
        }
        let mut ended = false;
        for b in b"\x1b[201~".iter().copied() {
            if matches!(pf.feed(b), PasteFeed::End) {
                ended = true;
            }
        }
        check!("paste-partial-marker", ended && !pf.is_active());
    }

    // --- arithmetic -------------------------------------------------------
    check!("arith-precedence", eval_arith(&mut sh, "1 + 2 * 3").ok() == Some(7));
    check!("arith-paren", eval_arith(&mut sh, "(1 + 2) * 3").ok() == Some(9));
    check!("arith-shift", eval_arith(&mut sh, "1 << 4").ok() == Some(16));
    check!("arith-compare", eval_arith(&mut sh, "3 > 2 && 2 <= 2").ok() == Some(1));
    check!("arith-ternary", eval_arith(&mut sh, "1 ? 10 : 20").ok() == Some(10));
    check!("arith-bit", eval_arith(&mut sh, "(6 & 3) | 8").ok() == Some(10));
    sh.set_var("n", "5");
    check!("arith-var", eval_arith(&mut sh, "n * 2 + 1").ok() == Some(11));
    check!("arith-assign", eval_arith(&mut sh, "n += 3").ok() == Some(8) && sh.get_var("n") == Some("8"));
    check!("arith-divzero", eval_arith(&mut sh, "1 / 0").is_err());

    // --- pattern matching -------------------------------------------------
    check!("pat-star", pat_match(b"*.txt", &[false; 5], b"a.txt"));
    check!("pat-question", pat_match(b"a?c", &[false; 3], b"abc"));
    check!("pat-class", pat_match(b"[a-c]x", &[false; 6], b"bx"));
    check!("pat-negclass", pat_match(b"[!0-9]", &[false; 6], b"x"));
    check!("pat-literalescape", !pat_match(b"\\*", &[true, false], b"abc"));

    // --- field splitting / quote removal ---------------------------------
    sh.set_var("X", "a b");
    sh.unset_var("UNSET");
    let w = |s: &str| parse_word_for_test(s);
    let f1 = sh.expand_word_fields(&w("$X")).unwrap_or_default();
    check!("split-unquoted", f1.len() == 2 && f1[0].text == "a" && f1[1].text == "b");
    let f2 = sh.expand_word_fields(&w("\"$X\"")).unwrap_or_default();
    check!("no-split-quoted", f2.len() == 1 && f2[0].text == "a b");
    let f3 = sh.expand_word_fields(&w("pre$X")).unwrap_or_default();
    check!("split-prefix", f3.len() == 2 && f3[0].text == "prea" && f3[1].text == "b");
    let f4 = sh.expand_word_fields(&w("$UNSET")).unwrap_or_default();
    check!("unset-drops-field", f4.is_empty());
    let f5 = sh.expand_word_fields(&w("\"$UNSET\"")).unwrap_or_default();
    check!("quoted-empty-field", f5.len() == 1 && f5[0].text.is_empty());
    let f6 = sh.expand_word_fields(&w("'a b'")).unwrap_or_default();
    check!("single-quote", f6.len() == 1 && f6[0].text == "a b");

    // --- parameter expansion ---------------------------------------------
    sh.set_var("P", "abc");
    let p1 = sh.expand_word_string(&w("${P#a}")).unwrap_or_default();
    check!("param-prefix", p1 == "bc");
    let p2 = sh.expand_word_string(&w("${P%bc}")).unwrap_or_default();
    check!("param-suffix", p2 == "a");
    let p3 = sh.expand_word_string(&w("${#P}")).unwrap_or_default();
    check!("param-length", p3 == "3");
    let p4 = sh.expand_word_string(&w("${Y:-def}")).unwrap_or_default();
    check!("param-default", p4 == "def");
    let p5 = sh.expand_word_string(&w("${Y:=set}")).unwrap_or_default();
    check!("param-assign", p5 == "set" && sh.get_var("Y") == Some("set"));
    let p6 = sh.expand_word_string(&w("${P:+yes}")).unwrap_or_default();
    check!("param-alt", p6 == "yes");
    let p7 = sh.expand_word_string(&w("$P$P")).unwrap_or_default();
    check!("param-concat", p7 == "abcabc");

    // --- arithmetic / command substitution expansion ----------------------
    let a1 = sh.expand_word_string(&w("$((2+3*4))")).unwrap_or_default();
    check!("dollar-arith", a1 == "14");
    let c1 = sh.expand_word_string(&w("$(printf cs)")).unwrap_or_default();
    check!("command-subst", c1 == "cs");

    // --- tilde ------------------------------------------------------------
    sh.set_var("HOME", "/home/test");
    let t1 = sh.expand_word_string(&w("~/x")).unwrap_or_default();
    check!("tilde", t1 == "/home/test/x");
    let t2 = sh.expand_word_string(&w("~user")).unwrap_or_default();
    check!("tilde-user-untouched", t2 == "~user");

    // --- glob -------------------------------------------------------------
    let g = sh.glob_field(&Field {
        text: "/etc/mot*".into(),
        lit: vec![false; 10],
    });
    check!("glob-absolute", g.iter().any(|p| p == "/etc/motd"));

    write_str(1, &format!("SHELL SELFTEST: {} passed, {} failed\n", pass, fail));
    if fail == 0 {
        write_str(1, "SHELL SELFTEST OK\n");
        0
    } else {
        1
    }
}

fn parse_word_for_test(s: &str) -> Word {
    let toks = Lexer::new(s.as_bytes()).run().unwrap_or_default();
    match toks.into_iter().next() {
        Some(Tok::Word(w)) => w,
        _ => Word::new(),
    }
}

// ---------------------------------------------------------------------------
// entry point
// ---------------------------------------------------------------------------

fn collect_args(argc: usize, argv: *const *const u8) -> Vec<String> {
    let mut out = Vec::new();
    for i in 0..argc {
        if let Some(a) = unsafe { argv_get(argc, argv, i) } {
            out.push(String::from_utf8_lossy(a).into_owned());
        }
    }
    out
}

fn run_script_file(sh: &mut Shell, path: &str, args: &[String]) -> i32 {
    let data = match read_file(path) {
        Ok(d) => d,
        Err(e) => {
            sh.err(&format!("{}: {}", path, e));
            return 127;
        }
    };
    sh.arg0 = path.to_string();
    sh.positional = args.to_vec();
    let src = String::from_utf8_lossy(&data).into_owned();
    let flow = sh.exec_script(&src);
    let mut status = match flow {
        Flow::Exit(n) => n,
        Flow::Return(n) => n,
        Flow::Break(_) | Flow::Continue(_) => {
            sh.err("break/continue outside a loop");
            1
        }
        Flow::Normal => sh.status,
    };
    sh.status = status;
    sh.run_exit_trap();
    status = sh.status;
    status
}

fn line_prev_boundary(s: &str, cursor: usize) -> usize {
    let bytes = s.as_bytes();
    let mut i = cursor.min(bytes.len());
    while i > 0 {
        i -= 1;
        if bytes[i] & 0xc0 != 0x80 {
            return i;
        }
    }
    0
}

fn line_next_boundary(s: &str, cursor: usize) -> usize {
    let bytes = s.as_bytes();
    let mut i = cursor.min(bytes.len());
    while i < bytes.len() {
        i += 1;
        if i >= bytes.len() || bytes[i] & 0xc0 != 0x80 {
            return i;
        }
    }
    bytes.len()
}

fn utf8_sequence_len(b: u8) -> usize {
    if (0xc2..=0xdf).contains(&b) {
        2
    } else if (0xe0..=0xef).contains(&b) {
        3
    } else if (0xf0..=0xf4).contains(&b) {
        4
    } else {
        0
    }
}

fn csi_number(params: &[u8]) -> usize {
    let mut n = 0usize;
    let mut any = false;
    for &b in params {
        if b.is_ascii_digit() {
            any = true;
            n = n.saturating_mul(10).saturating_add((b - b'0') as usize);
        } else {
            break;
        }
    }
    if any {
        n
    } else {
        0
    }
}

/// Redraw the prompt and line using only CR, spaces and backspaces.  This
/// keeps the editor usable on the FerrumOS VGA/serial console without
/// depending on a full ANSI terminal; Ctrl-L is the only sequence that emits
/// an explicit clear-screen escape.  Display width is approximated by Unicode
/// scalar count (no wide/combining width calculation).
fn line_render(prompt: &str, buf: &str, cursor: usize, prev_total: &mut usize) {
    let prompt_cols = prompt.chars().count();
    let total = prompt_cols + buf.chars().count();
    // `before` is the cursor column in display space, so it must include the
    // prompt: the number of backspaces needed to bring the terminal cursor
    // (which `line_render` leaves at the end of the rewritten line) back to
    // the insertion point is `total - before`.  Counting only the buffer made
    // every backspace run `prompt_cols` too long, which parked the visible
    // cursor at column 0 while insertion still happened at the right offset.
    let before = prompt_cols + buf[..cursor.min(buf.len())].chars().count();
    let mut out = String::new();
    out.push('\r');
    out.push_str(prompt);
    out.push_str(buf);
    if *prev_total > total {
        for _ in 0..(*prev_total - total) {
            out.push(' ');
        }
    }
    if total > before {
        for _ in 0..(total - before) {
            out.push('\x08');
        }
    }
    write_str(1, &out);
    *prev_total = total;
}

fn read_canonical_line(sh: &Shell) -> (String, bool, bool) {
    let mut line = String::new();
    let mut byte = [0u8; 1];
    let mut eof = false;
    let mut interrupted = false;
    loop {
        let n = raw_read(0, &mut byte);
        if n < 0 {
            if n == EINTR {
                if sh.interactive && take_sigint() {
                    write_str(1, "\n");
                    interrupted = true;
                    break;
                }
                continue;
            }
            eof = true;
            break;
        }
        if n == 0 {
            eof = true;
            break;
        }
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0] as char);
    }
    (line, eof, interrupted)
}

fn run_stdin(sh: &mut Shell) -> i32 {
    if sh.interactive {
        sh.init_prompt();
        sh.init_job_control();
        sh.init_history();
    }
    let result = loop {
        let mut prompt = String::new();
        if sh.interactive {
            if take_sigint() {
                write_str(1, "\n");
            }
            if sh.job_control {
                // Report jobs that finished/stopped while the shell was
                // between commands.  A blocked read at the prompt cannot be
                // woken by SIGCHLD (no handler), so this is the notification
                // point POSIX shells also use.
                sh.poll_job_events(true);
            }
            prompt = sh.expand_prompt();
            write_str(1, &prompt);
        }
        let (line, eof, interrupted) = if sh.interactive && sh.tty {
            match sh.read_line_edited(&prompt) {
                LineRead::Line(l) => (l, false, false),
                LineRead::Eof => (String::new(), true, false),
                LineRead::Interrupt => (String::new(), false, true),
                LineRead::Unavailable => read_canonical_line(sh),
            }
        } else {
            read_canonical_line(sh)
        };
        if !interrupted && !line.trim().is_empty() {
            if sh.interactive {
                sh.add_history(&line);
            }
            let flow = sh.exec_script(&line);
            match flow {
                Flow::Exit(n) => break n,
                Flow::Return(n) => break n,
                Flow::Break(_) | Flow::Continue(_) => {
                    sh.err("break/continue outside a loop");
                }
                Flow::Normal => {}
            }
        }
        if eof {
            break sh.status;
        }
    };
    sh.status = result;
    sh.run_exit_trap();
    let result = sh.status;
    if sh.interactive {
        sh.history_shutdown();
        sh.restore_terminal_on_exit();
    }
    result
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = collect_args(argc, argv);
    let mut sh = Shell::new();
    if let Some(a0) = args.first() {
        sh.arg0 = a0.clone();
    }
    if args.len() >= 2 && args[1] == "--selftest" {
        return selftest();
    }
    let mut i = 1usize;
    let mut command: Option<String> = None;
    let mut want_stdin = false;
    let mut interactive = false;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        } else if a == "-c" {
            if i + 1 >= args.len() {
                sh.err("-c requires a command string");
                return 2;
            }
            command = Some(args[i + 1].clone());
            i += 2;
            break;
        } else if a == "-s" {
            want_stdin = true;
            i += 1;
        } else if a == "-i" {
            interactive = true;
            i += 1;
        } else if a == "-x" {
            sh.xtrace = true;
            i += 1;
        } else if a == "-e" {
            sh.exit_on_error = true;
            i += 1;
        } else if a == "-u" {
            sh.nounset = true;
            i += 1;
        } else if a.starts_with('-') && a.len() > 1 {
            sh.err(&format!("unknown option: {}", a));
            return 2;
        } else {
            break;
        }
    }
    sh.interactive = interactive;
    if let Some(src) = command {
        if i < args.len() {
            sh.arg0 = args[i].clone();
            i += 1;
        }
        sh.positional = args[i..].to_vec();
        let flow = sh.exec_script(&src);
        let status = match flow {
            Flow::Exit(n) => n,
            Flow::Return(n) => n,
            _ => sh.status,
        };
        sh.status = status;
        sh.run_exit_trap();
        return sh.status;
    }
    if i < args.len() {
        let script = args[i].clone();
        i += 1;
        return run_script_file(&mut sh, &script, &args[i..]);
    }
    if want_stdin || !interactive {
        return run_stdin(&mut sh);
    }
    run_stdin(&mut sh)
}
