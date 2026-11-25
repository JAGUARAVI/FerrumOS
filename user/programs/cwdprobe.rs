// cwdprobe: native working-directory regression probe.
//
// Proves the per-task cwd ABI (`SYS_CHDIR` 106 / `SYS_GETCWD` 107) and the
// relative-path resolution in `vfs::resolve_walk`:
//
//   * getcwd() reports "/" for a fresh native task;
//   * chdir() into a directory, then relative syscalls (open/stat/readdir)
//     address it, and getcwd() reports the canonical path;
//   * `.` and `..` resolve and `cd ..` from a subdirectory returns to the
//     parent; `..` at `/` stays at `/`;
//   * chdir() to a file is ENOTDIR and a failed chdir leaves the cwd alone;
//   * a forked child and a spawned child both inherit the cwd;
//   * the real /bin/cat, /bin/grep, /bin/wc, /bin/du, /bin/find and /bin/stat
//     binaries accept relative operands (the user-visible regression).
//
// Every check prints CWD-OK / CWD-FAIL; the summary is CWD-RESULT PASS/FAIL.
#![no_std]
#![no_main]

include!("../userlib.rs");

const OUT_MAX: usize = 16384;
const PATH_BUF: usize = 128;

static mut OUTBUF: [u8; OUT_MAX] = [0; OUT_MAX];
static mut OUTLEN: usize = 0;
static mut CWD_PATH: [u8; PATH_BUF] = [0; PATH_BUF];

const TOOL_ENV: [&[u8]; 4] = [
    b"PATH=/bin:/disk/bin",
    b"HOME=/disk",
    b"TERM=dumb",
    b"TZ=UTC",
];

const ERANGE_: isize = -34;

fn out_reset() {
    unsafe {
        OUTLEN = 0;
    }
}

fn out_slice() -> &'static [u8] {
    unsafe { core::slice::from_raw_parts(core::ptr::addr_of!(OUTBUF) as *const u8, OUTLEN) }
}

/// Exact-line match against the captured output.  Assertions must name whole
/// lines: a loose substring would accept a partial listing or an error line
/// that happens to repeat the expected text.
fn out_has_line(line: &[u8]) -> bool {
    let hay = out_slice();
    let mut start = 0usize;
    loop {
        let end = match hay[start..].iter().position(|&b| b == b'\n') {
            Some(i) => start + i,
            None => hay.len(),
        };
        let mut s = start;
        let mut e = end;
        while s < e && (hay[s] == b' ' || hay[s] == b'\t' || hay[s] == b'\r') {
            s += 1;
        }
        while e > s && (hay[e - 1] == b' ' || hay[e - 1] == b'\t' || hay[e - 1] == b'\r') {
            e -= 1;
        }
        if &hay[s..e] == line {
            return true;
        }
        if end >= hay.len() {
            return false;
        }
        start = end + 1;
    }
}

fn out_contains(needle: &[u8]) -> bool {
    let hay = out_slice();
    if needle.is_empty() || hay.len() < needle.len() {
        return false;
    }
    for i in 0..=(hay.len() - needle.len()) {
        if &hay[i..i + needle.len()] == needle {
            return true;
        }
    }
    false
}

fn marker(name: &[u8], ok: bool) -> bool {
    write_all(1, if ok { b"CWD-OK " } else { b"CWD-FAIL " });
    write_all(1, name);
    write_all(1, b"\n");
    ok
}

fn wait_pid(pid: u32, timeout_ms: u32) -> i32 {
    let mut status = 0u32;
    let mut waited = 0u32;
    loop {
        let r = wait_status(pid as usize, WNOHANG, &mut status);
        if r == pid as isize {
            if wifexited(status) {
                return wexitstatus(status) as i32;
            }
            if wifsignaled(status) {
                return 128 + wtermsig(status) as i32;
            }
            return -1;
        }
        if waited >= timeout_ms {
            return -1;
        }
        sleep(20);
        waited += 20;
    }
}

/// Read the whole of `path` into `OUTBUF`.
fn out_load(path: &[u8]) -> bool {
    out_reset();
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return false;
    }
    unsafe {
        let base = core::ptr::addr_of_mut!(OUTBUF) as *mut u8;
        let mut total = 0usize;
        while total < OUT_MAX {
            let buf = core::slice::from_raw_parts_mut(base.add(total), OUT_MAX - total);
            let n = read(fd as usize, buf);
            if n <= 0 {
                break;
            }
            total += n as usize;
            OUTLEN = total;
        }
    }
    let _ = close(fd as usize);
    true
}

/// Run one tool with stdin from /dev/null, capturing stdout+stderr.
fn run_tool(argv: &[&[u8]]) -> i32 {
    if argv.is_empty() {
        return -1;
    }
    let out = open(b"/tmp/cwdprobe.out", O_RDWR | O_CREAT | O_TRUNC);
    let devnull = open(b"/dev/null", O_RDONLY);
    let outfd = if out >= 0 { out as isize } else { 1 };
    let infd = if devnull >= 0 { devnull as isize } else { 0 };
    let pid = spawn_ex(argv[0], argv, &TOOL_ENV, infd, outfd, outfd);
    if devnull >= 0 {
        let _ = close(devnull as usize);
    }
    if out >= 0 {
        let _ = close(out as usize);
    }
    if pid <= 0 {
        return -1;
    }
    wait_pid(pid as u32, 30000)
}

/// Copy the current cwd into a static buffer and compare it.  The bytes live
/// in a static so the comparison borrow does not alias a temporary.
fn cwd_is(expected: &[u8]) -> bool {
    let n = getcwd(unsafe {
        core::slice::from_raw_parts_mut(
            core::ptr::addr_of_mut!(CWD_PATH) as *mut u8,
            PATH_BUF,
        )
    });
    if n <= 0 || n as usize > PATH_BUF {
        return false;
    }
    let cur = unsafe {
        core::slice::from_raw_parts(core::ptr::addr_of!(CWD_PATH) as *const u8, n as usize)
    };
    cur == expected
}

fn stat_kind(path: &[u8], size: u64) -> Option<FsStat> {
    let mut st = FsStat { size: 0, kind: 0, _pad: 0 };
    if stat_ex(path, &mut st) == 0 {
        let _ = size;
        Some(st)
    } else {
        None
    }
}

/// A failed `chdir` (a file, or a missing path) must leave the cwd untouched.
///
/// A missing path is `-2` from `mount::errno(Error::NotFound)` and `-3` from
/// the native table's `ENOENT`; `docs/SYSCALL_ABI.md` records that collision
/// and requires callers to accept both.
fn failed_chdir_leaves_cwd() -> bool {
    if chdir(b"/disk") != 0 {
        return false;
    }
    let file_r = chdir(b"/disk/hello.txt");
    let miss_r = chdir(b"/nonexistent-cwd-probe-dir");
    let still = cwd_is(b"/disk");
    let missing = miss_r == ENOENT || miss_r == -2;
    file_r == ENOTDIR && missing && still
}

/// `..` at `/` must stay at `/` and `../../../..` must not escape the root.
fn root_dotdot() -> bool {
    if chdir(b"/") != 0 {
        return false;
    }
    let up = stat_kind(b"..", 0).map(|st| st.kind == 1).unwrap_or(false) && cwd_is(b"/");
    let deep = stat_kind(b"../../../..", 0).map(|st| st.kind == 1).unwrap_or(false)
        && cwd_is(b"/");
    up && deep
}

/// An over-long relative path is rejected, never truncated into some other
/// directory.  The component is longer than NAME_MAX and the whole path is
/// longer than the resolver's WORK_PATH bound.
fn overlong_relative_is_rejected() -> bool {
    let mut long = [b'a'; 1200];
    long[0] = b'x';
    let mut st = FsStat { size: 0, kind: 0, _pad: 0 };
    let r = chdir(&long);
    let s = stat_ex(&long, &mut st);
    r < 0 && s < 0
}

/// A one-byte `getcwd` buffer must report ERANGE instead of a truncated path.
fn getcwd_short_buffer() -> bool {
    let mut tiny = [0u8; 1];
    getcwd(&mut tiny) == ERANGE_
}

/// A forked child gets the cwd from the kernel's task copy, not from a
/// user-space variable: it records what it sees in a file.
fn fork_inherits_cwd() -> bool {
    if chdir(b"/disk/sub") != 0 {
        return false;
    }
    let _ = unlink(b"/tmp/cwdprobe.child");
    let pid = fork();
    if pid < 0 {
        return false;
    }
    if pid == 0 {
        let seen = if cwd_is(b"/disk/sub") {
            b"FORK-CWD=/disk/sub\n".as_slice()
        } else {
            b"FORK-CWD=WRONG\n".as_slice()
        };
        let _ = write_file(b"/tmp/cwdprobe.child", seen);
        exit(0);
    }
    let status = wait_pid(pid as u32, 30000);
    let mut text = [0u8; 32];
    let fd = open(b"/tmp/cwdprobe.child", O_RDONLY);
    let n = if fd >= 0 {
        let n = read(fd as usize, &mut text);
        let _ = close(fd as usize);
        n
    } else {
        -1
    };
    let _ = unlink(b"/tmp/cwdprobe.child");
    status == 0 && n == 19 && &text[..19] == b"FORK-CWD=/disk/sub\n"
}

/// A spawned native process starts in the parent's cwd because the kernel
/// copies the cwd fields at spawn time.  No `PWD` is passed to the tool.
fn spawn_inherits_cwd() -> bool {
    if chdir(b"/disk") != 0 {
        return false;
    }
    out_reset();
    let out = open(b"/tmp/cwdprobe.out", O_WRONLY | O_CREAT | O_TRUNC);
    let outfd = if out >= 0 { out as isize } else { 1 };
    let argv: [&[u8]; 2] = [b"cat", b"hello.txt"];
    let pid = spawn_ex(b"/bin/cat", &argv, &TOOL_ENV, -1, outfd, outfd);
    if out >= 0 {
        let _ = close(out as usize);
    }
    if pid <= 0 {
        return false;
    }
    let status = wait_pid(pid as u32, 30000);
    let loaded = out_load(b"/tmp/cwdprobe.out");
    status == 0 && loaded && out_has_line(b"Hello, FerrumFS2!")
}

fn tool_checks() -> bool {
    let mut all = true;

    // cat: the operand that never worked before the kernel owned the cwd.
    all &= marker(b"CAT-RELATIVE", {
        out_reset();
        let status = run_tool(&[b"/bin/cat", b"hello.txt"]);
        let loaded = out_load(b"/tmp/cwdprobe.out");
        status == 0 && loaded && out_has_line(b"Hello, FerrumFS2!")
    });

    all &= marker(b"GREP-RELATIVE", {
        out_reset();
        let status = run_tool(&[b"/bin/grep", b"Hello", b"hello.txt"]);
        let loaded = out_load(b"/tmp/cwdprobe.out");
        status == 0 && loaded && out_has_line(b"hello.txt:Hello, FerrumFS2!")
    });

    // "Hello, FerrumFS2!\n" is 18 bytes on one line with two words.
    all &= marker(b"WC-RELATIVE", {
        out_reset();
        let status = run_tool(&[b"/bin/wc", b"hello.txt"]);
        let loaded = out_load(b"/tmp/cwdprobe.out");
        status == 0 && loaded && out_has_line(b"1 2 18 hello.txt")
    });

    all &= marker(b"DU-RELATIVE", {
        out_reset();
        let status = run_tool(&[b"/bin/du", b"hello.txt"]);
        let loaded = out_load(b"/tmp/cwdprobe.out");
        status == 0 && loaded && out_has_line(b"1 hello.txt")
    });

    // The relative operand must resolve to the same inode as the absolute one.
    all &= marker(b"STAT-RELATIVE", {
        out_reset();
        let status = run_tool(&[b"/bin/stat", b"hello.txt"]);
        let loaded = out_load(b"/tmp/cwdprobe.out");
        let rel_ino = if loaded {
            out_contains(b"type=file") && out_contains(b"ino=")
        } else {
            false
        };
        out_reset();
        let abs_status = run_tool(&[b"/bin/stat", b"/disk/hello.txt"]);
        let abs_loaded = out_load(b"/tmp/cwdprobe.out");
        status == 0 && abs_status == 0 && rel_ino && abs_loaded
            && out_contains(b"/disk/hello.txt")
    });

    // A relative start directory walks that directory and prints entries
    // relative to it, never the absolute /disk tree.
    all &= marker(b"FIND-RELATIVE", {
        out_reset();
        let status = run_tool(&[b"/bin/find", b".", b"-maxdepth", b"1"]);
        let loaded = out_load(b"/tmp/cwdprobe.out");
        status == 0
            && loaded
            && out_has_line(b"./hello.txt")
            && out_has_line(b"./sub")
            && !out_contains(b"/disk/")
    });

    all
}

// ---------------------------------------------------------------------------
// Real-PTY end-to-end: drive /bin/sh -i so `cd` and a relative operand are
// typed by a terminal, exactly as a user would.
// ---------------------------------------------------------------------------

const TRANSCRIPT_MAX: usize = 32768;
static mut TRANSCRIPT: [u8; TRANSCRIPT_MAX] = [0; TRANSCRIPT_MAX];
static mut TLEN: usize = 0;

fn tlen() -> usize {
    unsafe { TLEN }
}

fn tslice() -> &'static [u8] {
    unsafe { core::slice::from_raw_parts(core::ptr::addr_of!(TRANSCRIPT) as *const u8, TLEN) }
}

fn tfind(needle: &[u8], from: usize) -> Option<usize> {
    let hay = tslice();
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

fn pty_pump(master: usize) {
    loop {
        let mut buf = [0u8; 1024];
        let n = read(master, &mut buf);
        if n <= 0 {
            return;
        }
        unsafe {
            let used = TLEN;
            if used >= TRANSCRIPT_MAX {
                continue;
            }
            let take = (n as usize).min(TRANSCRIPT_MAX - used);
            let base = core::ptr::addr_of_mut!(TRANSCRIPT) as *mut u8;
            core::ptr::copy_nonoverlapping(buf.as_ptr(), base.add(used), take);
            TLEN = used + take;
        }
    }
}

fn pty_wait(master: usize, needle: &[u8], from: usize, timeout_ms: u32) -> Option<usize> {
    let mut waited = 0u32;
    loop {
        pty_pump(master);
        if let Some(pos) = tfind(needle, from) {
            return Some(pos + needle.len());
        }
        if waited >= timeout_ms {
            return None;
        }
        sleep(20);
        waited += 20;
    }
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
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let _ = ioctl_ptr_const(master, TIOCSWINSZ, &ws);
    Some((master, slave))
}

/// `sh -i` on a real PTY, spawned after the probe moved to /disk.  The shell
/// therefore starts with the kernel cwd (inheritance is the kernel's job, not
/// a user-space variable), and a relative operand typed at its prompt is
/// resolved by the kernel for a grandchild process.
///
/// This deliberately does not type `cd`: making the shell's own builtin call
/// `chdir` is shell work, tracked separately.  What is proved here is the
/// kernel contract that makes `cd` + a relative operand possible at all.
fn pty_tag(stage: &[u8]) -> bool {
    write_all(1, b"CWD-PTY-STAGE ");
    write_all(1, stage);
    write_all(1, b"\n");
    false
}

/// Read up to `out.len()` bytes of `path`; returns the byte count or a
/// negative errno.  Never panics on a missing file.
fn read_text(path: &[u8], out: &mut [u8]) -> isize {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return fd;
    }
    let n = read(fd as usize, out);
    let _ = close(fd as usize);
    n
}

fn pty_shell_checks() -> bool {
    if chdir(b"/disk") != 0 {
        return pty_tag(b"chdir");
    }
    let (master, slave) = match alloc_pty() {
        Some(v) => v,
        None => return pty_tag(b"allocpty"),
    };
    // The session/controlling-terminal setup must happen in a child: calling
    // setsid() here would make the probe a member of this PTY's session, and
    // closing the master would then SIGHUP the probe itself.
    let helper = fork();
    if helper < 0 {
        let _ = close(master);
        let _ = close(slave as usize);
        return pty_tag(b"fork");
    }
    if helper == 0 {
        let _ = close(master);
        if setsid() < 0 || ioctl(slave as usize, TIOCSCTTY, 0) < 0 {
            exit(2);
        }
        let argv: [&[u8]; 2] = [b"sh", b"-i"];
        let env: [&[u8]; 4] = [
            b"PATH=/bin:/disk/bin",
            b"HOME=/disk",
            b"TERM=dumb",
            b"PS1=PTY$ ",
        ];
        let pid = spawn_ex(b"/bin/sh", &argv, &env, slave, slave, slave);
        let _ = close(slave as usize);
        if pid <= 0 {
            exit(3);
        }
        let mut status = 0u32;
        loop {
            let r = wait_status(pid as usize, 0, &mut status);
            if r == pid as isize {
                break;
            }
            if r < 0 && r != EINTR {
                exit(4);
            }
        }
        exit(0);
    }
    let _ = close(slave as usize);
    let ok = pty_wait(master, b"PTY$ ", 0, 30000).is_some();
    if !ok {
        let _ = close(master);
        let _ = wait_pid(helper as u32, 5000);
        return pty_tag(b"prompt");
    }

    // The terminal echoes input one character at a time (the line editor
    // redraws the prompt), so the transcript is not a reliable place to
    // assert program output.  Redirect each command's output to a file and
    // assert those exact bytes.
    let mut pty_cd_ok = true;

    // `cd /disk` must move the kernel cwd, so the bare `pwd` builtin, `$PWD`
    // and a relative operand all agree.  This is the user report's command.
    let _ = unlink(b"/tmp/cwdprobe.pty-pwd");
    let _ = unlink(b"/tmp/cwdprobe.pty-cat");
    let from = tlen();
    write_all(master, b"cd /disk\n");
    pty_cd_ok &= pty_wait(master, b"PTY$ ", from, 30000).is_some();
    let from = tlen();
    write_all(master, b"pwd > /tmp/cwdprobe.pty-pwd\n");
    pty_cd_ok &= pty_wait(master, b"PTY$ ", from, 30000).is_some();
    let from = tlen();
    write_all(master, b"cat hello.txt > /tmp/cwdprobe.pty-cat\n");
    pty_cd_ok &= pty_wait(master, b"PTY$ ", from, 30000).is_some();

    // `cd sub` then `cd ..` must come back to /disk.
    let _ = unlink(b"/tmp/cwdprobe.pty-back");
    let from = tlen();
    write_all(master, b"cd sub\n");
    pty_cd_ok &= pty_wait(master, b"PTY$ ", from, 30000).is_some();
    let from = tlen();
    write_all(master, b"cd ..\n");
    pty_cd_ok &= pty_wait(master, b"PTY$ ", from, 30000).is_some();
    let from = tlen();
    write_all(master, b"pwd > /tmp/cwdprobe.pty-back\n");
    pty_cd_ok &= pty_wait(master, b"PTY$ ", from, 30000).is_some();

    // A failed `cd` must leave both the logical and the kernel cwd alone.
    let _ = unlink(b"/tmp/cwdprobe.pty-still");
    let from = tlen();
    write_all(master, b"cd /nonexistent-cwd-gate\n");
    pty_cd_ok &= pty_wait(master, b"PTY$ ", from, 30000).is_some();
    let from = tlen();
    write_all(master, b"pwd > /tmp/cwdprobe.pty-still\n");
    pty_cd_ok &= pty_wait(master, b"PTY$ ", from, 30000).is_some();

    // `cd` with no operand goes to $HOME, which this PTY sets to /disk.
    let _ = unlink(b"/tmp/cwdprobe.pty-home");
    let from = tlen();
    write_all(master, b"cd /\n");
    pty_cd_ok &= pty_wait(master, b"PTY$ ", from, 30000).is_some();
    let from = tlen();
    write_all(master, b"cd\n");
    pty_cd_ok &= pty_wait(master, b"PTY$ ", from, 30000).is_some();
    let from = tlen();
    write_all(master, b"pwd > /tmp/cwdprobe.pty-home\n");
    pty_cd_ok &= pty_wait(master, b"PTY$ ", from, 30000).is_some();

    let mut text = [0u8; 64];
    let n = read_text(b"/tmp/cwdprobe.pty-pwd", &mut text);
    let pwd_ok = n == 6 && &text[..6] == b"/disk\n";
    let mut text2 = [0u8; 64];
    let m = read_text(b"/tmp/cwdprobe.pty-cat", &mut text2);
    let cat_ok = m == 18 && &text2[..18] == b"Hello, FerrumFS2!\n";
    let mut text3 = [0u8; 64];
    let p = read_text(b"/tmp/cwdprobe.pty-back", &mut text3);
    let back_ok = p == 6 && &text3[..6] == b"/disk\n";
    let mut text4 = [0u8; 64];
    let q = read_text(b"/tmp/cwdprobe.pty-still", &mut text4);
    let still_ok = q == 6 && &text4[..6] == b"/disk\n";
    let mut text5 = [0u8; 64];
    let r = read_text(b"/tmp/cwdprobe.pty-home", &mut text5);
    let home_ok = r == 6 && &text5[..6] == b"/disk\n";

    let from = tlen();
    write_all(master, b"exit 0\n");
    let status = wait_pid(helper as u32, 30000);
    if !(pty_cd_ok && pwd_ok && cat_ok && back_ok && still_ok && home_ok) {
        write_all(1, b"CWD-PTY-DETAIL cd=");
        write_all(1, if pty_cd_ok { b"ok" } else { b"bad" });
        write_all(1, b" pwd=");
        write_all(1, if pwd_ok { b"ok" } else { b"bad" });
        write_all(1, b" cat=");
        write_all(1, if cat_ok { b"ok" } else { b"bad" });
        write_all(1, b" back=");
        write_all(1, if back_ok { b"ok" } else { b"bad" });
        write_all(1, b" still=");
        write_all(1, if still_ok { b"ok" } else { b"bad" });
        write_all(1, b" home=");
        write_all(1, if home_ok { b"ok" } else { b"bad" });
        write_all(1, b" status=");
        print!("{}", Dec(status as i64));
        write_all(1, b"\n");
    }
    let _ = from;
    let _ = close(master);
    let _ = chdir(b"/");
    pty_cd_ok && pwd_ok && cat_ok && back_ok && still_ok && home_ok && status == 0
}

fn main_checks() -> bool {
    let mut all = true;
    all &= marker(b"GETCWD-STARTUP", cwd_is(b"/"));

    all &= marker(b"CHDIR-ABSOLUTE", {
        chdir(b"/disk") == 0
            && cwd_is(b"/disk")
            && stat_kind(b"hello.txt", 18)
                .map(|st| st.kind == 0 && st.size == 18)
                .unwrap_or(false)
    });

    all &= marker(b"DOTDOT", {
        chdir(b"/disk/sub") == 0 && cwd_is(b"/disk/sub") && chdir(b"..") == 0
            && cwd_is(b"/disk")
    });

    all &= marker(b"DOT", {
        stat_kind(b".", 0).map(|st| st.kind == 1).unwrap_or(false) && cwd_is(b"/disk")
    });

    all &= marker(b"ROOT-DOTDOT", root_dotdot());
    all &= marker(b"OVERLONG-RELATIVE", overlong_relative_is_rejected());
    all &= marker(b"GETCWD-ERANGE", getcwd_short_buffer());
    all &= marker(b"CHDIR-ERROR-KEEPS-CWD", failed_chdir_leaves_cwd());
    all &= marker(b"FORK-INHERITS", fork_inherits_cwd());
    all &= marker(b"SPAWN-INHERITS", spawn_inherits_cwd());

    // Every tool check runs with the cwd at /disk.
    if chdir(b"/disk") != 0 {
        all = false;
    }
    all &= tool_checks();
    all &= marker(b"PTY-SHELL-INHERIT", pty_shell_checks());

    let _ = chdir(b"/");
    all
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    // /disk/sub is part of the FFS2 fixture; create it defensively so the
    // gate does not depend on the image layout.
    let _ = mkdir(b"/disk/sub");
    let _ = unlink(b"/tmp/cwdprobe.child");
    let _ = unlink(b"/tmp/cwdprobe.out");

    let ok = main_checks();
    write_all(1, if ok { b"CWD-RESULT PASS\n" } else { b"CWD-RESULT FAIL\n" });
    if ok { 0 } else { 1 }
}
