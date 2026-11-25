// userprobe: deterministic native-userland regression probe.
//
// Test-only freestanding program.  It invokes the real /bin/cp, mv, rm,
// mkdir, rmdir, touch, find, which and less binaries through spawn_ex,
// inspects the resulting VFS files, and drives less through a real PTY
// (including a piped-stdin session whose keys come from /dev/tty).
//
// Every check prints USERLAND-OK / USERLAND-FAIL; the summary is
// USERLAND-RESULT PASS/FAIL.
#![no_std]
#![no_main]

include!("../userlib.rs");

const OUTPKG_MAX: usize = 16384;
const TRANSCRIPT_MAX: usize = 131072;
const PAGE_MAX: usize = 4096;

static mut OUTBUF: [u8; OUTPKG_MAX] = [0; OUTPKG_MAX];
static mut OUTLEN: usize = 0;
static mut TRANSCRIPT: [u8; TRANSCRIPT_MAX] = [0; TRANSCRIPT_MAX];
static mut TLEN: usize = 0;
static mut PAGEBUF: [u8; PAGE_MAX] = [0; PAGE_MAX];

const TOOL_ENV: [&[u8]; 4] = [
    b"PATH=/bin:/disk/bin",
    b"HOME=/tmp",
    b"TERM=dumb",
    b"TZ=UTC",
];

fn tlen() -> usize {
    unsafe { TLEN }
}

fn tappend(data: &[u8]) {
    unsafe {
        let n = TLEN;
        if n >= TRANSCRIPT_MAX {
            return;
        }
        let room = TRANSCRIPT_MAX - n;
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
    link_iter(hay, needle, from)
}

fn link_iter(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i + needle.len() <= hay.len() {
        if &hay[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn marker(name: &[u8], ok: bool) -> bool {
    write_all(1, if ok { b"USERLAND-OK " } else { b"USERLAND-FAIL " });
    write_all(1, name);
    write_all(1, b"\n");
    ok
}

fn wait_pid(pid: u32, master: Option<usize>, timeout_ms: u32) -> i32 {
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
        if let Some(m) = master {
            pump(m);
        }
        if waited >= timeout_ms {
            return -1;
        }
        sleep(20);
        waited += 20;
    }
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

fn contains_from(from: usize, needle: &[u8]) -> bool {
    find_from(tslice(), needle, from).is_some()
}

fn send_bytes(master: usize, s: &[u8]) {
    write_all(master, s);
}

/// Run one tool with stdin from /dev/null and stdout/stderr appended to
/// /tmp/userprobe.out (truncated first).  Returns its exit code, or -1 on
/// spawn/timeout failure.
fn run_tool(argv: &[&[u8]]) -> i32 {
    if argv.is_empty() {
        return -1;
    }
    let out = open(b"/tmp/userprobe.out", O_RDWR | O_CREAT | O_TRUNC);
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
    wait_pid(pid as u32, None, 30000)
}

fn output_has(needle: &[u8]) -> bool {
    unsafe {
        let hay = core::slice::from_raw_parts(core::ptr::addr_of!(OUTBUF) as *const u8, OUTLEN);
        find_from(hay, needle, 0).is_some()
    }
}

fn output_reset_and_load() -> usize {
    unsafe {
        OUTLEN = 0;
        let fd = open(b"/tmp/userprobe.out", O_RDONLY);
        if fd < 0 {
            return 0;
        }
        let base = core::ptr::addr_of_mut!(OUTBUF) as *mut u8;
        let mut total = 0usize;
        loop {
            let buf = core::slice::from_raw_parts_mut(base.add(total), OUTPKG_MAX - total);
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
        OUTLEN = total;
        total
    }
}

fn file_eq(path: &[u8], expected: &[u8]) -> bool {
    let fd = open(path, O_RDONLY | O_NOFOLLOW);
    if fd < 0 {
        return false;
    }
    let mut buf = [0u8; 8192];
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

fn exists(path: &[u8]) -> bool {
    let mut st = FsStat { size: 0, kind: 0, _pad: 0 };
    stat_ex(path, &mut st) == 0
}

fn is_dir(path: &[u8]) -> bool {
    let mut st = FsStat { size: 0, kind: 0, _pad: 0 };
    stat_ex(path, &mut st) == 0 && st.kind == 1
}

fn write_text(path: &[u8], text: &[u8]) -> bool {
    write_file(path, text) >= 0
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

fn termios_same(a: &Termios, b: &Termios) -> bool {
    a.iflag == b.iflag
        && a.oflag == b.oflag
        && a.cflag == b.cflag
        && a.lflag == b.lflag
        && a.line == b.line
        && a.cc == b.cc
}

fn make_page_file(path: &[u8], lines: usize) -> bool {
    unsafe {
        let b = core::slice::from_raw_parts_mut(
            core::ptr::addr_of_mut!(PAGEBUF) as *mut u8,
            PAGE_MAX,
        );
        let mut n = 0usize;
        let mut i = 1usize;
        while i <= lines && n + 16 < PAGE_MAX {
            b[n] = b'p';
            b[n + 1] = b'a';
            b[n + 2] = b'g';
            b[n + 3] = b'e';
            n += 4;
            b[n] = b'0' + ((i / 10) % 10) as u8;
            n += 1;
            b[n] = b'0' + (i % 10) as u8;
            n += 1;
            b[n] = b'\n';
            n += 1;
            i += 1;
        }
        let data = core::slice::from_raw_parts(core::ptr::addr_of!(PAGEBUF) as *const u8, n);
        write_file(path, data) >= 0
    }
}

fn less_file_test() -> bool {
    let ok_file = make_page_file(b"/tmp/ut/page.txt", 60);
    let (master, slave) = match alloc_pty() {
        Some(v) => v,
        None => return false,
    };
    let mut initial = Termios::zeroed();
    if ioctl_ptr(master, TCGETS, &mut initial) < 0 {
        let _ = close(master);
        let _ = close(slave as usize);
        return false;
    }
    let argv: [&[u8]; 2] = [b"/bin/less", b"/tmp/ut/page.txt"];
    let pid = spawn_ex(
        b"/bin/less",
        &argv,
        &TOOL_ENV,
        slave,
        slave,
        slave,
    );
    let _ = close(slave as usize);
    if pid <= 0 {
        let _ = close(master);
        return false;
    }
    let from = tlen();
    let prompt = wait_needle(master, from, b"--More--", 20000).is_some();
    let first_seen = contains_from(from, b"page01");
    let later_hidden = !contains_from(from, b"page40");
    send_bytes(master, b" ");
    let page2 = wait_needle(master, from, b"page40", 20000).is_some();
    send_bytes(master, b"q");
    let status = wait_pid(pid as u32, Some(master), 20000);
    let mut after = Termios::zeroed();
    let restored = ioctl_ptr(master, TCGETS, &mut after) == 0 && termios_same(&initial, &after);
    let _ = close(master);
    write_all(1, b"USERLAND-DETAIL LESS-FILE");
    for (label, v) in [
        (b"file".as_slice(), ok_file),
        (b"prompt".as_slice(), prompt),
        (b"first".as_slice(), first_seen),
        (b"hidden".as_slice(), later_hidden),
        (b"page2".as_slice(), page2),
        (b"restored".as_slice(), restored),
    ] {
        write_all(1, b" ");
        write_all(1, label);
        write_all(1, if v { b"=1" } else { b"=0" });
    }
    write_all(1, b" status=");
    let mut nb = [0u8; 12];
    let mut n = 0usize;
    let mut x = if status < 0 { 0usize } else { status as usize };
    if x == 0 {
        nb[0] = b'0';
        n = 1;
    }
    let mut tmp = [0u8; 12];
    let mut ti = tmp.len();
    while x > 0 {
        ti -= 1;
        tmp[ti] = b'0' + (x % 10) as u8;
        x /= 10;
    }
    if status < 0 {
        nb[0] = b'-';
        n = 1;
    }
    nb[n..n + (tmp.len() - ti)].copy_from_slice(&tmp[ti..]);
    write_all(1, &nb[..n + (tmp.len() - ti)]);
    write_all(1, b" ilflag=");
    let mut lb = [0u8; 12];
    let mut li = lb.len();
    let mut lv = initial.lflag as usize;
    if lv == 0 {
        li -= 1;
        lb[li] = b'0';
    }
    while lv > 0 {
        li -= 1;
        lb[li] = b'0' + (lv % 10) as u8;
        lv /= 10;
    }
    write_all(1, &lb[li..]);
    write_all(1, b" alflag=");
    let mut ai = lb.len();
    let mut av = after.lflag as usize;
    if av == 0 {
        ai -= 1;
        lb[ai] = b'0';
    }
    while av > 0 {
        ai -= 1;
        lb[ai] = b'0' + (av % 10) as u8;
        av /= 10;
    }
    write_all(1, &lb[ai..]);
    write_all(1, b"\n");
    ok_file && prompt && first_seen && later_hidden && page2 && status == 0 && restored
}

fn less_stdin_test() -> bool {
    let ok_file = make_page_file(b"/tmp/ut/page2.txt", 60);
    let (master, slave) = match alloc_pty() {
        Some(v) => v,
        None => return false,
    };
    // Make this PTY the probe session's controlling terminal so the child can
    // open /dev/tty for keys while its stdin is the pipe.
    if ioctl(slave as usize, TIOCSCTTY, 0) < 0 {
        let _ = close(master);
        let _ = close(slave as usize);
        return false;
    }
    let mut initial = Termios::zeroed();
    if ioctl_ptr(master, TCGETS, &mut initial) < 0 {
        let _ = close(master);
        let _ = close(slave as usize);
        return false;
    }
    let mut pfds = [0i32; 2];
    if pipe(&mut pfds) < 0 {
        let _ = close(master);
        let _ = close(slave as usize);
        return false;
    }
    // Read the page data back from FerrumFS.
    let mut content = [0u8; PAGE_MAX];
    let mut clen = 0usize;
    let pfd = open(b"/tmp/ut/page2.txt", O_RDONLY);
    if pfd >= 0 {
        let n = read(pfd as usize, &mut content);
        if n > 0 {
            clen = n as usize;
        }
        let _ = close(pfd as usize);
    }
    if clen > 0 {
        write_all(pfds[1] as usize, &content[..clen]);
    }
    let _ = close(pfds[1] as usize);
    let argv: [&[u8]; 1] = [b"/bin/less"];
    let pid = spawn_ex(
        b"/bin/less",
        &argv,
        &TOOL_ENV,
        pfds[0] as isize,
        slave,
        slave,
    );
    let _ = close(pfds[0] as usize);
    let _ = close(slave as usize);
    if pid <= 0 {
        let _ = close(master);
        return false;
    }
    let from = tlen();
    let prompt = wait_needle(master, from, b"--More--", 20000).is_some();
    send_bytes(master, b" ");
    let page2 = wait_needle(master, from, b"page40", 20000).is_some();
    send_bytes(master, b"q");
    let status = wait_pid(pid as u32, Some(master), 20000);
    let mut after = Termios::zeroed();
    let restored = ioctl_ptr(master, TCGETS, &mut after) == 0 && termios_same(&initial, &after);
    let _ = close(master);
    ok_file && prompt && page2 && status == 0 && restored
}

fn all_tool_checks() -> bool {
    let mut all = true;
    // Idempotent when the probe is run twice in one boot.
    let _ = run_tool(&[b"/bin/rm", b"-rf", b"/tmp/ut"]);

    // mkdir/rmdir/touch and setup.
    all &= marker(b"MKDIR", run_tool(&[b"/bin/mkdir", b"/tmp/ut"]) == 0 && is_dir(b"/tmp/ut"));
    all &= marker(
        b"MKDIR-EXISTS",
        run_tool(&[b"/bin/mkdir", b"/tmp/ut"]) != 0,
    );
    all &= marker(
        b"MKDIR-P",
        run_tool(&[b"/bin/mkdir", b"-p", b"/tmp/ut/a/b/c"]) == 0
            && is_dir(b"/tmp/ut/a")
            && is_dir(b"/tmp/ut/a/b/c"),
    );
    all &= marker(
        b"MKDIR-PARENT-MISSING",
        run_tool(&[b"/bin/mkdir", b"/tmp/ut/no/parents/x"]) != 0,
    );
    all &= marker(
        b"TOUCH-CREATE",
        run_tool(&[b"/bin/touch", b"/tmp/ut/src.txt"]) == 0 && exists(b"/tmp/ut/src.txt"),
    );
    all &= write_text(b"/tmp/ut/src.txt", b"alpha\nbeta\n");
    all &= marker(
        b"TOUCH-PRESERVE",
        run_tool(&[b"/bin/touch", b"/tmp/ut/src.txt"]) == 0
            && file_eq(b"/tmp/ut/src.txt", b"alpha\nbeta\n"),
    );

    // cp: file, directory target, recursive, no symlink following.
    all &= marker(
        b"CP-FILE",
        run_tool(&[b"/bin/cp", b"/tmp/ut/src.txt", b"/tmp/ut/copy.txt"]) == 0
            && file_eq(b"/tmp/ut/copy.txt", b"alpha\nbeta\n"),
    );
    all &= marker(
        b"CP-DIR-DEST",
        run_tool(&[b"/bin/cp", b"/tmp/ut/src.txt", b"/tmp/ut/a"]) == 0
            && file_eq(b"/tmp/ut/a/src.txt", b"alpha\nbeta\n"),
    );
    all &= marker(
        b"CP-DIR-NO-R",
        run_tool(&[b"/bin/cp", b"/tmp/ut/a", b"/tmp/ut/dircopy"]) != 0,
    );
    all &= marker(
        b"CP-RECURSIVE",
        run_tool(&[b"/bin/cp", b"-r", b"/tmp/ut/a", b"/tmp/ut/acopy"]) == 0
            && is_dir(b"/tmp/ut/acopy/b/c")
            && file_eq(b"/tmp/ut/acopy/src.txt", b"alpha\nbeta\n"),
    );
    all &= symlink(b"/tmp/ut/src.txt", b"/tmp/ut/link") == 0;
    all &= marker(
        b"CP-NO-SYMLINK",
        run_tool(&[b"/bin/cp", b"/tmp/ut/link", b"/tmp/ut/linkcopy"]) != 0
            && !exists(b"/tmp/ut/linkcopy"),
    );
    all &= marker(
        b"CP-INTO-SELF",
        run_tool(&[b"/bin/cp", b"-r", b"/tmp/ut/a", b"/tmp/ut/a/inside"]) != 0
            && !exists(b"/tmp/ut/a/inside"),
    );

    // mv: same-directory rename and cross-directory fallback.
    all &= marker(
        b"MV-RENAME",
        run_tool(&[b"/bin/mv", b"/tmp/ut/copy.txt", b"/tmp/ut/moved.txt"]) == 0
            && file_eq(b"/tmp/ut/moved.txt", b"alpha\nbeta\n")
            && !exists(b"/tmp/ut/copy.txt"),
    );
    all &= marker(
        b"MV-CROSS-DIR",
        run_tool(&[b"/bin/mv", b"/tmp/ut/moved.txt", b"/tmp/ut/a"]) == 0
            && file_eq(b"/tmp/ut/a/moved.txt", b"alpha\nbeta\n")
            && !exists(b"/tmp/ut/moved.txt"),
    );

    // find: bounded walk, name glob, type filter, depth.
    output_reset_and_load();
    let find_status = run_tool(&[
        b"/bin/find",
        b"/tmp/ut",
        b"-name",
        b"*.txt",
        b"-type",
        b"f",
    ]);
    output_reset_and_load();
    let found_src = output_has(b"/tmp/ut/src.txt");
    let found_nested = output_has(b"/tmp/ut/a/moved.txt") && output_has(b"/tmp/ut/acopy/src.txt");
    all &= marker(b"FIND-NAME", find_status == 0 && found_src && found_nested);
    output_reset_and_load();
    let depth_status = run_tool(&[
        b"/bin/find",
        b"/tmp/ut",
        b"-maxdepth",
        b"1",
        b"-type",
        b"d",
    ]);
    output_reset_and_load();
    all &= marker(
        b"FIND-DEPTH",
        depth_status == 0
            && output_has(b"/tmp/ut")
            && output_has(b"/tmp/ut/a")
            && !output_has(b"/tmp/ut/a/b"),
    );

    // which: PATH lookup and failure status.
    output_reset_and_load();
    let which_ok = run_tool(&[b"/bin/which", b"ls"]);
    output_reset_and_load();
    all &= marker(b"WHICH", which_ok == 0 && output_has(b"/bin/ls"));
    all &= marker(
        b"WHICH-MISSING",
        run_tool(&[b"/bin/which", b"definitely-not-a-command"]) == 1,
    );

    // rmdir, rm flags and symlink-safe deletion.
    all &= marker(
        b"RMDIR-NONEMPTY",
        run_tool(&[b"/bin/rmdir", b"/tmp/ut/a"]) != 0,
    );
    all &= marker(
        b"RM-DIR-NEEDS-R",
        run_tool(&[b"/bin/rm", b"/tmp/ut/a"]) != 0 && is_dir(b"/tmp/ut/a"),
    );
    all &= marker(
        b"RM-RECURSIVE",
        run_tool(&[b"/bin/rm", b"-r", b"/tmp/ut/a"]) == 0 && !exists(b"/tmp/ut/a"),
    );
    all &= marker(
        b"RM-FILE",
        run_tool(&[b"/bin/rm", b"/tmp/ut/src.txt"]) == 0 && !exists(b"/tmp/ut/src.txt"),
    );
    all &= marker(
        b"RM-MISSING",
        run_tool(&[b"/bin/rm", b"/tmp/ut/never-there"]) == 1,
    );
    all &= marker(
        b"RM-FORCE-MISSING",
        run_tool(&[b"/bin/rm", b"-f", b"/tmp/ut/never-there"]) == 0,
    );
    let _ = write_text(b"/tmp/ut/keep.txt", b"keep\n");
    all &= marker(
        b"RM-SYMLINK",
        run_tool(&[b"/bin/rm", b"/tmp/ut/link"]) == 0
            && exists(b"/tmp/ut/keep.txt")
            && file_eq(b"/tmp/ut/keep.txt", b"keep\n"),
    );
    all &= marker(
        b"RMDIR",
        run_tool(&[b"/bin/mkdir", b"/tmp/ut/empty"]) == 0
            && run_tool(&[b"/bin/rmdir", b"/tmp/ut/empty"]) == 0
            && !exists(b"/tmp/ut/empty"),
    );
    all &= marker(
        b"RMDIR-MISSING",
        run_tool(&[b"/bin/rmdir", b"/tmp/ut/empty"]) == 1,
    );
    all &= marker(
        b"LESS-ERROR",
        run_tool(&[b"/bin/less", b"/tmp/ut/does-not-exist"]) == 1,
    );
    all
}

fn cleanup() {
    let _ = run_tool(&[b"/bin/rm", b"-rf", b"/tmp/ut/acopy"]);
    let _ = run_tool(&[b"/bin/rm", b"-rf", b"/tmp/ut/keepdir"]);
    let _ = run_tool(&[b"/bin/rm", b"-f", b"/tmp/ut/keep.txt"]);
    let _ = run_tool(&[b"/bin/rm", b"-f", b"/tmp/ut/link"]);
    let _ = run_tool(&[b"/bin/rm", b"-rf", b"/tmp/ut"]);
    let _ = unlink(b"/tmp/userprobe.out");
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let _ = signal(SIGHUP, SIG_IGN);
    let mut all = true;
    all &= marker(b"SETSID", setsid() == getpid());
    all &= all_tool_checks();
    all &= marker(b"LESS-FILE", less_file_test());
    all &= marker(b"LESS-STDIN", less_stdin_test());
    cleanup();
    if all {
        write_all(1, b"USERLAND-RESULT PASS\n");
        0
    } else {
        write_all(1, b"USERLAND-RESULT FAIL\n");
        1
    }
}
