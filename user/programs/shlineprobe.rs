// shlineprobe: drive the native `/bin/sh -i` line editor and persistent
// history through real PTYs.
//
// This is a test-only freestanding native program (`int 0x80` / native table).
// It allocates `/dev/ptmx` with O_NOCTTY, spawns `sh -i` on the slave, and
// behaves like a terminal emulator: it sends printable bytes, arrow keys,
// Home/End, backspace and control characters, then checks the command output
// and the history file.  Four separate shells are used:
//
//   1. editing keys + history navigation + Ctrl-C/Ctrl-D + `history -w`
//   2. a second shell with the same HISTFILE (persistence across processes)
//   3. HISTFILE unset + HOME=/tmp + HISTSIZE/HISTFILESIZE limits
//   4. an explicitly unwritable HISTFILE + HOME fallback
//
// Each check prints SHEDIT-OK / SHEDIT-FAIL; the summary is SHEDIT-RESULT.
#![no_std]
#![no_main]

include!("../userlib.rs");

const OUT_MAX: usize = 262144;
const FILE_MAX: usize = 32768;
static mut TRANSCRIPT: [u8; OUT_MAX] = [0; OUT_MAX];
static mut TLEN: usize = 0;
static mut FILEBUF: [u8; FILE_MAX] = [0; FILE_MAX];
static mut FLEN: usize = 0;

fn tlen() -> usize {
    unsafe { TLEN }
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
    for i in from..=hay.len() - needle.len() {
        if &hay[i..i + needle.len()] == needle {
            return Some(i);
        }
    }
    None
}

fn contains_from(from: usize, needle: &[u8]) -> bool {
    find_from(tslice(), needle, from).is_some()
}

/// Count the run of 0x08 bytes ending at `end` (exclusive) in the transcript.
fn backspace_run_before(end: usize) -> usize {
    let t = tslice();
    let mut i = end.min(t.len());
    let mut n = 0usize;
    while i > 0 && t[i - 1] == 0x08 {
        n += 1;
        i -= 1;
    }
    n
}

/// The line editor redraws the prompt+line and then emits exactly one
/// backspace per character between the cursor and the end of the line.  A
/// renderer that counts the buffer without the prompt emits `prompt_len` extra
/// backspaces, which parks the visible cursor at column 0 while insertion still
/// happens at the right offset.  Assert the count is exact.
fn check_cursor_col(master: usize, text: &[u8], want_bs: usize) -> bool {
    let from = tlen();
    send_bytes(master, text);
    // Wait for the redraw that ends this edit, then measure the backspace run.
    if wait_needle(master, from, b"\x08", 20000).is_none() && tlen() == from {
        return false;
    }
    // Give the editor a moment to finish the redraw for this keystroke.
    for _ in 0..40 {
        pump(master);
        if backspace_run_before(tlen()) == want_bs {
            break;
        }
        let mut b = [0u8; 1];
        let _ = read(master, &mut b);
    }
    let ok = backspace_run_before(tlen()) == want_bs;
    // Leave the shell at a clean prompt so the next check starts fresh.
    send_bytes(master, b"\x15");
    let _ = wait_needle(master, tlen(), b"\r\n", 20000);
    ok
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

/// Wait until `needle` is found at/after `from`; return the index just past
/// the match so callers can look for a later prompt.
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

fn wait_prompt_after(master: usize, from: usize, timeout_ms: u32) -> bool {
    wait_needle(master, from, b"SHP> ", timeout_ms).is_some()
}

fn send_bytes(master: usize, s: &[u8]) {
    write_all(master, s);
}

fn run_command(master: usize, bytes: &[u8], expect: &[u8], timeout_ms: u32) -> bool {
    let from = tlen();
    send_bytes(master, bytes);
    wait_needle(master, from, expect, timeout_ms).is_some()
}

fn run_command_parts(
    master: usize,
    parts: &[&[u8]],
    expect: &[u8],
    timeout_ms: u32,
) -> bool {
    let from = tlen();
    for part in parts {
        send_bytes(master, part);
    }
    wait_needle(master, from, expect, timeout_ms).is_some()
}

fn marker(name: &str, ok: bool) -> bool {
    if ok {
        write_all(1, b"SHEDIT-OK ");
    } else {
        write_all(1, b"SHEDIT-FAIL ");
    }
    write_all(1, name.as_bytes());
    write_all(1, b"\n");
    ok
}

/// Open one `/dev/ptmx` pair.  Returns (master, slave, pty number).
fn alloc_pty() -> Option<(usize, isize, u32)> {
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
    if ptn >= 1000 {
        path[plen] = b'0' + ((ptn / 1000) % 10) as u8;
        plen += 1;
    }
    if ptn >= 100 {
        path[plen] = b'0' + ((ptn / 100) % 10) as u8;
        plen += 1;
    }
    if ptn >= 10 {
        path[plen] = b'0' + ((ptn / 10) % 10) as u8;
        plen += 1;
    }
    path[plen] = b'0' + (ptn % 10) as u8;
    plen += 1;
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
    Some((master, slave, ptn))
}

struct Proc {
    master: usize,
    pid: u32,
    initial: Termios,
}

fn spawn_test_shell(envp: &[&[u8]]) -> Option<Proc> {
    let (master, slave, _ptn) = alloc_pty()?;
    let mut initial = Termios::zeroed();
    if ioctl_ptr(master, TCGETS, &mut initial) < 0 {
        let _ = close(master);
        let _ = close(slave as usize);
        return None;
    }
    let argv: [&[u8]; 2] = [b"sh", b"-i"];
    let spawned = spawn_ex(
        b"/bin/sh",
        &argv,
        envp,
        slave,
        slave,
        slave,
    );
    let _ = close(slave as usize);
    if spawned <= 0 {
        let _ = close(master);
        return None;
    }
    Some(Proc {
        master,
        pid: spawned as u32,
        initial,
    })
}

fn wait_exit(p: &Proc, timeout_ms: u32) -> i32 {
    let mut status = 0u32;
    let mut waited = 0u32;
    loop {
        let r = wait_status(p.pid as usize, WNOHANG, &mut status);
        if r == p.pid as isize {
            if wifexited(status) {
                return wexitstatus(status) as i32;
            }
            if wifsignaled(status) {
                return 128 + wtermsig(status) as i32;
            }
            return -1;
        }
        pump(p.master);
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

fn termios_after_exit(p: &Proc) -> bool {
    let mut now = Termios::zeroed();
    if ioctl_ptr(p.master, TCGETS, &mut now) < 0 {
        return false;
    }
    termios_same(&p.initial, &now)
}

fn read_file_into(path: &[u8]) -> usize {
    unsafe {
        FLEN = 0;
        let fd = open(path, 0);
        if fd < 0 {
            return 0;
        }
        let mut total = 0usize;
        loop {
            let buf = core::slice::from_raw_parts_mut(
                (core::ptr::addr_of_mut!(FILEBUF) as *mut u8).add(total),
                FILE_MAX - total,
            );
            if buf.is_empty() {
                break;
            }
            let n = read(fd as usize, buf);
            if n <= 0 {
                break;
            }
            total += n as usize;
        }
        let _ = close(fd as usize);
        FLEN = total;
        total
    }
}

fn file_contains(path: &[u8], needle: &[u8]) -> bool {
    let n = read_file_into(path);
    unsafe {
        let hay = core::slice::from_raw_parts(core::ptr::addr_of!(FILEBUF) as *const u8, n);
        find_from(hay, needle, 0).is_some()
    }
}

fn count_file_line(path: &[u8], line: &[u8]) -> usize {
    let n = read_file_into(path);
    unsafe {
        let hay = core::slice::from_raw_parts(core::ptr::addr_of!(FILEBUF) as *const u8, n);
        let mut count = 0usize;
        let mut start = 0usize;
        while start < hay.len() {
            let mut end = start;
            while end < hay.len() && hay[end] != b'\n' {
                end += 1;
            }
            let mut content_end = end;
            if content_end > start && hay[content_end - 1] == b'\r' {
                content_end -= 1;
            }
            if content_end - start == line.len() && &hay[start..content_end] == line {
                count += 1;
            }
            start = end + 1;
        }
        count
    }
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let sid = setsid();
    let mut all = true;
    all &= marker("SETSID", sid == getpid());

    // ------------------------------------------------------------------
    // Shell 1: editing keys, history navigation, Ctrl-C/Ctrl-D, history -w
    // ------------------------------------------------------------------
    let _ = unlink(b"/tmp/shline-hist");
    let env1: [&[u8]; 8] = [
        b"PATH=/bin:/disk/bin",
        b"HOME=/tmp",
        b"PS1=SHP> ",
        b"TERM=dumb",
        b"HISTFILE=/tmp/shline-hist",
        b"HISTCONTROL=ignoredups",
        b"HISTSIZE=1000",
        b"HISTFILESIZE=1000",
    ];
    let p1 = match spawn_test_shell(&env1) {
        Some(p) => p,
        None => {
            marker("SPAWN1", false);
            write_all(1, b"SHEDIT-RESULT FAIL\n");
            return 1;
        }
    };
    if !wait_prompt_after(p1.master, 0, 30000) {
        marker("PROMPT", false);
        write_all(1, b"SHEDIT-RESULT FAIL\n");
        return 1;
    }
    all &= marker("PROMPT", true);

    let m = p1.master;
    // Left arrow then insert before the final C: `echo AB$((1))C` -> AB1XC.
    all &= marker(
        "LEFT-INSERT",
        run_command(m, b"echo AB$((1))C\x1b[DX\r", b"AB1XC", 20000),
    );
    // Cursor column: after typing a full line the cursor is at the end, so the
    // redraw must emit exactly ONE backspace per character past the cursor
    // (zero here).  Counting the buffer without the prompt emits prompt+1.
    all &= marker(
        "CURSOR-COL-END",
        check_cursor_col(m, b"echo AB$((1))C", 0),
    );
    // Backspace over X then type Y.
    all &= marker(
        "BACKSPACE",
        run_command(m, b"echo BAD$((1))X\x7fY\r", b"BAD1Y", 20000),
    );
    // Home, prepend `echo hello `, End, append `!`.
    all &= marker(
        "HOME-END",
        run_command_parts(
            m,
            &[b"world$((1))\x1b[H", b"echo hello ", b"\x1b[F!\r"],
            b"hello world1!",
            20000,
        ),
    );
    // Ctrl-U discards the junk prefix.
    all &= marker(
        "CTRL-U",
        run_command(m, b"junkjunk\x15echo CU$((1))\r", b"CU1", 20000),
    );
    // Left x3 then Ctrl-K removes the `xyz` suffix.
    all &= marker(
        "CTRL-K",
        run_command(
            m,
            b"echo CK$((1))xyz\x1b[D\x1b[D\x1b[D\x0b\r",
            b"CK1",
            20000,
        ),
    );
    // Ctrl-W rubs out the final word.
    all &= marker(
        "CTRL-W",
        run_command(m, b"echo CW$((1)) junk\x17\r", b"CW1", 20000),
    );
    let clear_from = tlen();
    let ctrl_l_ok = run_command(m, b"echo CL$((1))\x0c\r", b"CL1", 20000);
    let clear_seen = contains_from(clear_from, b"\x1b[2J\x1b[H");
    all &= marker("CTRL-L", ctrl_l_ok && clear_seen);

    // Up recalls the previous command (`echo CL$((1))`).
    all &= marker(
        "UP-RECALL",
        run_command(m, b"\x1b[A\r", b"CL1", 20000),
    );
    // Draft, Up (recall), Down (restore the draft), Enter.
    all &= marker(
        "UP-DOWN-DRAFT",
        run_command(m, b"echo DRAFT$((1))\x1b[A\x1b[B\r", b"DRAFT1", 20000),
    );

    // Ctrl-C abandons a partially typed line and prints a fresh prompt.
    let cancel_from = tlen();
    send_bytes(m, b"echo NOPE$((1))");
    sleep(100);
    send_bytes(m, b"\x03");
    let cancel_pos = wait_needle(m, cancel_from, b"^C", 20000);
    let cancel_prompt = match cancel_pos {
        Some(pos) => wait_prompt_after(m, pos, 20000),
        None => false,
    };
    let cancel_clean = !contains_from(cancel_from, b"NOPE1");
    all &= marker(
        "CTRL-C-CANCEL",
        cancel_pos.is_some() && cancel_prompt && cancel_clean,
    );
    all &= marker(
        "AFTER-CANCEL",
        run_command(m, b"echo AFTER$((1))\r", b"AFTER1", 20000),
    );

    // history -c then -r reloads the file; the listing must contain an
    // earlier command (the typed line itself does not contain this text).
    all &= marker(
        "HISTORY-R",
        run_command(
            m,
            b"history -c; history -r; history\r",
            b"echo AFTER$((1))",
            20000,
        ),
    );
    // `history -w` rewrites the file before the duplicate test.
    all &= marker(
        "HISTORY-W",
        run_command(m, b"history -w; echo HW$((1))\r", b"HW1", 20000),
    );
    // Two adjacent identical commands with HISTCONTROL=ignoredups.
    all &= marker(
        "DUP-1",
        run_command(m, b"echo DUP$((1))\r", b"DUP1", 20000),
    );
    all &= marker(
        "DUP-2",
        run_command(m, b"echo DUP$((1))\r", b"DUP1", 20000),
    );

    // Ctrl-D on an empty line is EOF and exits with the last status (0).
    send_bytes(m, b"\x04");
    let p1_status = wait_exit(&p1, 20000);
    all &= marker("CTRL-D-EOF", p1_status == 0);
    all &= marker("TERMIOS-RESTORED", termios_after_exit(&p1));
    all &= marker(
        "HISTFILE-CONTENT",
        file_contains(b"/tmp/shline-hist", b"echo AFTER$((1))")
            && file_contains(b"/tmp/shline-hist", b"history -w; echo HW$((1))"),
    );
    let dup_lines = count_file_line(b"/tmp/shline-hist", b"echo DUP$((1))");
    all &= marker("IGNOREDUPS-FILE", dup_lines == 1);
    let _ = close(p1.master);
    tappend(b"\n");

    // ------------------------------------------------------------------
    // Shell 2: load the same HISTFILE, Up recalls the last command (DUP)
    // ------------------------------------------------------------------
    let env2: [&[u8]; 5] = [
        b"PATH=/bin:/disk/bin",
        b"HOME=/tmp",
        b"PS1=SHP> ",
        b"HISTFILE=/tmp/shline-hist",
        b"HISTCONTROL=ignoredups",
    ];
    match spawn_test_shell(&env2) {
        Some(p2) => {
            if wait_prompt_after(p2.master, 0, 30000) {
                all &= marker("SECOND-PROMPT", true);
                all &= marker(
                    "HISTORY-PERSIST-UP",
                    run_command(p2.master, b"\x1b[A\r", b"DUP1", 20000),
                );
            } else {
                all &= marker("SECOND-PROMPT", false);
                all &= marker("HISTORY-PERSIST-UP", false);
            }
            send_bytes(p2.master, b"\x04");
            all &= marker("SECOND-EXIT", wait_exit(&p2, 20000) == 0);
            all &= marker("SECOND-TERMIOS", termios_after_exit(&p2));
            let _ = close(p2.master);
            tappend(b"\n");
        }
        None => {
            all &= marker("SECOND-PROMPT", false);
            all &= marker("HISTORY-PERSIST-UP", false);
        }
    }

    // ------------------------------------------------------------------
    // Shell 3: HISTFILE unset -> $HOME/.sh_history; HISTSIZE/HISTFILESIZE
    // ------------------------------------------------------------------
    let _ = unlink(b"/tmp/.sh_history");
    let env3: [&[u8]; 6] = [
        b"PATH=/bin:/disk/bin",
        b"HOME=/tmp",
        b"PS1=SHP> ",
        b"HISTSIZE=3",
        b"HISTFILESIZE=2",
        b"TERM=dumb",
    ];
    match spawn_test_shell(&env3) {
        Some(p3) => {
            let mut ok = wait_prompt_after(p3.master, 0, 30000);
            ok &= run_command(p3.master, b"echo FB$((1))\r", b"FB1", 20000);
            ok &= run_command(p3.master, b"echo FB$((2))\r", b"FB2", 20000);
            ok &= run_command(p3.master, b"echo FB$((3))\r", b"FB3", 20000);
            send_bytes(p3.master, b"\x04");
            ok &= wait_exit(&p3, 20000) == 0;
            let home_ok = file_contains(b"/tmp/.sh_history", b"echo FB$((2))")
                && file_contains(b"/tmp/.sh_history", b"echo FB$((3))");
            let limited = !file_contains(b"/tmp/.sh_history", b"echo FB$((1))");
            all &= marker("FALLBACK-HOME", ok && home_ok);
            all &= marker("HISTFILESIZE-LIMIT", home_ok && limited);
            let _ = close(p3.master);
            tappend(b"\n");
        }
        None => {
            all &= marker("FALLBACK-HOME", false);
            all &= marker("HISTFILESIZE-LIMIT", false);
        }
    }

    // ------------------------------------------------------------------
    // Shell 4: explicit unwritable HISTFILE -> HOME fallback
    // ------------------------------------------------------------------
    let _ = unlink(b"/tmp/.sh_history");
    let env4: [&[u8]; 5] = [
        b"PATH=/bin:/disk/bin",
        b"HOME=/tmp",
        b"PS1=SHP> ",
        b"HISTFILE=/no/such/dir/hist",
        b"TERM=dumb",
    ];
    match spawn_test_shell(&env4) {
        Some(p4) => {
            let mut ok = wait_prompt_after(p4.master, 0, 30000);
            ok &= run_command(p4.master, b"echo FBK$((1))\r", b"FBK1", 20000);
            send_bytes(p4.master, b"\x04");
            ok &= wait_exit(&p4, 20000) == 0;
            let fallback = file_contains(b"/tmp/.sh_history", b"echo FBK$((1))");
            all &= marker("FALLBACK-UNWRITABLE", ok && fallback);
            let _ = close(p4.master);
            tappend(b"\n");
        }
        None => {
            all &= marker("FALLBACK-UNWRITABLE", false);
        }
    }

    if all {
        write_all(1, b"SHEDIT-RESULT PASS\n");
        0
    } else {
        write_all(1, b"SHEDIT-RESULT FAIL\n");
        1
    }
}
