// editprobe: drive /bin/edit through real PTYs.
//
// This is a test-only freestanding native program.  It allocates a PTY,
// spawns the editor on the slave and acts as a terminal: it sends text,
// arrows, Home/End/PgUp/PgDn, Ctrl-O/X/K/U/W/G/L, verifies the saved bytes,
// checks the unsaved-exit confirmation, unnamed-buffer save-as, search/cut/
// paste, scrolling, help, clear error paths and exact termios restoration.
//
// Every check prints EDIT-OK / EDIT-FAIL; the summary is EDIT-RESULT.
#![no_std]
#![no_main]

include!("../userlib.rs");

const OUT_MAX: usize = 262144;
const FILE_MAX: usize = 16384;

static mut TRANSCRIPT: [u8; OUT_MAX] = [0; OUT_MAX];
static mut TLEN: usize = 0;

const TOOL_ENV: [&[u8]; 4] = [
    b"PATH=/bin:/disk/bin",
    b"HOME=/tmp",
    b"TERM=dumb",
    b"TZ=UTC",
];

fn tlen() -> usize {
    unsafe { TLEN }
}

fn treset() {
    unsafe { TLEN = 0 };
}

fn tappend(data: &[u8]) {
    unsafe {
        let n = TLEN;
        if n >= OUT_MAX {
            return;
        }
        let room = OUT_MAX - n;
        let take = data.len().min(room);
        let base = core::ptr::addr_of_mut!(TRANSCRIPT) as *mut u8;
        core::ptr::copy_nonoverlapping(data.as_ptr(), base.add(n), take);
        TLEN = n + take;
    }
}

fn tslice() -> &'static [u8] {
    unsafe { core::slice::from_raw_parts(core::ptr::addr_of!(TRANSCRIPT) as *const u8, TLEN) }
}

fn find_from(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from >= hay.len() || hay.len() - from < needle.len() {
        return None;
    }
    let mut i = from;
    while i + needle.len() <= hay.len() {
        if &hay[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn contains_from(from: usize, needle: &[u8]) -> bool {
    find_from(tslice(), needle, from).is_some()
}

fn marker(name: &[u8], ok: bool) -> bool {
    write_all(1, if ok { b"EDIT-OK " } else { b"EDIT-FAIL " });
    write_all(1, name);
    write_all(1, b"\n");
    ok
}

fn detail(name: &[u8], bits: &[(&[u8], bool)], nums: &[(&[u8], i32)]) {
    write_all(1, b"EDIT-DETAIL ");
    write_all(1, name);
    for (label, ok) in bits {
        write_all(1, b" ");
        write_all(1, label);
        write_all(1, if *ok { b"=1" } else { b"=0" });
    }
    for (label, v) in nums {
        write_all(1, b" ");
        write_all(1, label);
        write_all(1, b"=");
        let mut buf = [0u8; 16];
        let neg = *v < 0;
        let mut n = if neg { (-*v) as usize } else { *v as usize };
        let mut i = buf.len();
        if n == 0 {
            i -= 1;
            buf[i] = b'0';
        }
        while n > 0 && i > 0 {
            i -= 1;
            buf[i] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        if neg && i > 0 {
            i -= 1;
            buf[i] = b'-';
        }
        write_all(1, &buf[i..]);
    }
    write_all(1, b"\n");
}

fn pump(master: usize) {
    loop {
        let mut buf = [0u8; 1024];
        let n = read(master, &mut buf);
        if n <= 0 {
            break;
        }
        let n = n as usize;
        write_all(1, &buf[..n]);
        tappend(&buf[..n]);
    }
}

fn wait_needle(master: usize, from: usize, needle: &[u8], timeout_ms: u32) -> Option<usize> {
    let mut waited = 0u32;
    loop {
        pump(master);
        if let Some(pos) = find_from(tslice(), needle, from) {
            return Some(pos + needle.len());
        }
        if waited >= timeout_ms {
            return None;
        }
        sleep(20);
        waited += 20;
    }
}

fn send_bytes(master: usize, s: &[u8]) {
    write_all(master, s);
}

fn alloc_pty() -> Option<(usize, isize)> {
    let master = open(b"/dev/ptmx", O_RDWR | O_NOCTTY | O_NONBLOCK);
    if master < 0 {
        return None;
    }
    let master = master as usize;
    let unlock = 0u32;
    if ioctl_ptr_const(master, TIOCSPTLCK, &unlock) < 0 {
        let _ = close(master);
        return None;
    }
    let mut ptn = 0u32;
    if ioctl_ptr(master, TIOCGPTN, &mut ptn) < 0 {
        let _ = close(master);
        return None;
    }
    let mut path = [0u8; 32];
    let prefix = b"/dev/pts/";
    path[..prefix.len()].copy_from_slice(prefix);
    let mut plen = prefix.len();
    let mut digits = [0u8; 4];
    let mut nd = 0usize;
    if ptn == 0 {
        digits[0] = b'0';
        nd = 1;
    }
    let mut v = ptn;
    while v > 0 {
        digits[nd] = b'0' + (v % 10) as u8;
        v /= 10;
        nd += 1;
    }
    while nd > 0 {
        nd -= 1;
        path[plen] = digits[nd];
        plen += 1;
    }
    let slave = open(&path[..plen], O_RDWR | O_NOCTTY);
    if slave < 0 {
        let _ = close(master);
        return None;
    }
    let ws = Winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let _ = ioctl_ptr_const(master, TIOCSWINSZ, &ws);
    Some((master, slave))
}

struct Ed {
    master: usize,
    pid: u32,
    initial: Termios,
    base: usize,
}

fn spawn_edit(argv: &[&[u8]]) -> Option<Ed> {
    treset();
    let base = tlen();
    let (master, slave) = alloc_pty()?;
    let mut initial = Termios::zeroed();
    if ioctl_ptr(master, TCGETS, &mut initial) < 0 {
        let _ = close(master);
        let _ = close(slave as usize);
        return None;
    }
    let pid = spawn_ex(b"/bin/edit", argv, &TOOL_ENV, slave, slave, slave);
    let _ = close(slave as usize);
    if pid <= 0 {
        let _ = close(master);
        return None;
    }
    Some(Ed {
        master,
        pid: pid as u32,
        initial,
        base,
    })
}

fn wait_exit(e: &Ed, timeout_ms: u32) -> i32 {
    let mut status = 0u32;
    let mut waited = 0u32;
    loop {
        let r = wait_status(e.pid as usize, WNOHANG, &mut status);
        if r == e.pid as isize {
            if wifexited(status) {
                return wexitstatus(status) as i32;
            }
            if wifsignaled(status) {
                return 128 + wtermsig(status) as i32;
            }
            return -1;
        }
        pump(e.master);
        if waited >= timeout_ms {
            return -1;
        }
        sleep(20);
        waited += 20;
    }
}

fn termios_same(a: &Termios, b: &Termios) -> bool {
    a.iflag == b.iflag
        && a.oflag == b.oflag
        && a.cflag == b.cflag
        && a.lflag == b.lflag
        && a.line == b.line
        && a.cc == b.cc
}

fn termios_restored(e: &Ed) -> bool {
    let mut now = Termios::zeroed();
    ioctl_ptr(e.master, TCGETS, &mut now) == 0 && termios_same(&e.initial, &now)
}

fn wait_ready(e: &Ed) -> bool {
    wait_needle(e.master, e.base, b"^G Help", 30000).is_some()
}

fn file_eq(path: &[u8], expected: &[u8]) -> bool {
    let fd = open(path, O_RDONLY | O_NOFOLLOW);
    if fd < 0 {
        return false;
    }
    let mut buf = [0u8; FILE_MAX];
    let mut total = 0usize;
    loop {
        let n = read(fd as usize, &mut buf[total..]);
        if n == EINTR {
            continue;
        }
        if n < 0 {
            let _ = close(fd as usize);
            return false;
        }
        if n == 0 {
            break;
        }
        total += n as usize;
        if total >= buf.len() {
            break;
        }
    }
    let _ = close(fd as usize);
    total == expected.len() && &buf[..total] == expected
}

fn write_text(path: &[u8], text: &[u8]) -> bool {
    write_file(path, text) >= 0
}

fn make_lines(path: &[u8], count: usize) -> bool {
    let mut buf = [0u8; 4096];
    let mut n = 0usize;
    let mut i = 1usize;
    while i <= count && n + 12 < buf.len() {
        buf[n] = b'l';
        buf[n + 1] = b'i';
        buf[n + 2] = b'n';
        buf[n + 3] = b'e';
        n += 4;
        buf[n] = b'0' + ((i / 10) % 10) as u8;
        n += 1;
        buf[n] = b'0' + (i % 10) as u8;
        n += 1;
        buf[n] = b'\n';
        n += 1;
        i += 1;
    }
    write_text(path, &buf[..n])
}

fn save_quit_test() -> bool {
    if !write_text(b"/tmp/ut/edit1.txt", b"alpha\nbeta\ngamma\n") {
        return false;
    }
    let e = match spawn_edit(&[b"edit", b"/tmp/ut/edit1.txt"]) {
        Some(e) => e,
        None => return false,
    };
    let ok = wait_ready(&e);
    let from = tlen();
    send_bytes(
        e.master,
        b"X\x1b[B\x1b[F!\rnew\x0f",
    );
    let wrote = wait_needle(e.master, from, b"Wrote", 20000).is_some();
    send_bytes(e.master, b"\x18");
    let status = wait_exit(&e, 20000);
    let restored = termios_restored(&e);
    let _ = close(e.master);
    let content = file_eq(
        b"/tmp/ut/edit1.txt",
        b"Xalpha\nbeta!\nnew\ngamma\n",
    );
    detail(
        b"SAVE-QUIT",
        &[(b"ready", ok), (b"Wrote", wrote), (b"restored", restored), (b"file", content)],
        &[(b"status", status), (b"lflag", e.initial.lflag as i32)],
    );
    ok && wrote && status == 0 && restored && content
}

fn unsaved_test() -> bool {
    if !write_text(b"/tmp/ut/edit2.txt", b"keep\n") {
        return false;
    }
    let e = match spawn_edit(&[b"edit", b"/tmp/ut/edit2.txt"]) {
        Some(e) => e,
        None => return false,
    };
    let mut ok = wait_ready(&e);
    let typed = tlen();
    send_bytes(e.master, b"ZZZ");
    ok &= wait_needle(e.master, typed, b"ZZZ", 20000).is_some();
    let p1 = tlen();
    send_bytes(e.master, b"\x18");
    let prompt = wait_needle(e.master, p1, b"Save modified buffer?", 20000).is_some();
    send_bytes(e.master, b"c");
    let cancelled = wait_needle(e.master, p1, b"^G Help", 20000).is_some();
    let p2 = tlen();
    send_bytes(e.master, b"\x18");
    let prompt2 = wait_needle(e.master, p2, b"Save modified buffer?", 20000).is_some();
    send_bytes(e.master, b"n");
    let status = wait_exit(&e, 20000);
    let restored = termios_restored(&e);
    let _ = close(e.master);
    ok &= marker(b"UNSAVED-CANCEL", prompt && cancelled);
    ok &= marker(b"UNSAVED-DISCARD", prompt2 && status == 0 && restored);
    ok &= file_eq(b"/tmp/ut/edit2.txt", b"keep\n");
    ok
}

fn unnamed_test() -> bool {
    let e = match spawn_edit(&[b"edit"]) {
        Some(e) => e,
        None => return false,
    };
    let mut ok = wait_needle(e.master, e.base, b"[No Name]", 30000).is_some();
    send_bytes(e.master, b"hello unnamed");
    let p1 = tlen();
    send_bytes(e.master, b"\x0f");
    ok &= wait_needle(e.master, p1, b"File name:", 20000).is_some();
    send_bytes(e.master, b"/tmp/ut/edit3.txt\r");
    let p2 = tlen();
    ok &= wait_needle(e.master, p2, b"Wrote", 20000).is_some();
    send_bytes(e.master, b"\x18");
    ok &= wait_exit(&e, 20000) == 0;
    ok &= termios_restored(&e);
    let _ = close(e.master);
    ok &= file_eq(b"/tmp/ut/edit3.txt", b"hello unnamed");
    ok
}

fn search_cut_paste_test() -> bool {
    if !write_text(b"/tmp/ut/edit4.txt", b"one\ntwo\nthree\nfour\n") {
        return false;
    }
    let e = match spawn_edit(&[b"edit", b"/tmp/ut/edit4.txt"]) {
        Some(e) => e,
        None => return false,
    };
    let mut ok = wait_ready(&e);
    let p1 = tlen();
    send_bytes(e.master, b"\x17");
    ok &= wait_needle(e.master, p1, b"Search:", 20000).is_some();
    send_bytes(e.master, b"three\r");
    let p2 = tlen();
    ok &= wait_needle(e.master, p2, b"Match at", 20000).is_some();
    send_bytes(e.master, b"X\x0b\x15");
    let p3 = tlen();
    send_bytes(e.master, b"\x0f");
    let wrote = wait_needle(e.master, p3, b"Wrote", 20000).is_some();
    send_bytes(e.master, b"\x18");
    let status = wait_exit(&e, 20000);
    let restored = termios_restored(&e);
    let _ = close(e.master);
    let content = file_eq(b"/tmp/ut/edit4.txt", b"one\ntwo\nXthree\nfour\n");
    detail(
        b"SEARCH",
        &[(b"ready", ok), (b"Wrote", wrote), (b"restored", restored), (b"file", content)],
        &[(b"status", status)],
    );
    ok && wrote && status == 0 && restored && content
}

fn scroll_test() -> bool {
    if !make_lines(b"/tmp/ut/edit5.txt", 40) {
        return false;
    }
    let e = match spawn_edit(&[b"edit", b"/tmp/ut/edit5.txt"]) {
        Some(e) => e,
        None => return false,
    };
    let mut ok = wait_ready(&e);
    let from = tlen();
    send_bytes(e.master, b"\x0c");
    ok &= wait_needle(e.master, from, b"line01", 20000).is_some();
    let redraw = contains_from(from, b"\x1b[2J");
    ok &= marker(b"CTRL-L-REDRAW", redraw);
    send_bytes(e.master, b"\x1b[6~\x1b[6~\x1b[6~");
    let scrolled = wait_needle(e.master, from, b"line40", 20000).is_some();
    send_bytes(e.master, b"\x18");
    let status = wait_exit(&e, 20000);
    let restored = termios_restored(&e);
    let _ = close(e.master);
    detail(
        b"SCROLL",
        &[(b"ready", ok), (b"redraw", redraw), (b"line40", scrolled), (b"restored", restored)],
        &[(b"status", status)],
    );
    ok && redraw && scrolled && status == 0 && restored
}

fn help_test() -> bool {
    if !write_text(b"/tmp/ut/edit6.txt", b"help\n") {
        return false;
    }
    let e = match spawn_edit(&[b"edit", b"/tmp/ut/edit6.txt"]) {
        Some(e) => e,
        None => return false,
    };
    let mut ok = wait_ready(&e);
    let p1 = tlen();
    send_bytes(e.master, b"\x07");
    ok &= wait_needle(e.master, p1, b"FerrumOS edit help", 20000).is_some();
    let p2 = tlen();
    send_bytes(e.master, b"q");
    let back = wait_needle(e.master, p2, b"^G Help", 20000).is_some();
    send_bytes(e.master, b"\x18");
    let status = wait_exit(&e, 20000);
    let restored = termios_restored(&e);
    let _ = close(e.master);
    detail(
        b"HELP",
        &[(b"ready", ok), (b"back", back), (b"restored", restored)],
        &[(b"status", status)],
    );
    ok && back && status == 0 && restored
}

fn count_newlines(path: &[u8]) -> usize {
    let fd = open(path, O_RDONLY | O_NOFOLLOW);
    if fd < 0 {
        return 0;
    }
    let mut buf = [0u8; FILE_MAX];
    let mut total = 0usize;
    loop {
        let n = read(fd as usize, &mut buf[total..]);
        if n == EINTR {
            continue;
        }
        if n <= 0 {
            break;
        }
        total += n as usize;
        if total >= buf.len() {
            break;
        }
    }
    let _ = close(fd as usize);
    let mut c = 0usize;
    for &b in &buf[..total] {
        if b == b'\n' {
            c += 1;
        }
    }
    c
}

fn selection_test() -> bool {
    if !write_text(b"/tmp/ut/edit7.txt", b"one\ntwo\nthree\n") {
        return false;
    }
    let e = match spawn_edit(&[b"edit", b"/tmp/ut/edit7.txt"]) {
        Some(e) => e,
        None => return false,
    };
    let mut ok = wait_ready(&e);
    let from = tlen();
    // Down to the start of "two", set the mark (Ctrl-T alternate), select
    // the three letters.
    send_bytes(e.master, b"\x1b[B\x14\x1b[C\x1b[C\x1b[C");
    let highlighted = wait_needle(e.master, from, b"\x1b[7mtwo", 20000).is_some();
    send_bytes(e.master, b"\x0b\x0f");
    let wrote = wait_needle(e.master, from, b"Wrote", 20000).is_some();
    send_bytes(e.master, b"\x18");
    let status = wait_exit(&e, 20000);
    let restored = termios_restored(&e);
    let _ = close(e.master);
    let content = file_eq(b"/tmp/ut/edit7.txt", b"one\n\nthree\n");
    detail(
        b"SELECTION",
        &[(b"ready", ok), (b"highlight", highlighted), (b"Wrote", wrote), (b"restored", restored), (b"file", content)],
        &[(b"status", status)],
    );
    ok &= marker(b"SELECTION-HIGHLIGHT", highlighted);
    ok && wrote && status == 0 && restored && content
}

/// Mouse reporting: edit must emit 1000/1002/1006 on entry, accept an SGR
/// press/drag/release, show the span in reverse video, cut it with ^K and
/// disable the modes on exit.  The exact escape sequences are injected
/// through the real PTY, so this covers edit's parser, not just its state.
fn mouse_selection_test() -> bool {
    if !write_text(b"/tmp/ut/editm.txt", b"alpha\nbravo\ncharlie\n") {
        return false;
    }
    let e = match spawn_edit(&[b"edit", b"/tmp/ut/editm.txt"]) {
        Some(e) => e,
        None => return false,
    };
    let mut ok = wait_ready(&e);
    let enabled = contains_from(e.base, b"\x1b[?1000h")
        && contains_from(e.base, b"\x1b[?1002h")
        && contains_from(e.base, b"\x1b[?1006h");

    // Row 2 (screen row 2 = "alpha"), column 6..10 select "lpha".  The title
    // occupies screen row 1, the text grid starts at row 2 with a gutter.
    // With 3 lines the gutter is 4 cells ("  1 "), so column 6 is the second
    // text cell.  Press at (6,2), drag to (10,2), release there.
    let from = tlen();
    send_bytes(e.master, b"\x1b[<0;6;2M\x1b[<32;10;2M\x1b[<0;10;2m");
    let highlighted = wait_needle(e.master, from, b"\x1b[7mlph", 20000).is_some();
    let selected = wait_needle(e.master, from, b"Selected 4 bytes", 20000).is_some();

    // A drag far outside the grid must clamp to the nearest text cell, not
    // wrap into the gutter or an unrelated row.  The buffer has a trailing
    // newline, so its last line is the empty 4th line; a drag to cell
    // (300,999) therefore clamps to end-of-buffer: offsets 1..20, i.e. the
    // remaining 19 bytes.
    let far = tlen();
    send_bytes(e.master, b"\x1b[<0;6;2M\x1b[<32;300;999M\x1b[<0;300;999m");
    let clamped = wait_needle(e.master, far, b"Selected 19 bytes", 20000).is_some();

    // ^K cuts the mouse selection exactly like a keyboard mark.
    let cut = tlen();
    send_bytes(e.master, b"\x0b\x0f");
    let wrote = wait_needle(e.master, cut, b"Wrote", 20000).is_some();
    send_bytes(e.master, b"\x18");
    let status = wait_exit(&e, 20000);
    // `wait_exit` returns the moment the child is reaped; drain the last
    // queued bytes (the mouse-disable sequences) before checking them.
    pump(e.master);
    let restored = termios_restored(&e);
    let disabled = contains_from(e.base, b"\x1b[?1006l")
        && contains_from(e.base, b"\x1b[?1002l")
        && contains_from(e.base, b"\x1b[?1000l");
    let _ = close(e.master);
    // "alpha\nbravo\ncharlie\n" minus offsets 1..20 leaves "a".
    let content = file_eq(b"/tmp/ut/editm.txt", b"a");
    detail(
        b"MOUSE-SELECT",
        &[
            (b"ready", ok),
            (b"enabled", enabled),
            (b"highlight", highlighted),
            (b"selected", selected),
            (b"clamped", clamped),
            (b"Wrote", wrote),
            (b"restored", restored),
            (b"disabled", disabled),
            (b"file", content),
        ],
        &[(b"status", status)],
    );
    ok &= marker(b"MOUSE-ENABLE", enabled);
    ok &= marker(b"MOUSE-SELECT-HIGHLIGHT", highlighted);
    ok &= marker(b"MOUSE-SELECT-REPORT", selected);
    ok &= marker(b"MOUSE-SELECT-CLAMP", clamped);
    ok &= marker(b"MOUSE-DISABLE", disabled);
    ok && wrote && status == 0 && restored && content
}

fn undo_redo_test() -> bool {    if !write_text(b"/tmp/ut/edit8.txt", b"") {
        return false;
    }
    let e = match spawn_edit(&[b"edit", b"/tmp/ut/edit8.txt"]) {
        Some(e) => e,
        None => return false,
    };
    let mut ok = wait_ready(&e);
    let typed = tlen();
    send_bytes(e.master, b"abc");
    ok &= wait_needle(e.master, typed, b"abc", 20000).is_some();
    let u = tlen();
    send_bytes(e.master, b"\x1bu");
    ok &= wait_needle(e.master, u, b"Undo", 20000).is_some();
    let s1 = tlen();
    send_bytes(e.master, b"\x0f");
    ok &= wait_needle(e.master, s1, b"Wrote", 20000).is_some();
    let undone_empty = file_eq(b"/tmp/ut/edit8.txt", b"");
    let r = tlen();
    send_bytes(e.master, b"\x1be");
    ok &= wait_needle(e.master, r, b"Redo", 20000).is_some();
    let s2 = tlen();
    send_bytes(e.master, b"\x0f");
    ok &= wait_needle(e.master, s2, b"Wrote", 20000).is_some();
    let redone = file_eq(b"/tmp/ut/edit8.txt", b"abc");
    send_bytes(e.master, b"\x18");
    let status = wait_exit(&e, 20000);
    let restored = termios_restored(&e);
    let _ = close(e.master);
    detail(
        b"UNDO-REDO",
        &[(b"ready", ok), (b"undo", undone_empty), (b"redo", redone), (b"restored", restored)],
        &[(b"status", status)],
    );
    ok && undone_empty && redone && status == 0 && restored
}

fn regex_search_test() -> bool {
    if !write_text(b"/tmp/ut/edit9.txt", b"one\nthree\nfour\n") {
        return false;
    }
    let e = match spawn_edit(&[b"edit", b"/tmp/ut/edit9.txt"]) {
        Some(e) => e,
        None => return false,
    };
    let mut ok = wait_ready(&e);
    let p1 = tlen();
    send_bytes(e.master, b"\x17");
    ok &= wait_needle(e.master, p1, b"Search:", 20000).is_some();
    send_bytes(e.master, b"t..ee\r");
    let p2 = tlen();
    ok &= wait_needle(e.master, p2, b"Match at", 20000).is_some();
    send_bytes(e.master, b"X\x0f");
    let p3 = tlen();
    ok &= wait_needle(e.master, p3, b"Wrote", 20000).is_some();
    send_bytes(e.master, b"\x18");
    let status = wait_exit(&e, 20000);
    let restored = termios_restored(&e);
    let _ = close(e.master);
    let content = file_eq(b"/tmp/ut/edit9.txt", b"one\nXthree\nfour\n");
    detail(
        b"REGEX",
        &[(b"ready", ok), (b"contained", contains_from(p2, b"Xthree")), (b"restored", restored), (b"file", content)],
        &[(b"status", status)],
    );
    ok && status == 0 && restored && content
}

fn replace_test() -> bool {
    if !write_text(b"/tmp/ut/edit10.txt", b"foo foo\n") {
        return false;
    }
    let e = match spawn_edit(&[b"edit", b"/tmp/ut/edit10.txt"]) {
        Some(e) => e,
        None => return false,
    };
    let mut ok = wait_ready(&e);
    let p1 = tlen();
    send_bytes(e.master, b"\x1c");
    ok &= wait_needle(e.master, p1, b"Search for:", 20000).is_some();
    send_bytes(e.master, b"foo\r");
    let p2 = tlen();
    ok &= wait_needle(e.master, p2, b"Replace with:", 20000).is_some();
    send_bytes(e.master, b"bar\r");
    let p3 = tlen();
    ok &= wait_needle(e.master, p3, b"Replace this?", 20000).is_some();
    send_bytes(e.master, b"a");
    let p4 = tlen();
    ok &= wait_needle(e.master, p4, b"Replaced 2", 20000).is_some();
    send_bytes(e.master, b"\x0f");
    let p5 = tlen();
    ok &= wait_needle(e.master, p5, b"Wrote", 20000).is_some();
    send_bytes(e.master, b"\x18");
    let status = wait_exit(&e, 20000);
    let restored = termios_restored(&e);
    let _ = close(e.master);
    let content = file_eq(b"/tmp/ut/edit10.txt", b"bar bar\n");
    detail(
        b"REPLACE",
        &[(b"ready", ok), (b"prompt", contains_from(p3, b"Replace this?")), (b"restored", restored), (b"file", content)],
        &[(b"status", status)],
    );
    ok && status == 0 && restored && content
}

fn goto_test() -> bool {
    if !write_text(b"/tmp/ut/edit11.txt", b"l1\nl2\nl3\nl4\n") {
        return false;
    }
    let e = match spawn_edit(&[b"edit", b"/tmp/ut/edit11.txt"]) {
        Some(e) => e,
        None => return false,
    };
    let mut ok = wait_ready(&e);
    let p1 = tlen();
    send_bytes(e.master, b"\x1f");
    ok &= wait_needle(e.master, p1, b"Go to line", 20000).is_some();
    send_bytes(e.master, b"3,2\r");
    send_bytes(e.master, b"X\x0f");
    let p2 = tlen();
    ok &= wait_needle(e.master, p2, b"Wrote", 20000).is_some();
    send_bytes(e.master, b"\x18");
    let status = wait_exit(&e, 20000);
    let restored = termios_restored(&e);
    let _ = close(e.master);
    let content = file_eq(b"/tmp/ut/edit11.txt", b"l1\nl2\nlX3\nl4\n");
    detail(
        b"GOTO",
        &[(b"ready", ok), (b"restored", restored), (b"file", content)],
        &[(b"status", status)],
    );
    ok && status == 0 && restored && content
}

fn insert_file_test() -> bool {
    if !write_text(b"/tmp/ut/edit12.txt", b"abc")
        || !write_text(b"/tmp/ut/edit12b.txt", b"DEF")
    {
        return false;
    }
    let e = match spawn_edit(&[b"edit", b"/tmp/ut/edit12.txt"]) {
        Some(e) => e,
        None => return false,
    };
    let mut ok = wait_ready(&e);
    let p1 = tlen();
    send_bytes(e.master, b"\x12");
    ok &= wait_needle(e.master, p1, b"Insert file:", 20000).is_some();
    send_bytes(e.master, b"/tmp/ut/edit12b.txt\r");
    let p2 = tlen();
    ok &= wait_needle(e.master, p2, b"Inserted", 20000).is_some();
    send_bytes(e.master, b"\x0f");
    let p3 = tlen();
    ok &= wait_needle(e.master, p3, b"Wrote", 20000).is_some();
    send_bytes(e.master, b"\x18");
    let status = wait_exit(&e, 20000);
    let restored = termios_restored(&e);
    let _ = close(e.master);
    let content = file_eq(b"/tmp/ut/edit12.txt", b"DEFabc");
    detail(
        b"INSERT-FILE",
        &[(b"ready", ok), (b"restored", restored), (b"file", content)],
        &[(b"status", status)],
    );
    ok && status == 0 && restored && content
}

fn save_as_test() -> bool {
    if !write_text(b"/tmp/ut/edit13.txt", b"orig\n") {
        return false;
    }
    let e = match spawn_edit(&[b"edit", b"/tmp/ut/edit13.txt"]) {
        Some(e) => e,
        None => return false,
    };
    let mut ok = wait_ready(&e);
    send_bytes(e.master, b"Z");
    let p1 = tlen();
    send_bytes(e.master, b"\x1bs");
    ok &= wait_needle(e.master, p1, b"Write to file:", 20000).is_some();
    // Ctrl-U clears the prefilled name in the prompt.
    send_bytes(e.master, b"\x15/tmp/ut/edit13b.txt\r");
    let p2 = tlen();
    ok &= wait_needle(e.master, p2, b"Wrote", 20000).is_some();
    send_bytes(e.master, b"\x18");
    let status = wait_exit(&e, 20000);
    let restored = termios_restored(&e);
    let _ = close(e.master);
    let original = file_eq(b"/tmp/ut/edit13.txt", b"orig\n");
    let copy = file_eq(b"/tmp/ut/edit13b.txt", b"Zorig\n");
    detail(
        b"SAVE-AS",
        &[(b"ready", ok), (b"original", original), (b"copy", copy), (b"restored", restored)],
        &[(b"status", status)],
    );
    ok && original && copy && status == 0 && restored
}

fn indent_test() -> bool {
    if !write_text(b"/tmp/ut/edit14.txt", b"a\nb\n") {
        return false;
    }
    let e = match spawn_edit(&[b"edit", b"/tmp/ut/edit14.txt"]) {
        Some(e) => e,
        None => return false,
    };
    let mut ok = wait_ready(&e);
    let p1 = tlen();
    send_bytes(e.master, b"\x1b[B\x1b}");
    ok &= wait_needle(e.master, p1, b"Indented", 20000).is_some();
    send_bytes(e.master, b"\x0f");
    let p2 = tlen();
    ok &= wait_needle(e.master, p2, b"Wrote", 20000).is_some();
    send_bytes(e.master, b"\x18");
    let status = wait_exit(&e, 20000);
    let restored = termios_restored(&e);
    let _ = close(e.master);
    let content = file_eq(b"/tmp/ut/edit14.txt", b"a\n\tb\n");
    detail(
        b"INDENT",
        &[(b"ready", ok), (b"restored", restored), (b"file", content)],
        &[(b"status", status)],
    );
    ok && status == 0 && restored && content
}

fn justify_test() -> bool {
    if !write_text(
        b"/tmp/ut/edit15.txt",
        b"aaaaa bbbbb ccccc ddddd eeeee fffff ggggg hhhhh iiiii jjjjj kkkkk lllll mmmmm nnnnn ooooo ppppp\n",
    ) {
        return false;
    }
    let e = match spawn_edit(&[b"edit", b"/tmp/ut/edit15.txt"]) {
        Some(e) => e,
        None => return false,
    };
    let mut ok = wait_ready(&e);
    let p1 = tlen();
    send_bytes(e.master, b"\x0a");
    ok &= wait_needle(e.master, p1, b"Justified", 20000).is_some();
    send_bytes(e.master, b"\x0f");
    let p2 = tlen();
    ok &= wait_needle(e.master, p2, b"Wrote", 20000).is_some();
    send_bytes(e.master, b"\x18");
    let status = wait_exit(&e, 20000);
    let restored = termios_restored(&e);
    let _ = close(e.master);
    let wrapped = count_newlines(b"/tmp/ut/edit15.txt") >= 2;
    detail(
        b"JUSTIFY",
        &[(b"ready", ok), (b"wrapped", wrapped), (b"restored", restored)],
        &[(b"status", status)],
    );
    ok && wrapped && status == 0 && restored
}

fn signal_restore_test() -> bool {
    if !write_text(b"/tmp/ut/edit16.txt", b"signal\n") {
        return false;
    }
    let e = match spawn_edit(&[b"edit", b"/tmp/ut/edit16.txt"]) {
        Some(e) => e,
        None => return false,
    };
    let mut ok = wait_ready(&e);
    send_bytes(e.master, b"XYZ");
    let r = kill_sig(e.pid as i32, SIGTERM);
    let status = wait_exit(&e, 20000);
    let restored = termios_restored(&e);
    let _ = close(e.master);
    let unchanged = file_eq(b"/tmp/ut/edit16.txt", b"signal\n");
    detail(
        b"SIGNAL",
        &[(b"ready", ok), (b"kill", r == 0), (b"restored", restored), (b"file", unchanged)],
        &[(b"status", status)],
    );
    ok &= marker(b"SIGNAL-RESTORE", r == 0 && status == 143 && restored && unchanged);
    ok && status == 143 && restored
}

fn save_error_test() -> bool {
    let e = match spawn_edit(&[b"edit", b"/no/such/dir/file"]) {
        Some(e) => e,
        None => return false,
    };
    let mut ok = wait_needle(e.master, e.base, b"/no/such/dir/file", 30000).is_some();
    send_bytes(e.master, b"abc");
    let p1 = tlen();
    send_bytes(e.master, b"\x0f");
    ok &= wait_needle(e.master, p1, b"Cannot save", 20000).is_some();
    let p2 = tlen();
    send_bytes(e.master, b"\x18");
    ok &= wait_needle(e.master, p2, b"Save modified buffer?", 20000).is_some();
    send_bytes(e.master, b"n");
    ok &= wait_exit(&e, 20000) == 0;
    ok &= termios_restored(&e);
    let _ = close(e.master);
    ok
}

fn open_error_test() -> bool {
    let e = match spawn_edit(&[b"edit", b"/bin"]) {
        Some(e) => e,
        None => return false,
    };
    let status = wait_exit(&e, 20000);
    let _ = pump(e.master);
    let msg = contains_from(e.base, b"is a directory");
    let _ = close(e.master);
    marker(b"OPEN-DIRECTORY", status == 2 && msg)
}

fn non_tty_test() -> bool {
    let out = open(
        b"/tmp/editprobe.out",
        O_WRONLY | O_CREAT | O_TRUNC | O_NOFOLLOW,
    );
    let devnull = open(b"/dev/null", O_RDONLY);
    if out < 0 || devnull < 0 {
        if out >= 0 {
            let _ = close(out as usize);
        }
        if devnull >= 0 {
            let _ = close(devnull as usize);
        }
        return false;
    }
    let argv: [&[u8]; 2] = [b"edit", b"/tmp/ut/edit1.txt"];
    let pid = spawn_ex(
        b"/bin/edit",
        &argv,
        &TOOL_ENV,
        devnull,
        out,
        out,
    );
    let _ = close(out as usize);
    let _ = close(devnull as usize);
    if pid <= 0 {
        return false;
    }
    let mut status = 0u32;
    let mut waited = 0u32;
    loop {
        let r = wait_status(pid as usize, WNOHANG, &mut status);
        if r == pid as isize {
            break;
        }
        if waited >= 20000 {
            return false;
        }
        sleep(20);
        waited += 20;
    }
    let mut text = [0u8; 512];
    let fd = open(b"/tmp/editprobe.out", O_RDONLY);
    if fd < 0 {
        return false;
    }
    let n = read(fd as usize, &mut text);
    let _ = close(fd as usize);
    let n = if n > 0 { n as usize } else { 0 };
    let code = if wifexited(status) { wexitstatus(status) as i32 } else { -1 };
    code == 2 && find_from(&text[..n], b"not a terminal", 0).is_some()
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let _ = mkdir(b"/tmp/ut");
    let _ = signal(SIGHUP, SIG_IGN);
    let _ = unlink(b"/tmp/ut/edit1.txt");
    let mut all = true;
    all &= marker(b"SETSID", setsid() == getpid());
    all &= marker(b"SAVE-QUIT", save_quit_test());
    all &= marker(b"UNSAVED", unsaved_test());
    all &= marker(b"UNNAMED-SAVE", unnamed_test());
    all &= marker(b"SEARCH-CUT-PASTE", search_cut_paste_test());
    all &= marker(b"SCROLL", scroll_test());
    all &= marker(b"HELP", help_test());
    all &= marker(b"SELECTION", selection_test());
    all &= marker(b"MOUSE-SELECTION", mouse_selection_test());
    all &= marker(b"UNDO-REDO", undo_redo_test());
    all &= marker(b"REGEX-SEARCH", regex_search_test());
    all &= marker(b"REPLACE", replace_test());
    all &= marker(b"GOTO", goto_test());
    all &= marker(b"INSERT-FILE", insert_file_test());
    all &= marker(b"SAVE-AS", save_as_test());
    all &= marker(b"INDENT", indent_test());
    all &= marker(b"JUSTIFY", justify_test());
    all &= marker(b"SIGNAL-RESTORE", signal_restore_test());
    all &= marker(b"SAVE-ERROR", save_error_test());
    all &= open_error_test();
    all &= marker(b"NON-TTY", non_tty_test());
    if all {
        write_all(1, b"EDIT-RESULT PASS\n");
        0
    } else {
        write_all(1, b"EDIT-RESULT FAIL\n");
        1
    }
}
