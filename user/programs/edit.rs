// edit: a nano-compatible native TUI text editor for FerrumOS.
//
// 100% native ABI: no libc, no curses, no external editor or library.  The
// screen is ANSI/VT100; fd 0 is put into noncanonical mode with ECHO off and
// ISIG kept on (Ctrl-C/^\ still signal).  The exact saved termios is restored
// on every normal, error and fatal-signal exit path.
//
// Implemented editor surface (nano default key names in parentheses):
//   movement: arrows, Home/End, PgUp/PgDn, Ctrl-A/E/P/N/F/B/V/Y, M-\ M-/
//   editing:  insert, Enter, Backspace, Delete, Tab, Ctrl-D, word delete
//   mark:     Ctrl-^ or M-A, selection highlight, Esc cancels
//   mouse:    click places the caret, drag selects, release keeps the
//             selection (SGR 1006 reports plus the x10 fallback)
//   kill:     Ctrl-K cut line/selection, M-6 copy line/selection, M-T cut to
//             end, Ctrl-U paste (uncut), 256 KiB clipboard
//   undo:     M-U undo, M-E redo (bounded 1 MiB edit journal, grouped typing)
//   files:    Ctrl-O write, M-S write-as, Ctrl-R read/insert file
//   search:   Ctrl-W where-is (literal or a small ERE subset), M-W repeat
//   replace:  Ctrl-\ replace with y/n/all/cancel
//   goto:     Ctrl-_ line[,column], M-\ first line, M-/ last line
//   format:   Ctrl-J justify paragraph, M-} indent, M-{ unindent
//   options:  M-I autoindent, M-C case-insensitive search
//   screen:   Ctrl-L redraw, Ctrl-G scrollable help, Ctrl-C position report
//   exit:     Ctrl-X with save/discard/cancel confirmation
//
// Bounds: 256 KiB (262144-byte) buffer, 127-byte native paths, 1 MiB undo
// journal, 32 KiB justify scratch.  Cursor movement and deletion are UTF-8
// code-point aware; the regex engine matches bytes and replacement ranges are
// widened to code-point boundaries so multibyte text is never split.
//
// Honest limits versus GNU nano: one buffer (no tabs/multiple file buffers),
// no nanorc, syntax highlighting, file browser, spell checker, external
// command execution, soft wrap, position history or locking.  Mouse support
// is bounded to caret placement and left-button selection; there is no wheel,
// right-click menu, double-click word selection or system clipboard.  Search
// supports literals plus ., *, +, ?, [], ^, $, and backslash escapes; there
// are no groups, alternation or backreferences.  Long lines scroll
// horizontally instead of wrapping.
#![no_std]
#![no_main]

include!("../userlib.rs");

const EDIT_MAX: usize = 256 * 1024;
const CLIP_MAX: usize = 256 * 1024;
const IO_MAX: usize = 256 * 1024;
const SCRATCH_MAX: usize = 32 * 1024;
const LOG_MAX: usize = 1024 * 1024;
const LOG_HDR: usize = 9;
const NAME_MAX: usize = 127;
const PAT_MAX: usize = 128;
const MSG_MAX: usize = 224;
const RX_STEP_LIMIT: u32 = 8_000_000;

const EPERM_OR_INVAL: isize = -1;
const EINVAL_: isize = -22;
const ENOENT_VFS: isize = -2;
const ENOENT_STAT: isize = -3;
const ENOMEM_: isize = -2;
const EEXIST_: isize = -17;
const EACCES_: isize = -13;
const EBUSY_: isize = -16;
const EXDEV_: isize = -18;
const ENOTDIR_: isize = -20;
const EISDIR_: isize = -21;
const ENOSPC_: isize = -28;
const EROFS_: isize = -30;
const ENAMETOOLONG_: isize = -36;
const ENOTEMPTY_: isize = -39;
const ELOOP_: isize = -40;

static mut BUF: [u8; EDIT_MAX] = [0; EDIT_MAX];
static mut LEN: usize = 0;
static mut CURSOR: usize = 0;
static mut TOP: usize = 0;
static mut LEFT: usize = 0;
static mut NAME: [u8; NAME_MAX + 1] = [0; NAME_MAX + 1];
static mut NLEN: usize = 0;
static mut MODIFIED: bool = false;
static mut MARK_ON: bool = false;
static mut MARK: usize = 0;
static mut CLIP: [u8; CLIP_MAX] = [0; CLIP_MAX];
static mut CLIPLEN: usize = 0;
static mut IO: [u8; IO_MAX] = [0; IO_MAX];
static mut SCRATCH: [u8; SCRATCH_MAX] = [0; SCRATCH_MAX];
static mut LOG: [u8; LOG_MAX] = [0; LOG_MAX];
static mut LOGLEN: usize = 0;
static mut LOGPOS: usize = 0;
static mut LAST_VALID: bool = false;
static mut LAST_START: usize = 0;
static mut LAST_KIND: u8 = 0;
static mut LAST_OFF: usize = 0;
static mut LAST_LEN: usize = 0;
static mut LAST_PAT: [u8; PAT_MAX] = [0; PAT_MAX];
static mut LAST_PATLEN: usize = 0;
static mut LAST_REPL: [u8; PAT_MAX] = [0; PAT_MAX];
static mut LAST_REPLLEN: usize = 0;
static mut CASE_INSENSITIVE: bool = false;
static mut AUTOINDENT: bool = false;
static mut SAVED_HASH: u64 = 0;
static mut SAVED_LEN: usize = 0;
static mut MSG: [u8; MSG_MAX] = [0; MSG_MAX];
static mut MSGLEN: usize = 0;
static mut MSGERR: bool = false;
static mut ROWS: usize = 24;
static mut COLS: usize = 80;
static mut SAVED: Termios = Termios::zeroed();
static mut SAVED_OK: bool = false;
static mut HELP_TOP: usize = 0;
static mut DUMB: bool = false;
static mut CUR_ROW: usize = 0;
static mut CUR_COL: usize = 0;
static mut MOUSE_ON: bool = false;
static mut MOUSE_DRAG: bool = false;

fn buf() -> &'static mut [u8] {
    unsafe { core::slice::from_raw_parts_mut(core::ptr::addr_of_mut!(BUF) as *mut u8, EDIT_MAX) }
}

fn io() -> &'static mut [u8] {
    unsafe { core::slice::from_raw_parts_mut(core::ptr::addr_of_mut!(IO) as *mut u8, IO_MAX) }
}

fn scratch() -> &'static mut [u8] {
    unsafe {
        core::slice::from_raw_parts_mut(core::ptr::addr_of_mut!(SCRATCH) as *mut u8, SCRATCH_MAX)
    }
}

fn log() -> &'static mut [u8] {
    unsafe { core::slice::from_raw_parts_mut(core::ptr::addr_of_mut!(LOG) as *mut u8, LOG_MAX) }
}

fn len() -> usize {
    unsafe { LEN }
}
fn set_len(n: usize) {
    unsafe { LEN = n }
}
fn cursor() -> usize {
    unsafe { CURSOR }
}
fn set_cursor(n: usize) {
    unsafe { CURSOR = n.min(len()) }
}
fn modified() -> bool {
    unsafe { MODIFIED }
}
fn set_modified(v: bool) {
    unsafe { MODIFIED = v }
}
fn mark_on() -> bool {
    unsafe { MARK_ON }
}
fn mark_pos() -> usize {
    unsafe { MARK }
}
fn set_mark(on: bool, at: usize) {
    unsafe {
        MARK_ON = on;
        MARK = at.min(len());
    }
}
fn autoindent() -> bool {
    unsafe { AUTOINDENT }
}
fn mouse_drag() -> bool {
    unsafe { MOUSE_DRAG }
}
fn set_mouse_drag(on: bool) {
    unsafe { MOUSE_DRAG = on };
}
fn case_insensitive() -> bool {
    unsafe { CASE_INSENSITIVE }
}

fn name_slice() -> &'static [u8] {
    unsafe { core::slice::from_raw_parts(core::ptr::addr_of!(NAME) as *const u8, NLEN) }
}
fn has_name() -> bool {
    unsafe { NLEN > 0 }
}
fn set_name(n: &[u8]) -> bool {
    if n.len() > NAME_MAX {
        return false;
    }
    unsafe {
        let dst = core::ptr::addr_of_mut!(NAME) as *mut u8;
        core::ptr::copy_nonoverlapping(n.as_ptr(), dst, n.len());
        NLEN = n.len();
    }
    true
}

fn msg_slice() -> &'static [u8] {
    unsafe { core::slice::from_raw_parts(core::ptr::addr_of!(MSG) as *const u8, MSGLEN) }
}
fn clear_msg() {
    unsafe {
        MSGLEN = 0;
        MSGERR = false;
    }
}
fn set_msg(text: &[u8], err: bool) {
    unsafe {
        let dst = core::ptr::addr_of_mut!(MSG) as *mut u8;
        let n = text.len().min(MSG_MAX);
        core::ptr::copy_nonoverlapping(text.as_ptr(), dst, n);
        MSGLEN = n;
        MSGERR = err;
    }
}

fn set_path_msg(prefix: &[u8], path: &[u8], suffix: &[u8], err: bool) {
    let mut m = [0u8; MSG_MAX];
    let mut n = 0usize;
    for part in [prefix, path, suffix] {
        let take = part.len().min(MSG_MAX.saturating_sub(n));
        m[n..n + take].copy_from_slice(&part[..take]);
        n += take;
        if n >= MSG_MAX {
            break;
        }
    }
    set_msg(&m[..n], err);
}

fn err_text(code: isize) -> &'static [u8] {
    if code == ENOENT_VFS || code == ENOENT_STAT {
        return b"no such file or directory";
    }
    match code {
        EACCES_ => b"permission denied",
        EISDIR_ => b"is a directory",
        ENOTDIR_ => b"not a directory",
        EEXIST_ => b"file exists",
        EROFS_ => b"read-only filesystem",
        ENOSPC_ => b"no space left on device",
        EBUSY_ => b"device busy",
        EXDEV_ => b"cross-device operation",
        ENAMETOOLONG_ => b"name too long",
        ENOTEMPTY_ => b"directory not empty",
        ELOOP_ => b"too many symbolic links",
        ENOMEM_ => b"out of memory",
        EINVAL_ => b"invalid argument",
        EPERM_OR_INVAL => b"invalid argument or not permitted",
        _ => b"input/output error",
    }
}

// ---------------------------------------------------------------------------
// UTF-8 / line helpers
// ---------------------------------------------------------------------------

fn is_cont(b: u8) -> bool {
    b & 0xC0 == 0x80
}

fn is_space(b: u8) -> bool {
    b == b' ' || b == b'\t' || b == b'\n' || b == b'\r'
}

fn prev_boundary(pos: usize) -> usize {
    if pos == 0 {
        return 0;
    }
    let b = buf();
    let mut p = pos - 1;
    while p > 0 && is_cont(b[p]) {
        p -= 1;
    }
    p
}

fn next_boundary(pos: usize) -> usize {
    let n = len();
    if pos >= n {
        return n;
    }
    let b = buf();
    let mut p = pos + 1;
    while p < n && is_cont(b[p]) {
        p += 1;
    }
    p
}

fn line_start(pos: usize) -> usize {
    let b = buf();
    let mut p = pos.min(len());
    while p > 0 && b[p - 1] != b'\n' {
        p -= 1;
    }
    p
}

fn line_end(pos: usize) -> usize {
    let b = buf();
    let n = len();
    let mut p = pos.min(n);
    while p < n && b[p] != b'\n' {
        p += 1;
    }
    p
}

fn line_index(pos: usize) -> usize {
    let b = buf();
    let n = pos.min(len());
    let mut lines = 0usize;
    let mut i = 0usize;
    while i < n {
        if b[i] == b'\n' {
            lines += 1;
        }
        i += 1;
    }
    lines
}

fn total_lines() -> usize {
    let b = buf();
    let n = len();
    let mut lines = 1usize;
    let mut i = 0usize;
    while i < n {
        if b[i] == b'\n' {
            lines += 1;
        }
        i += 1;
    }
    lines
}

fn line_start_index(index: usize) -> usize {
    if index == 0 {
        return 0;
    }
    let b = buf();
    let n = len();
    let mut seen = 0usize;
    let mut i = 0usize;
    while i < n {
        if b[i] == b'\n' {
            seen += 1;
            if seen == index {
                return i + 1;
            }
        }
        i += 1;
    }
    n
}

fn visual_col(pos: usize) -> usize {
    let b = buf();
    let start = line_start(pos);
    let mut col = 0usize;
    let mut i = start;
    while i < pos.min(len()) {
        if b[i] == b'\t' {
            col = (col / 8 + 1) * 8;
        } else if !is_cont(b[i]) {
            col += 1;
        }
        i += 1;
    }
    col
}

fn pos_at_visual(start: usize, target: usize) -> usize {
    let b = buf();
    let n = len();
    let mut col = 0usize;
    let mut i = start;
    while i < n {
        if b[i] == b'\n' {
            break;
        }
        let next_col = if b[i] == b'\t' {
            (col / 8 + 1) * 8
        } else if is_cont(b[i]) {
            col
        } else {
            col + 1
        };
        if next_col > target {
            return i;
        }
        col = next_col;
        i += 1;
    }
    i
}

fn line_blank(start: usize, end: usize) -> bool {
    let b = buf();
    let mut i = start;
    while i < end {
        if b[i] != b' ' && b[i] != b'\t' && b[i] != b'\r' {
            return false;
        }
        i += 1;
    }
    true
}

// ---------------------------------------------------------------------------
// Undo journal: entries are [kind u8, offset u32, len u32, payload...].
// kind 1 = insert (undo deletes), kind 2 = delete (undo inserts).
// Consecutive same-direction typing is grouped up to 1 KiB per entry.
// ---------------------------------------------------------------------------

fn get_u32(data: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}

fn put_u32(data: &mut [u8], off: usize, v: u32) {
    data[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn log_reset() {
    unsafe {
        LOGLEN = 0;
        LOGPOS = 0;
        LAST_VALID = false;
    }
}

fn log_record(kind: u8, off: usize, data: &[u8], group: bool) -> bool {
    if data.is_empty() {
        return true;
    }
    let lg = log();
    unsafe {
        LOGLEN = LOGPOS;
        if group
            && LAST_VALID
            && LAST_KIND == kind
            && LOGLEN == LAST_START + LOG_HDR + LAST_LEN
            && LAST_LEN + data.len() <= 1024
            && ((kind == 1 && off == LAST_OFF + LAST_LEN)
                || (kind == 2 && off == LAST_OFF))
        {
            let at = LAST_START + LOG_HDR + LAST_LEN;
            if at + data.len() > LOG_MAX {
                log_reset();
            } else {
                lg[at..at + data.len()].copy_from_slice(data);
                LAST_LEN += data.len();
                put_u32(lg, LAST_START + 5, LAST_LEN as u32);
                LOGLEN = at + data.len();
                LOGPOS = LOGLEN;
                return true;
            }
        }
        if LOGLEN + LOG_HDR + data.len() > LOG_MAX {
            log_reset();
            if LOG_HDR + data.len() > LOG_MAX {
                return false;
            }
        }
        let start = LOGLEN;
        lg[start] = kind;
        put_u32(lg, start + 1, off as u32);
        put_u32(lg, start + 5, data.len() as u32);
        lg[start + LOG_HDR..start + LOG_HDR + data.len()].copy_from_slice(data);
        LOGLEN = start + LOG_HDR + data.len();
        LOGPOS = LOGLEN;
        LAST_VALID = true;
        LAST_START = start;
        LAST_KIND = kind;
        LAST_OFF = off;
        LAST_LEN = data.len();
        true
    }
}

fn log_last() -> Option<(usize, u8, usize, usize)> {
    let lg = log();
    unsafe {
        let mut p = 0usize;
        let mut last = None;
        while p + LOG_HDR <= LOGPOS {
            let l = get_u32(lg, p + 5) as usize;
            if p + LOG_HDR + l > LOGPOS {
                break;
            }
            last = Some((p, lg[p], get_u32(lg, p + 1) as usize, l));
            p += LOG_HDR + l;
        }
        last
    }
}

fn raw_insert(pos: usize, data: &[u8]) -> bool {
    let n = len();
    if data.is_empty() {
        return true;
    }
    if pos > n || data.len() > EDIT_MAX - n {
        return false;
    }
    let b = buf();
    let mut i = n;
    while i > pos {
        i -= 1;
        b[i + data.len()] = b[i];
    }
    b[pos..pos + data.len()].copy_from_slice(data);
    set_len(n + data.len());
    true
}

fn raw_delete(start: usize, end: usize) -> bool {
    let n = len();
    if start >= end || end > n {
        return false;
    }
    let b = buf();
    let mut i = end;
    while i < n {
        b[i - (end - start)] = b[i];
        i += 1;
    }
    set_len(n - (end - start));
    if cursor() > start {
        set_cursor(cursor().saturating_sub(end - start));
    }
    set_cursor(cursor());
    true
}

fn buffer_hash() -> u64 {
    let b = buf();
    let n = len();
    let mut h = 0xcbf29ce484222325u64;
    let mut i = 0usize;
    while i < n {
        h ^= b[i] as u64;
        h = h.wrapping_mul(0x100000001b3);
        i += 1;
    }
    h
}

fn mark_saved() {
    unsafe {
        SAVED_HASH = buffer_hash();
        SAVED_LEN = LEN;
    }
}

fn dirty_against_disk() -> bool {
    unsafe { LEN != SAVED_LEN || buffer_hash() != SAVED_HASH }
}

fn after_undo_redo() {
    set_modified(dirty_against_disk());
    unsafe { LAST_VALID = false; }
    set_mark(false, 0);
    clear_msg();
    if cursor() > len() {
        set_cursor(len());
    }
}

fn undo() {
    let Some((start, kind, off, l)) = log_last() else {
        set_msg(b"Nothing to undo", false);
        return;
    };
    let lg = log();
    let payload_at = start + LOG_HDR;
    if kind == 1 {
        if !raw_delete(off, off + l) {
            set_msg(b"Undo failed: inconsistent journal", true);
            return;
        }
        set_cursor(off);
    } else {
        let data = unsafe {
            core::slice::from_raw_parts((core::ptr::addr_of!(LOG) as *const u8).add(payload_at), l)
        };
        if !raw_insert(off, data) {
            set_msg(b"Undo failed: buffer full", true);
            return;
        }
        set_cursor(off + l);
    }
    let _ = lg;
    unsafe { LOGPOS = start };
    after_undo_redo();
    set_msg(b"Undo", false);
}

fn redo() {
    unsafe {
        if LOGPOS >= LOGLEN || LOGPOS + LOG_HDR > LOGLEN {
            set_msg(b"Nothing to redo", false);
            return;
        }
    }
    let lg = log();
    let start = unsafe { LOGPOS };
    let kind = lg[start];
    let off = get_u32(lg, start + 1) as usize;
    let l = get_u32(lg, start + 5) as usize;
    let payload_at = start + LOG_HDR;
    if payload_at + l > unsafe { LOGLEN } {
        set_msg(b"Redo failed: inconsistent journal", true);
        return;
    }
    if kind == 1 {
        let data = unsafe {
            core::slice::from_raw_parts((core::ptr::addr_of!(LOG) as *const u8).add(payload_at), l)
        };
        if !raw_insert(off, data) {
            set_msg(b"Redo failed: buffer full", true);
            return;
        }
        set_cursor(off + l);
    } else {
        if !raw_delete(off, off + l) {
            set_msg(b"Redo failed: inconsistent journal", true);
            return;
        }
        set_cursor(off);
    }
    unsafe { LOGPOS = start + LOG_HDR + l };
    after_undo_redo();
    set_msg(b"Redo", false);
}

// ---------------------------------------------------------------------------
// Edits
// ---------------------------------------------------------------------------

fn selection() -> Option<(usize, usize)> {
    if !mark_on() || mark_pos() == cursor() {
        return None;
    }
    let c = cursor();
    let m = mark_pos().min(len());
    if c < m {
        Some((c, m))
    } else {
        Some((m, c))
    }
}

fn delete_range(start: usize, end: usize, group: bool) -> bool {
    if start >= end || end > len() {
        return false;
    }
    let b = buf();
    let data = unsafe {
        core::slice::from_raw_parts(b.as_ptr().add(start), end - start)
    };
    log_record(2, start, data, group);
    if !raw_delete(start, end) {
        return false;
    }
    set_cursor(start);
    set_mark(false, 0);
    set_modified(true);
    clear_msg();
    true
}

fn insert_bytes(data: &[u8], group: bool) -> bool {
    if data.is_empty() {
        return true;
    }
    if let Some((s, e)) = selection() {
        delete_range(s, e, false);
        set_cursor(s);
    }
    let n = len();
    if data.len() > EDIT_MAX - n {
        set_msg(b"Buffer full (262144 byte limit)", true);
        return false;
    }
    let off = cursor();
    log_record(1, off, data, group);
    if !raw_insert(off, data) {
        set_msg(b"Buffer full (262144 byte limit)", true);
        return false;
    }
    set_cursor(off + data.len());
    set_mark(false, 0);
    set_modified(true);
    clear_msg();
    true
}

fn delete_selection_or(group: bool) -> bool {
    if let Some((s, e)) = selection() {
        return delete_range(s, e, group);
    }
    false
}

fn copy_region(start: usize, end: usize) -> bool {
    if start >= end || end > len() {
        return false;
    }
    if end - start > CLIP_MAX {
        set_msg(b"Selection too large for the clipboard (262144 bytes)", true);
        return false;
    }
    let b = buf();
    unsafe {
        let dst = core::ptr::addr_of_mut!(CLIP) as *mut u8;
        core::ptr::copy_nonoverlapping(b.as_ptr().add(start), dst, end - start);
        CLIPLEN = end - start;
    }
    let mut m = [0u8; 48];
    let mut n = 0usize;
    sb_push(&mut m, &mut n, b"Copied ");
    sb_num(&mut m, &mut n, end - start);
    sb_push(&mut m, &mut n, b" bytes");
    set_msg(&m[..n], false);
    true
}

fn copy_line_or_selection() {
    if let Some((s, e)) = selection() {
        let _ = copy_region(s, e);
    } else {
        let s = line_start(cursor());
        let end = line_end(cursor());
        let e = if end < len() { end + 1 } else { end };
        let _ = copy_region(s, e);
    }
    set_mark(false, 0);
}

fn cut_to_end() {
    let s = cursor();
    let e = len();
    if s >= e {
        set_msg(b"Nothing to cut", false);
        return;
    }
    let _ = copy_region(s, e);
    delete_range(s, e, false);
    set_msg(b"Cut to end of buffer", false);
}

fn cut_line_or_selection() {
    if let Some((s, e)) = selection() {
        let _ = copy_region(s, e);
        delete_range(s, e, false);
        set_msg(b"Cut selection", false);
        return;
    }
    let s = line_start(cursor());
    let end = line_end(cursor());
    let e = if end < len() { end + 1 } else { end };
    if s == e {
        set_msg(b"Nothing to cut", false);
        return;
    }
    let _ = copy_region(s, e);
    delete_range(s, e, false);
    set_cursor(s.min(len()));
    let mut m = [0u8; 48];
    let mut n = 0usize;
    sb_push(&mut m, &mut n, b"Cut ");
    sb_num(&mut m, &mut n, e - s);
    sb_push(&mut m, &mut n, b" bytes");
    set_msg(&m[..n], false);
}

fn paste() {
    let n = unsafe { CLIPLEN };
    if n == 0 {
        set_msg(b"Cut buffer is empty", false);
        return;
    }
    let data = unsafe { core::slice::from_raw_parts(core::ptr::addr_of!(CLIP) as *const u8, n) };
    if insert_bytes(data, false) {
        let mut m = [0u8; 48];
        let mut c = 0usize;
        sb_push(&mut m, &mut c, b"Pasted ");
        sb_num(&mut m, &mut c, n);
        sb_push(&mut m, &mut c, b" bytes");
        set_msg(&m[..c], false);
    }
}

fn toggle_mark() {
    if mark_on() {
        set_mark(false, 0);
        set_msg(b"Mark unset", false);
    } else {
        set_mark(true, cursor());
        set_msg(b"Mark set", false);
    }
}

// ---------------------------------------------------------------------------
// Mouse: click places the caret, drag extends the mark, release finalises.
// ---------------------------------------------------------------------------

/// Map a 1-based screen cell to a buffer offset.  Coordinates outside the
/// text grid are clamped, so a drag past any edge extends to the nearest
/// character instead of wrapping into the gutter or the status bars.
fn mouse_pos(m: &Mouse) -> usize {
    let total = total_lines();
    let visible = content_rows();
    let top = unsafe { TOP };
    let row = m.y.saturating_sub(2).min(visible.saturating_sub(1));
    let line = (top + row).min(total.saturating_sub(1));
    let gutter = gutter_width();
    let left = unsafe { LEFT };
    let vcol = if m.x > gutter {
        left + (m.x - gutter - 1)
    } else {
        0
    };
    let start = line_start_index(line);
    pos_at_visual(start, vcol).min(line_end(start))
}

fn handle_mouse(m: Mouse) {
    match m.kind {
        M_KIND_PRESS => {
            // Only the left button edits; the wheel, right and middle
            // buttons are reported but deliberately unbound.
            if m.button != M_BTN_LEFT {
                return;
            }
            // A press outside the text grid (title/status/shortcut bars) is
            // ignored rather than teleporting the caret to an edge row.
            if m.y < 2 || m.y >= 2 + content_rows() {
                return;
            }
            let p = mouse_pos(&m);
            set_cursor(p);
            set_mark(true, p);
            set_mouse_drag(true);
            clear_msg();
        }
        M_KIND_DRAG => {
            if !mouse_drag() {
                return;
            }
            if m.button != M_BTN_LEFT {
                return;
            }
            set_cursor(mouse_pos(&m));
        }
        M_KIND_RELEASE => {
            if !mouse_drag() {
                return;
            }
            set_mouse_drag(false);
            set_cursor(mouse_pos(&m));
            match selection() {
                Some((s, e)) => {
                    let mut msg = [0u8; 64];
                    let mut n = 0usize;
                    sb_push(&mut msg, &mut n, b"Selected ");
                    sb_num(&mut msg, &mut n, e - s);
                    sb_push(&mut msg, &mut n, b" bytes (^K cut, M-6 copy)");
                    set_msg(&msg[..n], false);
                }
                // A plain click is a caret move, not a one-character mark.
                None => set_mark(false, 0),
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Movement
// ---------------------------------------------------------------------------

fn content_rows() -> usize {
    unsafe { ROWS.saturating_sub(4).max(1) }
}

fn move_char(delta: isize) {
    let pos = cursor();
    if delta < 0 {
        set_cursor(prev_boundary(pos));
    } else if pos < len() {
        set_cursor(next_boundary(pos));
    }
    clear_msg();
}

fn move_vertical(lines: isize) {
    let total = total_lines() as isize;
    let cur = line_index(cursor()) as isize;
    let target = (cur + lines).clamp(0, total - 1) as usize;
    let col = visual_col(cursor());
    let start = line_start_index(target);
    set_cursor(pos_at_visual(start, col));
    clear_msg();
}

fn home() {
    set_cursor(line_start(cursor()));
    clear_msg();
}

fn end_of_line() {
    set_cursor(line_end(cursor()));
    clear_msg();
}

fn first_line() {
    set_cursor(0);
    unsafe { TOP = 0; }
    clear_msg();
}

fn last_line() {
    set_cursor(len());
    clear_msg();
}

fn next_word_start(pos: usize) -> usize {
    let b = buf();
    let n = len();
    let mut p = pos;
    if p < n && !is_space(b[p]) {
        while p < n && !is_space(b[p]) {
            p += 1;
        }
    }
    while p < n && is_space(b[p]) && b[p] != b'\n' {
        p += 1;
    }
    if p == pos && p < n {
        p = next_boundary(p);
    }
    p
}

fn prev_word_start(pos: usize) -> usize {
    let b = buf();
    let mut p = pos;
    while p > 0 && is_space(b[p - 1]) && b[p - 1] != b'\n' {
        p -= 1;
    }
    while p > 0 && !is_space(b[p - 1]) {
        p -= 1;
    }
    p
}

fn word_forward() {
    set_cursor(next_word_start(cursor()));
    clear_msg();
}

fn word_backward() {
    set_cursor(prev_word_start(cursor()));
    clear_msg();
}

fn delete_word_forward() {
    let s = cursor();
    let e = next_word_start(s);
    if e > s {
        delete_range(s, e, false);
    } else if s < len() {
        delete_range(s, next_boundary(s), false);
    }
}

fn delete_word_backward() {
    let s = prev_word_start(cursor());
    let e = cursor();
    if e > s {
        delete_range(s, e, false);
    }
}

fn cursor_report() {
    let mut m = [0u8; 96];
    let mut n = 0usize;
    sb_push(&mut m, &mut n, b"Line ");
    sb_num(&mut m, &mut n, line_index(cursor()) + 1);
    sb_push(&mut m, &mut n, b", Col ");
    sb_num(&mut m, &mut n, visual_col(cursor()) + 1);
    sb_push(&mut m, &mut n, b", Byte ");
    sb_num(&mut m, &mut n, cursor());
    sb_push(&mut m, &mut n, b" of ");
    sb_num(&mut m, &mut n, len());
    set_msg(&m[..n], false);
}

// ---------------------------------------------------------------------------
// Screen output
// ---------------------------------------------------------------------------

fn out(s: &[u8]) {
    write_all(1, s);
}

fn out_num(mut n: usize) {
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    if n == 0 {
        out(b"0");
        return;
    }
    while n > 0 && i > 0 {
        i -= 1;
        tmp[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    out(&tmp[i..]);
}

fn goto(row: usize, col: usize) {
    let row = row.max(1) - 1;
    let col = col.max(1) - 1;
    if unsafe { DUMB } {
        // The in-tree Ferrum Terminal accepts only single-parameter CSI
        // sequences; building every position from home/CR and one-step
        // up/down/right keeps the TUI correct there and stays valid ANSI.
        let mut r = unsafe { CUR_ROW };
        if row < r {
            out(b"\x1b[H");
            r = 0;
            unsafe { CUR_COL = 0 };
        }
        while r < row {
            out(b"\x1b[B");
            r += 1;
        }
        out(b"\r");
        let mut c = 0usize;
        while c < col {
            out(b"\x1b[C");
            c += 1;
        }
        unsafe {
            CUR_ROW = row;
            CUR_COL = col;
        }
        return;
    }
    out(b"\x1b[");
    out_num(row + 1);
    out(b";");
    out_num(col + 1);
    out(b"H");
}

fn screen_home() {
    out(b"\x1b[H");
    unsafe {
        CUR_ROW = 0;
        CUR_COL = 0;
    }
}

fn dumb() -> bool {
    unsafe { DUMB }
}

fn style_bar() {
    out(if dumb() { b"\x1b[7m" } else { b"\x1b[44;97m" });
}
fn style_status() {
    out(if dumb() { b"\x1b[7m" } else { b"\x1b[100;97m" });
}
fn style_error() {
    out(if dumb() { b"\x1b[7m" } else { b"\x1b[41;97m" });
}
fn style_gutter() {
    out(if dumb() { b"\x1b[1m" } else { b"\x1b[90m" });
}
fn style_help_head() {
    out(if dumb() { b"\x1b[1m" } else { b"\x1b[1;36m" });
}
fn style_reset() {
    out(b"\x1b[0m");
}
fn reverse_off() {
    out(if dumb() { b"\x1b[0m" } else { b"\x1b[27m" });
}

fn sb_push(sb: &mut [u8], n: &mut usize, data: &[u8]) {
    let take = data.len().min(sb.len().saturating_sub(*n));
    sb[*n..*n + take].copy_from_slice(&data[..take]);
    *n += take;
}

fn sb_num(sb: &mut [u8], n: &mut usize, mut v: usize) {
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    if v == 0 {
        sb_push(sb, n, b"0");
        return;
    }
    while v > 0 && i > 0 {
        i -= 1;
        tmp[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    sb_push(sb, n, &tmp[i..]);
}

fn digits(mut n: usize) -> usize {
    let mut d = 1usize;
    while n >= 10 {
        n /= 10;
        d += 1;
    }
    d
}

fn gutter_width() -> usize {
    digits(total_lines()).max(3) + 1
}

fn query_size() {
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
        return;
    }
    // The in-tree Ferrum Terminal reports the window height but renders two
    // fewer rows because its titlebar/status strip are outside the cell grid.
    // Reserve those two rows in the minimal (TERM=dumb) layout so the status
    // and both shortcut bars stay visible.
    if dumb() {
        rows = rows.saturating_sub(2);
    }
    unsafe {
        ROWS = rows.clamp(6, 200);
        COLS = cols.clamp(20, 500);
    }
}

fn draw_title() {
    let cols = unsafe { COLS };
    let mut sb = [0u8; 512];
    let mut n = 0usize;
    sb_push(&mut sb, &mut n, b" FerrumOS edit  ");
    if has_name() {
        sb_push(&mut sb, &mut n, name_slice());
    } else {
        sb_push(&mut sb, &mut n, b"[No Name]");
    }
    if modified() {
        sb_push(&mut sb, &mut n, b"  [Modified]");
    }
    let mut right = [0u8; 64];
    let mut rn = 0usize;
    sb_push(&mut right, &mut rn, b"Ln ");
    sb_num(&mut right, &mut rn, line_index(cursor()) + 1);
    sb_push(&mut right, &mut rn, b"/");
    sb_num(&mut right, &mut rn, total_lines());
    sb_push(&mut right, &mut rn, b"  Col ");
    sb_num(&mut right, &mut rn, visual_col(cursor()) + 1);
    sb_push(&mut right, &mut rn, b" ");
    let pad = cols.saturating_sub(n + rn + 1);
    let spaces = [b' '; 64];
    let mut p = pad;
    while p > 0 {
        let take = p.min(spaces.len());
        sb_push(&mut sb, &mut n, &spaces[..take]);
        p -= take;
    }
    sb_push(&mut sb, &mut n, &right[..rn]);
    goto(1, 1);
    style_bar();
    out(b"\x1b[K");
    out(&sb[..n.min(cols.saturating_sub(1))]);
    style_reset();
}

fn selected_byte(index: usize) -> bool {
    if let Some((s, e)) = selection() {
        index >= s && index < e
    } else {
        false
    }
}

fn draw_text_row(screen_row: usize, line_idx: usize) {
    let cols = unsafe { COLS };
    let gutter = gutter_width();
    goto(screen_row + 2, 1);
    out(b"\x1b[K");
    let total = total_lines();
    if line_idx >= total {
        return;
    }
    // Gutter: dim line number, then a separator space.
    style_gutter();
    let d = gutter.saturating_sub(1);
    let num = line_idx + 1;
    let nd = digits(num);
    let mut pad = d.saturating_sub(nd);
    while pad > 0 {
        out(b" ");
        pad -= 1;
    }
    out_num(num);
    out(b" ");
    style_reset();

    let start = line_start_index(line_idx);
    let end = line_end(start);
    let b = buf();
    let avail = cols.saturating_sub(gutter).max(1);
    let left = unsafe { LEFT };
    let mut i = start;
    let mut vcol = 0usize;
    let mut used = 0usize;
    let mut in_sel = false;
    while i < end && used < avail {
        let ch = b[i];
        if ch == b'\t' {
            let next = (vcol / 8 + 1) * 8;
            if next > left {
                let mut spaces = (next - vcol.max(left)).min(avail - used);
                let sel = selected_byte(i);
                if sel != in_sel {
                    if sel { out(b"\x1b[7m") } else { reverse_off() };
                    in_sel = sel;
                }
                let tab = [b' '; 8];
                while spaces > 0 {
                    let take = spaces.min(8);
                    out(&tab[..take]);
                    spaces -= take;
                    used += take;
                }
            }
            vcol = next;
            i += 1;
            continue;
        }
        let width_bytes = if is_cont(ch) { 1 } else { next_boundary(i) - i };
        let width = if is_cont(ch) { 0 } else { 1 };
        if vcol >= left {
            if used + width > avail {
                break;
            }
            let sel = selected_byte(i);
            if sel != in_sel {
                if sel { out(b"\x1b[7m") } else { reverse_off() };
                in_sel = sel;
            }
            out(&b[i..i + width_bytes]);
            used += width;
        }
        vcol += width;
        i += width_bytes;
    }
    if in_sel {
        reverse_off();
    }
    // Show a selected newline as an inverse cell at the line end.
    if end < len() && selected_byte(end) && used < avail {
        out(b"\x1b[7m \x1b[0m");
    }
}

fn draw_status() {
    let rows = unsafe { ROWS };
    let cols = unsafe { COLS };
    goto(rows.saturating_sub(2).max(1), 1);
    let msg = msg_slice();
    if !msg.is_empty() {
        if unsafe { MSGERR } { style_error() } else { style_bar() };
        out(b"\x1b[K ");
        let take = msg.len().min(cols.saturating_sub(2));
        out(&msg[..take]);
        style_reset();
        return;
    }
    style_status();
    out(b"\x1b[K ");
    let mut sb = [0u8; 200];
    let mut n = 0usize;
    sb_push(&mut sb, &mut n, b"UTF-8");
    if mark_on() {
        sb_push(&mut sb, &mut n, b"  Mark");
    }
    if autoindent() {
        sb_push(&mut sb, &mut n, b"  Autoindent");
    }
    if case_insensitive() {
        sb_push(&mut sb, &mut n, b"  Case-insensitive");
    }
    sb_push(&mut sb, &mut n, b"  Ln ");
    sb_num(&mut sb, &mut n, line_index(cursor()) + 1);
    sb_push(&mut sb, &mut n, b"  Col ");
    sb_num(&mut sb, &mut n, visual_col(cursor()) + 1);
    sb_push(&mut sb, &mut n, b"  B ");
    sb_num(&mut sb, &mut n, cursor());
    sb_push(&mut sb, &mut n, b"/");
    sb_num(&mut sb, &mut n, len());
    let take = n.min(cols.saturating_sub(1));
    out(&sb[..take]);
    style_reset();
}

fn draw_keybar() {
    let rows = unsafe { ROWS };
    let cols = unsafe { COLS };
    let one: &[u8] = b"^G Help ^O Write ^R Read ^W Where ^\\ Replace ^_ Go to M-P Pos";
    let two: &[u8] = b"^K Cut ^U Paste ^J Justify ^T To end ^^ Mark M-U Undo M-E Redo ^X Exit";
    goto(rows.saturating_sub(1).max(1), 1);
    out(b"\x1b[7m\x1b[K");
    out(&one[..one.len().min(cols.saturating_sub(1))]);
    out(b"\x1b[0m");
    goto(rows.max(1), 1);
    out(b"\x1b[7m\x1b[K");
    out(&two[..two.len().min(cols.saturating_sub(1))]);
    out(b"\x1b[0m");
}

fn draw() {
    query_size();
    let cols = unsafe { COLS };
    let total = total_lines();
    let cur_line = line_index(cursor());
    let visible = content_rows();
    let mut top = unsafe { TOP };
    if cur_line < top {
        top = cur_line;
    } else if cur_line >= top + visible {
        top = cur_line + 1 - visible;
    }
    let max_top = total.saturating_sub(visible);
    if top > max_top {
        top = max_top;
    }
    unsafe { TOP = top };

    // Keep the cursor inside the horizontally visible window.
    let gutter = gutter_width();
    let avail = cols.saturating_sub(gutter).max(1);
    let vcol = visual_col(cursor());
    let mut left = unsafe { LEFT };
    if vcol < left {
        left = vcol;
    } else if vcol >= left + avail {
        left = vcol + 1 - avail;
    }
    if left > vcol {
        left = vcol;
    }
    unsafe { LEFT = left };

    if !dumb() {
        out(b"\x1b[?25l");
    }
    screen_home();
    draw_title();
    for r in 0..visible {
        draw_text_row(r, top + r);
    }
    draw_status();
    draw_keybar();
    let screen_row = 2 + (cur_line - top);
    let screen_col = gutter + (vcol - left) + 1;
    goto(screen_row, screen_col.min(cols));
    if !dumb() {
        out(b"\x1b[?25h");
    }
}

fn clear_and_draw() {
    out(b"\x1b[0m\x1b[2J");
    screen_home();
    draw();
}

// ---------------------------------------------------------------------------
// Prompts
// ---------------------------------------------------------------------------

enum Key {
    Char(u8),
    Alt(u8),
    Enter,
    Backspace,
    Delete,
    Insert,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PgUp,
    PgDn,
    Esc,
    Mouse(Mouse),
    Unknown,
}

/// A decoded mouse report.  Coordinates are 1-based screen cells, matching
/// the SGR (`ESC [ < b ; x ; y M|m`) and x10 (`ESC [ M b x y`) wire forms.
#[derive(Clone, Copy)]
struct Mouse {
    /// 0 press, 1 release, 2 drag (button still held), 3 wheel.
    kind: u8,
    /// 0 left, 1 middle, 2 right, 3 wheel up, 4 wheel down.
    button: u8,
    x: usize,
    y: usize,
}

const M_KIND_PRESS: u8 = 0;
const M_KIND_RELEASE: u8 = 1;
const M_KIND_DRAG: u8 = 2;
const M_KIND_WHEEL: u8 = 3;
const M_BTN_LEFT: u8 = 0;

fn mouse_from_bits(bits: u32, x: usize, y: usize, release: bool) -> Mouse {
    let wheel = bits & 64 != 0;
    let motion = bits & 32 != 0;
    let code = (bits & 3) as u8;
    let button = if wheel {
        if code == 0 { 3 } else { 4 }
    } else {
        code
    };
    // Code 3 means "no button": in x10 that is a release, and in SGR a
    // motion report with nothing held.  Never treat it as a drag anchor.
    let no_button = code == 3;
    let kind = if wheel {
        M_KIND_WHEEL
    } else if no_button || release {
        M_KIND_RELEASE
    } else if motion {
        M_KIND_DRAG
    } else {
        M_KIND_PRESS
    };
    Mouse { kind, button, x, y }
}

/// Parse the `b;x;y` body of an SGR mouse report (the final byte is separate).
fn parse_sgr_mouse(body: &[u8], release: bool) -> Option<Mouse> {
    let mut nums = [0u32; 3];
    let mut count = 0usize;
    let mut cur = 0u32;
    let mut digits = false;
    for &b in body {
        if b.is_ascii_digit() {
            cur = cur.saturating_mul(10).saturating_add((b - b'0') as u32);
            digits = true;
        } else if b == b';' {
            if count >= 2 || !digits {
                return None;
            }
            nums[count] = cur;
            count += 1;
            cur = 0;
            digits = false;
        } else {
            return None;
        }
    }
    if count != 2 || !digits {
        return None;
    }
    nums[2] = cur;
    Some(mouse_from_bits(
        nums[0],
        (nums[1].max(1)) as usize,
        (nums[2].max(1)) as usize,
        release,
    ))
}

fn pending_input() -> usize {
    let mut n = 0i32;
    if ioctl_ptr(0, FIONREAD, &mut n) < 0 || n <= 0 {
        0
    } else {
        n as usize
    }
}

fn read_byte_timeout(ms: u32) -> Option<u8> {
    let mut waited = 0u32;
    loop {
        if pending_input() > 0 {
            let mut b = [0u8; 1];
            let n = read(0, &mut b);
            if n == 1 {
                return Some(b[0]);
            }
            if n < 0 && n != EINTR {
                return None;
            }
        }
        if waited >= ms {
            return None;
        }
        sleep(2);
        waited += 2;
    }
}

fn read_byte() -> Option<u8> {
    loop {
        let mut b = [0u8; 1];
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
            sleep(5);
            continue;
        }
        return None;
    }
}

fn read_key() -> Key {
    let c = match read_byte() {
        Some(c) => c,
        None => return Key::Unknown,
    };
    match c {
        0x1b => {
            let b1 = match read_byte_timeout(50) {
                Some(b) => b,
                None => return Key::Esc,
            };
            if b1 == b'[' {
                let first = match read_byte_timeout(50) {
                    Some(b) => b,
                    None => return Key::Esc,
                };
                // SGR mouse report: ESC [ < b ; x ; y M (press/motion) or m
                // (release).  Coordinates routinely exceed the 8-byte key
                // buffer, so this form has its own bounded parser.
                if first == b'<' {
                    let mut body = [0u8; 24];
                    let mut bn = 0usize;
                    let mut term = 0u8;
                    while bn < body.len() {
                        match read_byte_timeout(50) {
                            Some(b) => {
                                if b == b'M' || b == b'm' {
                                    term = b;
                                    break;
                                }
                                body[bn] = b;
                                bn += 1;
                            }
                            None => break,
                        }
                    }
                    if term != 0 {
                        if let Some(m) = parse_sgr_mouse(&body[..bn], term == b'm') {
                            return Key::Mouse(m);
                        }
                    }
                    return Key::Unknown;
                }
                // x10 mouse report: ESC [ M b x y (three raw bytes, each
                // coordinate biased by 32).
                if first == b'M' {
                    let b = match read_byte_timeout(50) {
                        Some(b) => b,
                        None => return Key::Unknown,
                    };
                    let x = match read_byte_timeout(50) {
                        Some(b) => b,
                        None => return Key::Unknown,
                    };
                    let y = match read_byte_timeout(50) {
                        Some(b) => b,
                        None => return Key::Unknown,
                    };
                    let bits = b.saturating_sub(32) as u32;
                    let m = mouse_from_bits(
                        bits,
                        (x.saturating_sub(32)).max(1) as usize,
                        (y.saturating_sub(32)).max(1) as usize,
                        false,
                    );
                    return Key::Mouse(m);
                }
                let mut seq = [0u8; 8];
                seq[0] = first;
                let mut n = 1usize;
                let done = first == b'~' || first.is_ascii_alphabetic();
                while !done && n < seq.len() {
                    match read_byte_timeout(50) {
                        Some(b) => {
                            seq[n] = b;
                            n += 1;
                            if b == b'~' || b.is_ascii_alphabetic() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                let first = seq[0];
                let last = seq[n - 1];
                return match last {
                    b'A' => Key::Up,
                    b'B' => Key::Down,
                    b'C' => Key::Right,
                    b'D' => Key::Left,
                    b'H' => Key::Home,
                    b'F' => Key::End,
                    b'~' => match first {
                        b'1' | b'7' => Key::Home,
                        b'2' => Key::Insert,
                        b'3' => Key::Delete,
                        b'4' | b'8' => Key::End,
                        b'5' => Key::PgUp,
                        b'6' => Key::PgDn,
                        _ => Key::Unknown,
                    },
                    _ => Key::Unknown,
                };
            }
            if b1 == b'O' {
                return match read_byte_timeout(50) {
                    Some(b'H') => Key::Home,
                    Some(b'F') => Key::End,
                    Some(b'A') => Key::Up,
                    Some(b'B') => Key::Down,
                    Some(b'C') => Key::Right,
                    Some(b'D') => Key::Left,
                    _ => Key::Esc,
                };
            }
            Key::Alt(b1)
        }
        0x0d => Key::Enter,
        // Ctrl-J reaches us as LF because ICRNL is cleared in raw mode.
        0x0a => Key::Char(0x0a),
        0x7f => Key::Backspace,
        0x00 => Key::Char(0),
        _ => Key::Char(c),
    }
}

fn draw_prompt(label: &[u8], text: &[u8], at: usize) {
    let rows = unsafe { ROWS };
    let cols = unsafe { COLS };
    goto(rows.saturating_sub(2).max(1), 1);
    style_bar();
    out(b"\x1b[K ");
    out(label);
    let take = text.len().min(cols.saturating_sub(label.len() + 2));
    out(&text[..take]);
    style_reset();
    let cursor_col = (2 + label.len() + at.min(take)).min(cols);
    goto(rows.saturating_sub(2).max(1), cursor_col);
}

/// Prompt with an initial value and a movable cursor.  Returns Some(len) on
/// Enter, None on Esc.
fn prompt_line(label: &[u8], buf: &mut [u8], initial: usize) -> Option<usize> {
    let mut n = initial.min(buf.len());
    let mut pos = n;
    loop {
        draw_prompt(label, &buf[..n], pos);
        let key = read_key();
        match key {
            Key::Enter => return Some(n),
            Key::Char(0x0a) => return Some(n),
            Key::Esc => return None,
            Key::Backspace => {
                if pos > 0 {
                    let mut p = pos - 1;
                    while p > 0 && is_cont(buf[p]) {
                        p -= 1;
                    }
                    let mut i = pos;
                    while i < n {
                        buf[i - (pos - p)] = buf[i];
                        i += 1;
                    }
                    n -= pos - p;
                    pos = p;
                }
            }
            Key::Delete => {
                if pos < n {
                    let e = {
                        let mut e = pos + 1;
                        while e < n && is_cont(buf[e]) {
                            e += 1;
                        }
                        e
                    };
                    let mut i = e;
                    while i < n {
                        buf[i - (e - pos)] = buf[i];
                        i += 1;
                    }
                    n -= e - pos;
                }
            }
            Key::Left => {
                if pos > 0 {
                    let mut p = pos - 1;
                    while p > 0 && is_cont(buf[p]) {
                        p -= 1;
                    }
                    pos = p;
                }
            }
            Key::Right => {
                if pos < n {
                    let mut p = pos + 1;
                    while p < n && is_cont(buf[p]) {
                        p += 1;
                    }
                    pos = p;
                }
            }
            Key::Home | Key::Char(0x01) => pos = 0,
            Key::End | Key::Char(0x05) => pos = n,
            Key::Char(0x15) => {
                n = 0;
                pos = 0;
            }
            Key::Char(b) => {
                if b >= 0x20 && n < buf.len() {
                    let mut i = n;
                    while i > pos {
                        i -= 1;
                        buf[i + 1] = buf[i];
                    }
                    buf[pos] = b;
                    n += 1;
                    pos += 1;
                }
            }
            Key::Alt(_) => {}
            _ => {}
        }
    }
}

fn ask_file_name(initial: bool) -> bool {
    let mut tmp = [0u8; NAME_MAX + 1];
    let init = if initial && has_name() {
        let n = name_slice();
        tmp[..n.len()].copy_from_slice(n);
        n.len()
    } else {
        0
    };
    let n = match prompt_line(if initial { b"Write to file: " } else { b"File name: " }, &mut tmp, init) {
        Some(n) => n,
        None => {
            set_msg(b"Save cancelled", false);
            return false;
        }
    };
    if n == 0 {
        set_msg(b"Save cancelled", false);
        return false;
    }
    if set_name(&tmp[..n]) {
        true
    } else {
        set_msg(b"File name too long (127 byte limit)", true);
        false
    }
}

fn save_as() {
    if ask_file_name(true) {
        let _ = save();
    }
}

fn confirm_exit() -> bool {
    if !modified() {
        return true;
    }
    loop {
        let rows = unsafe { ROWS };
        goto(rows.saturating_sub(2).max(1), 1);
        style_bar();
        out(b"\x1b[KSave modified buffer? (Y)es  (N)o  (C)ancel");
        style_reset();
        let key = read_key();
        match key {
            Key::Char(b'y') | Key::Char(b'Y') => {
                if !has_name() && !ask_file_name(false) {
                    continue;
                }
                if save() {
                    return true;
                }
                continue;
            }
            Key::Char(b'n') | Key::Char(b'N') => return true,
            Key::Char(b'c') | Key::Char(b'C') | Key::Esc => return false,
            _ => continue,
        }
    }
}

// ---------------------------------------------------------------------------
// Search: literals plus a small ERE subset
// ---------------------------------------------------------------------------

fn rx_fold(b: u8, ci: bool) -> u8 {
    if ci {
        b.to_ascii_lowercase()
    } else {
        b
    }
}

fn rx_is_meta(b: u8) -> bool {
    matches!(b, b'.' | b'*' | b'+' | b'?' | b'[' | b']' | b'^' | b'$' | b'\\')
}

fn rx_escape(b: u8) -> u8 {
    match b {
        b'n' => b'\n',
        b't' => b'\t',
        b'r' => b'\r',
        other => other,
    }
}

fn rx_atom_end(pat: &[u8], i: usize) -> usize {
    if i >= pat.len() {
        return i;
    }
    if pat[i] == b'\\' {
        return (i + 2).min(pat.len());
    }
    if pat[i] == b'[' {
        let mut j = i + 1;
        if j < pat.len() && pat[j] == b'^' {
            j += 1;
        }
        if j < pat.len() && pat[j] == b']' {
            j += 1;
        }
        while j < pat.len() && pat[j] != b']' {
            if pat[j] == b'\\' {
                j += 1;
            }
            j += 1;
        }
        return (j + 1).min(pat.len());
    }
    i + 1
}

fn rx_class(pat: &[u8], i: usize, ch: u8, ci: bool) -> bool {
    let mut j = i + 1;
    let mut neg = false;
    if j < pat.len() && pat[j] == b'^' {
        neg = true;
        j += 1;
    }
    let mut matched = false;
    while j < pat.len() && pat[j] != b']' {
        let lo = if pat[j] == b'\\' && j + 1 < pat.len() {
            j += 1;
            rx_escape(pat[j])
        } else {
            pat[j]
        };
        j += 1;
        let mut hi = lo;
        if j + 1 < pat.len() && pat[j] == b'-' && pat[j + 1] != b']' {
            j += 1;
            hi = if pat[j] == b'\\' && j + 1 < pat.len() {
                j += 1;
                rx_escape(pat[j])
            } else {
                pat[j]
            };
            j += 1;
        }
        let c = rx_fold(ch, ci);
        if c >= rx_fold(lo, ci) && c <= rx_fold(hi, ci) {
            matched = true;
        }
    }
    matched != neg
}

fn rx_atom(pat: &[u8], i: usize, ch: u8, ci: bool) -> bool {
    let b = pat[i];
    match b {
        b'.' => ch != b'\n',
        b'[' => rx_class(pat, i, ch, ci),
        b'\\' => {
            let lit = if i + 1 < pat.len() { rx_escape(pat[i + 1]) } else { b'\\' };
            rx_fold(ch, ci) == rx_fold(lit, ci)
        }
        _ => rx_fold(ch, ci) == rx_fold(b, ci),
    }
}

fn rx_steps_add(steps: &mut u32, n: u32) -> bool {
    *steps = steps.saturating_add(n);
    *steps <= RX_STEP_LIMIT
}

fn rx_match_seq(
    pat: &[u8],
    pi: usize,
    text: &[u8],
    si: usize,
    ci: bool,
    steps: &mut u32,
) -> Option<usize> {
    if !rx_steps_add(steps, 1) {
        return None;
    }
    if pi >= pat.len() {
        return Some(si);
    }
    if pi == 0 && pat[0] == b'^' {
        if si == 0 || (si > 0 && text[si - 1] == b'\n') {
            return rx_match_seq(pat, 1, text, si, ci, steps);
        }
        return None;
    }
    if pat[pi] == b'$' && pi + 1 == pat.len() {
        if si == text.len() || (si < text.len() && text[si] == b'\n') {
            return Some(si);
        }
        return None;
    }
    let ae = rx_atom_end(pat, pi);
    let quant = if ae < pat.len() { pat[ae] } else { 0 };
    if quant == b'*' || quant == b'+' || quant == b'?' {
        let mut count = 0usize;
        while si + count < text.len() && rx_atom(pat, pi, text[si + count], ci) {
            count += 1;
            if quant == b'?' || count >= 4096 {
                break;
            }
        }
        let min = if quant == b'+' { 1 } else { 0 };
        if count < min {
            return None;
        }
        let mut k = count;
        loop {
            if let Some(e) = rx_match_seq(pat, ae + 1, text, si + k, ci, steps) {
                return Some(e);
            }
            if k == min {
                return None;
            }
            k -= 1;
        }
    }
    if si < text.len() && rx_atom(pat, pi, text[si], ci) {
        rx_match_seq(pat, ae, text, si + 1, ci, steps)
    } else {
        None
    }
}

fn has_rx_meta(pat: &[u8]) -> bool {
    pat.iter().any(|&b| rx_is_meta(b))
}

fn find_literal(text: &[u8], from: usize, pat: &[u8], ci: bool) -> Option<usize> {
    if pat.is_empty() || from > text.len() || text.len() - from < pat.len() {
        return None;
    }
    let mut i = from;
    while i + pat.len() <= text.len() {
        let mut k = 0usize;
        while k < pat.len() && rx_fold(text[i + k], ci) == rx_fold(pat[k], ci) {
            k += 1;
        }
        if k == pat.len() {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_pattern(text: &[u8], from: usize, pat: &[u8], ci: bool) -> Option<(usize, usize)> {
    if pat.is_empty() {
        return None;
    }
    if !has_rx_meta(pat) {
        return find_literal(text, from, pat, ci).map(|s| (s, s + pat.len()));
    }
    let mut steps = 0u32;
    let mut i = from;
    while i <= text.len() {
        if i < text.len() && is_cont(text[i]) {
            i += 1;
            continue;
        }
        if let Some(end) = rx_match_seq(pat, 0, text, i, ci, &mut steps) {
            let mut e = end.max(i);
            while e < text.len() && is_cont(text[e]) {
                e += 1;
            }
            return Some((i, e));
        }
        if steps > RX_STEP_LIMIT {
            return None;
        }
        i += 1;
    }
    None
}

fn search_from(cursor_pos: usize, pat: &[u8], wrap: bool) -> Option<(usize, usize)> {
    let b = buf();
    let n = len();
    let start = (cursor_pos + 1).min(n);
    if let Some(m) = find_pattern(b, start, pat, case_insensitive()) {
        return Some(m);
    }
    if wrap && start > 0 {
        return find_pattern(b, 0, pat, case_insensitive());
    }
    None
}

fn set_last_pattern(pat: &[u8]) {
    unsafe {
        let n = pat.len().min(PAT_MAX);
        LAST_PAT[..n].copy_from_slice(&pat[..n]);
        LAST_PATLEN = n;
    }
}

fn last_pattern() -> &'static [u8] {
    unsafe { core::slice::from_raw_parts(core::ptr::addr_of!(LAST_PAT) as *const u8, LAST_PATLEN) }
}

fn report_search_result(found: Option<(usize, usize)>) {
    match found {
        Some((s, e)) => {
            set_cursor(s);
            set_mark(false, 0);
            let mut m = [0u8; 72];
            let mut n = 0usize;
            sb_push(&mut m, &mut n, b"Match at byte ");
            sb_num(&mut m, &mut n, s);
            sb_push(&mut m, &mut n, b" (");
            sb_num(&mut m, &mut n, e - s);
            sb_push(&mut m, &mut n, b" bytes)");
            set_msg(&m[..n], false);
        }
        None => set_msg(b"Not found", true),
    }
}

fn search_prompt() {
    let mut pat = [0u8; PAT_MAX];
    let init = last_pattern().len();
    pat[..init].copy_from_slice(last_pattern());
    let n = match prompt_line(b"Search: ", &mut pat, init) {
        Some(n) => n,
        None => {
            set_msg(b"Search cancelled", false);
            return;
        }
    };
    if n == 0 {
        set_msg(b"Empty search", false);
        return;
    }
    set_last_pattern(&pat[..n]);
    report_search_result(search_from(cursor(), last_pattern(), true));
}

fn search_next() {
    if last_pattern().is_empty() {
        search_prompt();
        return;
    }
    // Copy the global pattern into a local buffer so the borrow of the static
    // does not overlap the buffer mutation below.
    let mut tmp = [0u8; PAT_MAX];
    let n = last_pattern().len();
    tmp[..n].copy_from_slice(last_pattern());
    report_search_result(search_from(cursor(), &tmp[..n], true));
}

fn do_replace_loop(
    search: &[u8],
    repl: &[u8],
    mut all: bool,
    count: &mut usize,
    prompt_each: bool,
) -> bool {
    let mut pos = cursor();
    loop {
        let b = buf();
        let found = find_pattern(b, pos, search, case_insensitive());
        let Some((s, e)) = found else {
            return true;
        };
        if prompt_each && !all {
            set_cursor(s);
            draw();
            let mut m = [0u8; 96];
            let mut n = 0usize;
            sb_push(&mut m, &mut n, b"Replace this? (Y)es (N)o (A)ll (C)ancel");
            set_msg(&m[..n], false);
            draw_status();
            let key = read_key();
            match key {
                Key::Char(b'y') | Key::Char(b'Y') => {}
                Key::Char(b'n') | Key::Char(b'N') => {
                    pos = e.max(s + 1);
                    clear_msg();
                    continue;
                }
                Key::Char(b'a') | Key::Char(b'A') => {
                    all = true;
                }
                Key::Char(b'c') | Key::Char(b'C') | Key::Esc => return false,
                _ => continue,
            }
        }
        if repl.len() > EDIT_MAX - (len() - (e - s)) {
            set_msg(b"Not enough buffer space for the replacement", true);
            return false;
        }
        // Delete then insert are separate journal entries; undo twice.
        let deleted = e > s;
        if deleted {
            delete_range(s, e, false);
        }
        set_cursor(s);
        if !repl.is_empty() {
            insert_bytes(repl, false);
        }
        *count += 1;
        pos = if repl.is_empty() {
            s + if e == s { 1 } else { 0 }
        } else {
            s + repl.len()
        };
        if pos > len() {
            pos = len();
        }
        if e == s && repl.is_empty() {
            pos = (s + 1).min(len());
        }
    }
}

fn replace_prompt() {
    let mut pat = [0u8; PAT_MAX];
    let init = last_pattern().len();
    pat[..init].copy_from_slice(last_pattern());
    let n = match prompt_line(b"Search for: ", &mut pat, init) {
        Some(n) => n,
        None => {
            set_msg(b"Replace cancelled", false);
            return;
        }
    };
    if n == 0 {
        set_msg(b"Empty search", false);
        return;
    }
    let mut repl = [0u8; PAT_MAX];
    let ri = unsafe { LAST_REPLLEN };
    repl[..ri].copy_from_slice(unsafe {
        core::slice::from_raw_parts(core::ptr::addr_of!(LAST_REPL) as *const u8, ri)
    });
    let rn = match prompt_line(b"Replace with: ", &mut repl, ri) {
        Some(v) => v,
        None => {
            set_msg(b"Replace cancelled", false);
            return;
        }
    };
    unsafe {
        let rl = rn.min(PAT_MAX);
        LAST_REPL[..rl].copy_from_slice(&repl[..rl]);
        LAST_REPLLEN = rl;
    }
    set_last_pattern(&pat[..n]);
    set_mark(false, 0);
    let mut count = 0usize;
    let _ = do_replace_loop(&pat[..n], &repl[..rn], false, &mut count, true);
    let mut m = [0u8; 64];
    let mut c = 0usize;
    sb_push(&mut m, &mut c, b"Replaced ");
    sb_num(&mut m, &mut c, count);
    sb_push(&mut m, &mut c, b" occurrence(s)");
    set_msg(&m[..c], false);
}

// ---------------------------------------------------------------------------
// Go to, insert file, justify, indent
// ---------------------------------------------------------------------------

fn parse_dec(s: &[u8]) -> Option<usize> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0usize;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.saturating_mul(10).saturating_add((b - b'0') as usize);
    }
    Some(v)
}

fn goto_prompt() {
    let mut text = [0u8; 32];
    let n = match prompt_line(b"Go to line[,column]: ", &mut text, 0) {
        Some(n) => n,
        None => {
            set_msg(b"Go-to cancelled", false);
            return;
        }
    };
    let mut split = n;
    let mut i = 0usize;
    while i < n {
        if text[i] == b',' || text[i] == b'.' {
            split = i;
            break;
        }
        i += 1;
    }
    let line = match parse_dec(&text[..split]) {
        Some(v) if v >= 1 => v,
        _ => {
            set_msg(b"Invalid line number", true);
            return;
        }
    };
    let line = line.min(total_lines());
    let start = line_start_index(line - 1);
    let mut col = 1usize;
    if split < n {
        col = parse_dec(&text[split + 1..n]).unwrap_or(1).max(1);
    }
    set_cursor(pos_at_visual(start, col - 1));
    set_mark(false, 0);
    clear_msg();
}

fn read_file_prompt() {
    let mut name = [0u8; NAME_MAX + 1];
    let n = match prompt_line(b"Insert file: ", &mut name, 0) {
        Some(n) => n,
        None => {
            set_msg(b"Insert cancelled", false);
            return;
        }
    };
    if n == 0 {
        set_msg(b"Insert cancelled", false);
        return;
    }
    let path = &name[..n];
    let fd = open(path, O_RDONLY | O_NOFOLLOW);
    if fd < 0 {
        set_path_msg(b"Cannot read ", path, b"", true);
        return;
    }
    let fd = fd as usize;
    let dst = io();
    let mut total = 0usize;
    loop {
        if total >= IO_MAX {
            let _ = close(fd);
            set_msg(b"Insert file too large (262144 byte limit)", true);
            return;
        }
        let r = read(fd, &mut dst[total..]);
        if r == EINTR {
            continue;
        }
        if r < 0 {
            let _ = close(fd);
            set_message_errno(b"Read failed for ", path, r);
            return;
        }
        if r == 0 {
            break;
        }
        total += r as usize;
    }
    let _ = close(fd);
    if total > EDIT_MAX - len() {
        set_msg(b"Not enough room in the buffer", true);
        return;
    }
    if insert_bytes(&dst[..total], false) {
        let mut m = [0u8; 64];
        let mut c = 0usize;
        sb_push(&mut m, &mut c, b"Inserted ");
        sb_num(&mut m, &mut c, total);
        sb_push(&mut m, &mut c, b" bytes");
        set_msg(&m[..c], false);
    }
}

fn set_message_errno(prefix: &[u8], path: &[u8], code: isize) {
    let mut m = [0u8; MSG_MAX];
    let mut n = 0usize;
    sb_push(&mut m, &mut n, prefix);
    sb_push(&mut m, &mut n, path);
    sb_push(&mut m, &mut n, b": ");
    sb_push(&mut m, &mut n, err_text(code));
    set_msg(&m[..n], true);
}

fn justify() {
    let out = scratch();
    let n = len();
    let mut ps = line_start(cursor());
    loop {
        if ps == 0 {
            break;
        }
        let prev_end = ps - 1;
        let prev_start = line_start(prev_end);
        if line_blank(prev_start, prev_end) {
            break;
        }
        ps = prev_start;
    }
    let mut pe = line_end(cursor());
    loop {
        if pe >= n {
            break;
        }
        let next = pe + 1;
        if next > n {
            break;
        }
        let ne = line_end(next);
        if line_blank(next, ne) {
            break;
        }
        pe = ne;
    }
    let repl_end = if pe < n { pe + 1 } else { pe };
    if ps >= pe && line_blank(ps, pe) {
        set_msg(b"No text to justify", false);
        return;
    }
    // Indentation of the first line (bounded to 32 bytes).
    let b = buf();
    let mut indent_len = 0usize;
    while ps + indent_len < pe && indent_len < 32 && (b[ps + indent_len] == b' ' || b[ps + indent_len] == b'\t') {
        indent_len += 1;
    }
    let width = (unsafe { COLS })
        .saturating_sub(gutter_width() + 2)
        .clamp(20, 72);
    let mut on = 0usize;
    for i in 0..indent_len {
        out[on] = b[ps + i];
        on += 1;
    }
    let mut line_len = on;
    let mut i = ps;
    let mut wrote_word = false;
    while i < pe {
        while i < pe && is_space(b[i]) {
            i += 1;
        }
        if i >= pe {
            break;
        }
        let ws = i;
        while i < pe && !is_space(b[i]) {
            i += 1;
        }
        let we = i;
        let wl = we - ws;
        if on + indent_len + wl + 2 >= SCRATCH_MAX {
            set_msg(b"Paragraph too long to justify (32 KiB)", true);
            return;
        }
        if wrote_word && line_len + 1 + wl > width {
            out[on] = b'\n';
            on += 1;
            for k in 0..indent_len {
                out[on] = b[ps + k];
                on += 1;
            }
            line_len = indent_len;
        } else if wrote_word {
            out[on] = b' ';
            on += 1;
            line_len += 1;
        }
        out[on..on + wl].copy_from_slice(&b[ws..we]);
        on += wl;
        line_len += wl;
        wrote_word = true;
    }
    if !wrote_word {
        set_msg(b"No text to justify", false);
        return;
    }
    out[on] = b'\n';
    on += 1;
    if on > EDIT_MAX - (len() - (repl_end - ps)) {
        set_msg(b"Not enough buffer space to justify", true);
        return;
    }
    delete_range(ps, repl_end, false);
    set_cursor(ps);
    if insert_bytes(&out[..on], false) {
        set_msg(b"Justified paragraph", false);
    }
}

fn indent_selection(unindent: bool) {
    if len() == 0 {
        return;
    }
    let (lo, hi) = match selection() {
        Some(v) => v,
        None => {
            let s = line_start(cursor());
            (s, line_end(cursor()))
        }
    };
    let first = line_index(lo);
    let last = line_index(hi);
    if last - first > 4096 {
        set_msg(b"Too many lines to indent (4096)", true);
        return;
    }
    set_mark(false, 0);
    let mut idx = first;
    while idx <= last {
        let s = line_start_index(idx);
        if unindent {
            let b = buf();
            if s < len() {
                if b[s] == b'\t' {
                    delete_range(s, s + 1, false);
                } else {
                    let mut k = 0usize;
                    while k < 4 && s + k < len() && b[s + k] == b' ' {
                        k += 1;
                    }
                    if k > 0 {
                        delete_range(s, s + k, false);
                    }
                }
            }
        } else {
            let tab = [b'\t'];
            // Insert at the line start without moving the cursor there.
            let save = cursor();
            log_record(1, s, &tab, false);
            if !raw_insert(s, &tab) {
                set_msg(b"Buffer full", true);
                return;
            }
            set_cursor(if save >= s { save + 1 } else { save });
            set_modified(true);
        }
        idx += 1;
    }
    set_msg(if unindent { b"Unindented" } else { b"Indented" }, false);
}

// ---------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------

fn save() -> bool {
    if !has_name() {
        if !ask_file_name(false) {
            return false;
        }
    }
    let name = name_slice();
    let fd = open(name, O_WRONLY | O_CREAT | O_TRUNC | O_NOFOLLOW);
    if fd < 0 {
        set_message_errno(b"Cannot save ", name, fd);
        return false;
    }
    let fd = fd as usize;
    let b = buf();
    let n = len();
    let mut done = 0usize;
    let mut failed = false;
    while done < n {
        let w = write(fd, &b[done..n]);
        if w == EINTR {
            continue;
        }
        if w <= 0 {
            failed = true;
            break;
        }
        done += w as usize;
    }
    let _ = close(fd);
    if failed || done != n {
        set_path_msg(b"Write failed for ", name, b"", true);
        return false;
    }
    set_modified(false);
    mark_saved();
    let mut m = [0u8; 96];
    let mut mn = 0usize;
    sb_push(&mut m, &mut mn, b"Wrote ");
    sb_num(&mut m, &mut mn, n);
    sb_push(&mut m, &mut mn, b" bytes to ");
    sb_push(&mut m, &mut mn, name);
    set_msg(&m[..mn], false);
    true
}

fn load_file(name: &[u8]) -> Result<bool, isize> {
    let fd = open(name, O_RDONLY | O_NOFOLLOW);
    if fd == ENOENT_VFS || fd == ENOENT_STAT {
        set_name(name);
        set_len(0);
        set_cursor(0);
        log_reset();
        mark_saved();
        set_msg(b"New file", false);
        return Ok(true);
    }
    if fd < 0 {
        return Err(fd);
    }
    let fd = fd as usize;
    let mut st = FsStat { size: 0, kind: 0, _pad: 0 };
    if fstat(fd, &mut st) < 0 {
        let _ = close(fd);
        return Err(EINVAL_);
    }
    if st.kind != 0 {
        let _ = close(fd);
        return Err(EISDIR_);
    }
    if st.size as usize > EDIT_MAX {
        let _ = close(fd);
        return Err(ENOSPC_);
    }
    let b = buf();
    let mut total = 0usize;
    loop {
        if total >= EDIT_MAX {
            let _ = close(fd);
            return Err(ENOSPC_);
        }
        let n = read(fd, &mut b[total..EDIT_MAX]);
        if n == EINTR {
            continue;
        }
        if n < 0 {
            let _ = close(fd);
            return Err(n);
        }
        if n == 0 {
            break;
        }
        total += n as usize;
    }
    let _ = close(fd);
    let mut i = 0usize;
    while i < total {
        if b[i] == 0 {
            return Err(EPERM_OR_INVAL);
        }
        i += 1;
    }
    set_len(total);
    set_cursor(0);
    set_name(name);
    log_reset();
    mark_saved();
    Ok(false)
}

// ---------------------------------------------------------------------------
// Help
// ---------------------------------------------------------------------------

const HELP_LINES: &[&[u8]] = &[
    b"FerrumOS edit help",
    b"",
    b"[ Files ]",
    b"  ^O Write out             M-S Write to a new name",
    b"  ^R Insert a file         ^X Exit (asks to save)",
    b"",
    b"[ Movement and selection ]",
    b"  Arrows / Home / End      ^A line start, ^E line end",
    b"  PgUp / PgDn or ^Y / ^V   M-\\ first line, M-/ last line",
    b"  ^F / ^B character        ^Space / M-Space word",
    b"  ^^ / M-A / ^T / Ins mark   Esc cancel the mark",
    b"  Selection is highlighted and is used by ^K, M-6 and typing.",
    b"  Left-click places the caret; drag selects the span.",
    b"",
    b"[ Editing ]",
    b"  Enter newline            Backspace / Delete",
    b"  ^D delete character      M-D / M-Backspace delete word",
    b"  ^I tab                   M-I toggle autoindent",
    b"  ^K cut line/selection    M-6 copy line/selection",
    b"  M-T cut to end           ^U paste (uncut)",
    b"  M-U undo                 M-E redo",
    b"  M-} indent               M-{ unindent",
    b"  ^J justify paragraph",
    b"",
    b"[ Search and replace ]",
    b"  ^W where is              M-W search next",
    b"  ^\\ replace               M-C case-insensitive toggle",
    b"  Regex: literals plus . * + ? [ ] ^ $ and backslash escapes.",
    b"  No groups, alternation or backreferences in this alpha.",
    b"",
    b"[ Other ]",
    b"  ^_ go to line[,column]   M-P cursor position",
    b"  ^L redraw                M-P cursor position",
    b"",
    b"Keys shown as ^ are Ctrl; M- is Alt/Meta.",
    b"Buffer limit 262144 bytes; paths 127 bytes; undo journal 1 MiB.",
    b"Press q or Esc to return.",
];

fn help_screen() {
    query_size();
    let rows = unsafe { ROWS };
    let page = rows.saturating_sub(2).max(1);
    loop {
        let total = HELP_LINES.len();
        let max_top = total.saturating_sub(page);
        let mut top = unsafe { HELP_TOP };
        if top > max_top {
            top = max_top;
        }
        out(b"\x1b[0m\x1b[2J");
        screen_home();
        goto(1, 1);
        style_bar();
        out(b"\x1b[K FerrumOS edit help");
        style_reset();
        for r in 0..page {
            goto(r + 2, 1);
            out(b"\x1b[K");
            if top + r < total {
                let line = HELP_LINES[top + r];
                if line.first() == Some(&b'[') {
                    style_help_head();
                    out(line);
                    style_reset();
                } else {
                    out(line);
                }
            }
        }
        goto(rows.max(1), 1);
        out(b"\x1b[7m\x1b[K");
        let mut footer = [0u8; 96];
        let mut n = 0usize;
        sb_push(&mut footer, &mut n, b"Help ");
        sb_num(&mut footer, &mut n, (top + page).min(total));
        sb_push(&mut footer, &mut n, b"/");
        sb_num(&mut footer, &mut n, total);
        sb_push(&mut footer, &mut n, b"   Up/Down PgUp/PgDn scroll   q/Esc/^X return");
        let take = n.min(unsafe { COLS }.saturating_sub(1));
        out(&footer[..take]);
        out(b"\x1b[0m");
        unsafe { HELP_TOP = top };
        match read_key() {
            Key::Down => unsafe { HELP_TOP = (top + 1).min(max_top) },
            Key::Up => unsafe { HELP_TOP = top.saturating_sub(1) },
            Key::PgDn => unsafe { HELP_TOP = (top + page).min(max_top) },
            Key::PgUp => unsafe { HELP_TOP = top.saturating_sub(page) },
            Key::Char(b'q') | Key::Char(b'Q') | Key::Esc => return,
            Key::Char(0x18) => return,
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Key handling and main loop
// ---------------------------------------------------------------------------

fn handle_edit_key(key: Key) -> bool {
    match key {
        Key::Char(c) => match c {
            0x00 => word_forward(),
            0x01 => home(),
            0x02 => move_char(-1),
            0x04 => {
                if !delete_selection_or(false) {
                    let p = cursor();
                    if p < len() {
                        delete_range(p, next_boundary(p), false);
                    }
                }
            }
            0x05 => end_of_line(),
            0x06 => move_char(1),
            0x07 => {
                help_screen();
                clear_and_draw();
            }
            0x08 => {
                if !delete_selection_or(false) {
                    let p = cursor();
                    if p > 0 {
                        let s = prev_boundary(p);
                        delete_range(s, p, false);
                    }
                }
            }
            0x09 => {
                insert_bytes(b"\t", false);
            }
            // Ctrl-J (LF) justify; Enter is CR because ICRNL is off.
            0x0a => justify(),
            0x0b => cut_line_or_selection(),
            0x0c => {
                clear_msg();
                clear_and_draw();
            }
            0x0e => move_vertical(1),
            0x0f => {
                if has_name() || ask_file_name(false) {
                    let _ = save();
                }
            }
            0x10 => move_vertical(-1),
            0x12 => read_file_prompt(),
            // Ctrl-T is an alternate mark toggle for terminals that drop
            // Alt/Meta before the PTY (the in-tree Ferrum Terminal does).
            0x14 => toggle_mark(),
            0x15 => paste(),
            0x16 => move_vertical(content_rows() as isize),
            0x17 => search_prompt(),
            0x18 => {
                if confirm_exit() {
                    return false;
                }
            }
            0x19 => move_vertical(-(content_rows() as isize)),
            0x1c => replace_prompt(),
            0x1e => toggle_mark(),
            0x1f => goto_prompt(),
            0x7f => {
                if !delete_selection_or(false) {
                    let p = cursor();
                    if p > 0 {
                        let s = prev_boundary(p);
                        delete_range(s, p, false);
                    }
                }
            }
            _ => {
                if c >= 0x20 {
                    if c == b'\r' {
                        return true;
                    }
                    insert_bytes(&[c], true);
                }
            }
        },
        Key::Enter => {
            if autoindent() {
                let s = line_start(cursor());
                let e = cursor();
                let b = buf();
                let mut ins = [0u8; 132];
                ins[0] = b'\n';
                let mut n = 1usize;
                let mut i = s;
                while i < e && n < ins.len() && (b[i] == b' ' || b[i] == b'\t') {
                    ins[n] = b[i];
                    n += 1;
                    i += 1;
                }
                insert_bytes(&ins[..n], false);
            } else {
                insert_bytes(b"\n", false);
            }
        }
        Key::Backspace => {
            if !delete_selection_or(false) {
                let p = cursor();
                if p > 0 {
                    let s = prev_boundary(p);
                    delete_range(s, p, false);
                }
            }
        }
        Key::Insert => toggle_mark(),
        Key::Delete => {
            if !delete_selection_or(false) {
                let p = cursor();
                if p < len() {
                    delete_range(p, next_boundary(p), false);
                }
            }
        }
        Key::Left => move_char(-1),
        Key::Right => move_char(1),
        Key::Up => move_vertical(-1),
        Key::Down => move_vertical(1),
        Key::Home => home(),
        Key::End => end_of_line(),
        Key::PgUp => move_vertical(-(content_rows() as isize)),
        Key::PgDn => move_vertical(content_rows() as isize),
        Key::Mouse(m) => handle_mouse(m),
        Key::Esc => {
            set_mark(false, 0);
            clear_msg();
        }
        Key::Alt(c) => match c {
            b'a' | b'A' => toggle_mark(),
            b'u' | b'U' => undo(),
            b'e' | b'E' => redo(),
            b'6' => copy_line_or_selection(),
            b't' | b'T' => cut_to_end(),
            b'd' | b'D' => delete_word_forward(),
            0x7f | 0x08 => delete_word_backward(),
            b's' | b'S' => save_as(),
            b'w' | b'W' => search_next(),
            b'c' | b'C' => {
                unsafe { CASE_INSENSITIVE = !CASE_INSENSITIVE };
                set_msg(if case_insensitive() {
                    b"Case-insensitive search on"
                } else {
                    b"Case-sensitive search"
                }, false);
            }
            b'i' | b'I' => {
                unsafe { AUTOINDENT = !AUTOINDENT };
                set_msg(if autoindent() {
                    b"Autoindent on"
                } else {
                    b"Autoindent off"
                }, false);
            }
            b'}' => indent_selection(false),
            b'{' => indent_selection(true),
            b'\\' => first_line(),
            b'/' => last_line(),
            b' ' => word_backward(),
            b'p' | b'P' => cursor_report(),
            _ => {}
        },
        Key::Unknown => {}
    }
    true
}

fn restore_termios() {
    unsafe {
        if SAVED_OK {
            let t = core::ptr::addr_of!(SAVED) as *const Termios;
            let _ = ioctl(0, TCSETS, t as usize);
        }
    }
}

/// Enable press/release (1000), button-drag (1002) and the SGR coordinate
/// encoding (1006).  Terminals that do not implement a mode ignore it; the
/// editor's own selection still works with the keyboard mark in that case.
fn enable_mouse() {
    out(b"\x1b[?1000h\x1b[?1002h\x1b[?1006h");
    unsafe { MOUSE_ON = true };
}

/// Always disable on the way out, including the fatal-signal path, so the
/// shell never inherits a terminal that still reports pointer motion.
fn disable_mouse() {
    unsafe {
        if !MOUSE_ON {
            return;
        }
        MOUSE_ON = false;
    }
    out(b"\x1b[?1006l\x1b[?1002l\x1b[?1000l");
}

fn leave_screen() {
    disable_mouse();
    if dumb() {
        // No alternate screen in the in-tree terminal: clear our grid so the
        // returning shell prompt starts on a clean page.
        out(b"\x1b[0m\x1b[2J");
        screen_home();
    } else {
        out(b"\x1b[0m\x1b[?25h\x1b[?1049l");
    }
}

extern "C" fn on_fatal_signal(sig: usize) {
    unsafe { SAVED_OK = true };
    restore_termios();
    leave_screen();
    let _ = write(1, b"\r\n");
    exit(128 + sig);
}

fn usage() {
    println!("usage: edit [+LINE[,COLUMN]] [FILE]");
    println!("  nano-compatible native editor; ^G help lists every key");
    println!("  262144-byte buffer, 127-byte paths, 1 MiB undo journal");
}

fn editor_loop() {
    loop {
        draw();
        let key = read_key();
        // A keyboard key ends any in-flight mouse drag, so a lost release
        // (window focus change, dropped report) cannot latch drag mode on.
        if !matches!(key, Key::Mouse(_)) {
            set_mouse_drag(false);
        }
        if !handle_edit_key(key) {
            return;
        }
    }
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut arg: &[u8] = b"";
    let mut start_line = 0usize;
    let mut start_col = 0usize;
    let mut only_paths = false;
    for i in 1..argc {
        let a = unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
        if !only_paths && a == b"--" {
            only_paths = true;
            continue;
        }
        if !only_paths && (a == b"-h" || a == b"--help") {
            usage();
            return 0;
        }
        if !only_paths && a.first() == Some(&b'+') {
            let spec = &a[1..];
            let mut split = spec.len();
            let mut k = 0usize;
            while k < spec.len() {
                if spec[k] == b',' || spec[k] == b'.' {
                    split = k;
                    break;
                }
                k += 1;
            }
            start_line = parse_dec(&spec[..split]).unwrap_or(0);
            if split < spec.len() {
                start_col = parse_dec(&spec[split + 1..]).unwrap_or(0);
            }
            continue;
        }
        if arg.is_empty() {
            arg = a;
        } else {
            eprintln!("edit: this alpha has one buffer; give at most one FILE");
            return 2;
        }
    }
    if arg.len() > NAME_MAX {
        eprintln!("edit: file name too long (127 byte limit)");
        return 2;
    }

    if !arg.is_empty() {
        match load_file(arg) {
            Ok(_) => {}
            Err(e) => {
                write_all(2, b"edit: ");
                write_all(2, arg);
                write_all(2, b": ");
                if e == ENOSPC_ {
                    write_all(2, b"file too large (262144 byte limit)");
                } else {
                    write_all(2, err_text(e));
                }
                write_all(2, b"\n");
                return 2;
            }
        }
    } else {
        log_reset();
        mark_saved();
    }
    if start_line > 0 {
        let line = start_line.min(total_lines());
        let s = line_start_index(line - 1);
        set_cursor(pos_at_visual(s, start_col.saturating_sub(1)));
    }

    let mut cur = Termios::zeroed();
    if ioctl_ptr(0, TCGETS, &mut cur) < 0 {
        eprintln!("edit: standard input is not a terminal");
        return 2;
    }
    unsafe {
        SAVED = cur;
        SAVED_OK = true;
    }
    let _ = signal(SIGINT, on_fatal_signal as *const () as usize);
    let _ = signal(SIGQUIT, on_fatal_signal as *const () as usize);
    let _ = signal(SIGTERM, on_fatal_signal as *const () as usize);
    let _ = signal(SIGHUP, on_fatal_signal as *const () as usize);
    // Ctrl-Z is not supported: stopping with raw mode active would leave the
    // terminal unusable until SIGCONT reapplied it.  ^C and ^\ restore.
    let _ = signal(SIGTSTP, SIG_IGN);

    let mut raw = cur;
    raw.lflag &= !(ICANON | ECHO);
    raw.lflag |= ISIG;
    // Clear ICRNL so Enter is recognizable as CR and Ctrl-J remains LF.
    raw.iflag &= !0x0100u32;
    // Keep ISIG for Ctrl-C/Ctrl-Z but move VQUIT off Ctrl-\ (cc[1]) so the
    // nano ^\ replace binding actually reaches the editor.  An external
    // SIGQUIT is still handled by the fatal-signal path below.
    raw.cc[1] = 0xff;
    if ioctl_ptr_const(0, TCSETS, &raw) < 0 {
        eprintln!("edit: cannot put the terminal into raw mode");
        return 2;
    }

    unsafe {
        DUMB = env_lookup(b"TERM").map(|t| t == b"dumb").unwrap_or(false);
    }
    query_size();
    if !dumb() {
        out(b"\x1b[?1049h");
    }
    // Request pointer reporting only after the saved termios is known good
    // and the screen is ours; `leave_screen` always turns it back off.
    enable_mouse();
    out(b"\x1b[0m\x1b[2J");
    screen_home();
    editor_loop();

    restore_termios();
    unsafe { SAVED_OK = false };
    leave_screen();
    let _ = write(1, b"\r\n");
    0
}
