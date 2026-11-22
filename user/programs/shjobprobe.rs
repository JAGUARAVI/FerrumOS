// shjobprobe: drive the native `/bin/sh -i` through a real PTY and exercise
// job control (A55 native terminal ABI).
//
// The probe is a non-session-leader child of the kernel shell, so it can call
// setsid() itself.  It allocates /dev/ptmx with O_NOCTTY (deliberately not
// acquiring a controlling terminal), spawns `sh -i` with the slave on
// 0/1/2 and lets the shell call setsid()+TIOCSCTTY().  The master side is
// then driven exactly like a terminal emulator: write command lines, read the
// echo/prompt, send Ctrl-Z/Ctrl-C bytes and observe `jobs`/`fg`/`bg`/`kill`.
#![no_std]
#![no_main]

include!("../userlib.rs");

const OUT_MAX: usize = 131072;
static mut TRANSCRIPT: [u8; OUT_MAX] = [0; OUT_MAX];
static mut TLEN: usize = 0;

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
    unsafe {
        core::slice::from_raw_parts(core::ptr::addr_of!(TRANSCRIPT) as *const u8, TLEN)
    }
}

fn find_from(hay: &[u8], needle: &[u8], from: usize) -> bool {
    if needle.is_empty() || from >= hay.len() || hay.len() - from < needle.len() {
        return false;
    }
    for i in from..=hay.len() - needle.len() {
        if &hay[i..i + needle.len()] == needle {
            return true;
        }
    }
    false
}

fn contains_from(from: usize, needle: &[u8]) -> bool {
    find_from(tslice(), needle, from)
}

fn count_prompts() -> usize {
    let hay = tslice();
    let needle = b"SHP> ";
    let mut n = 0;
    let mut i = 0;
    while i + needle.len() <= hay.len() {
        if &hay[i..i + needle.len()] == needle {
            n += 1;
            i += needle.len();
        } else {
            i += 1;
        }
    }
    n
}

fn pump(master: usize) {
    loop {
        let mut buf = [0u8; 512];
        let n = read(master, &mut buf);
        if n <= 0 {
            break;
        }
        let n = n as usize;
        write_all(1, &buf[..n]);
        tappend(&buf[..n]);
    }
}

/// True when the transcript currently ends at a prompt printed after a
/// completed command.  The line editor also redraws `SHP> ` mid-line after a
/// carriage return for every keystroke; those are *not* command completion.
/// A completion prompt is preceded by the newline from the submitted line or
/// from the command output.
fn at_command_prompt() -> bool {
    let hay = tslice();
    let p = b"SHP> ";
    if !hay.ends_with(p) {
        return false;
    }
    let start = hay.len() - p.len();
    // A foreground Ctrl-C is echoed by the canonical PTY line discipline as
    // `^C` without a trailing newline before the shell reprints its prompt.
    start == 0
        || hay[start - 1] == b'\n'
        || (start >= 2 && &hay[start - 2..start] == b"^C")
}

fn wait_prompt(master: usize, base: usize, timeout_ms: u32) -> bool {
    let mut waited = 0u32;
    loop {
        pump(master);
        if count_prompts() > base && at_command_prompt() {
            return true;
        }
        if waited >= timeout_ms {
            return false;
        }
        sleep(20);
        waited += 20;
    }
}

fn wait_contains(master: usize, from: usize, needle: &[u8], timeout_ms: u32) -> bool {
    let mut waited = 0u32;
    loop {
        pump(master);
        if contains_from(from, needle) {
            return true;
        }
        if waited >= timeout_ms {
            return false;
        }
        sleep(20);
        waited += 20;
    }
}

fn marker(name: &str, ok: bool) -> bool {
    if ok {
        write_all(1, b"SHJOB-OK ");
    } else {
        write_all(1, b"SHJOB-FAIL ");
    }
    write_all(1, name.as_bytes());
    write_all(1, b"\n");
    ok
}

fn send_bytes(master: usize, s: &[u8]) {
    write_all(master, s);
}

/// The shell's `$!` must be a live pid, not 0/empty.
fn bgpid_ok(from: usize) -> bool {
    let hay = tslice();
    let key = b"bgpid=";
    let mut i = from;
    while i + key.len() < hay.len() {
        if &hay[i..i + key.len()] == key {
            let c = hay[i + key.len()];
            if c.is_ascii_digit() && c != b'0' {
                return true;
            }
        }
        i += 1;
    }
    false
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    // Become a session leader so /dev/ptmx allocation is in a known state.
    // O_NOCTTY on both sides keeps the probe from owning the PTY: the shell
    // will do that itself.  A failure is reported but not fatal (the shell
    // only requires that *it* can call setsid).
    let sid = setsid();
    let sid_ok = sid == getpid();
    let master = open(b"/dev/ptmx", O_RDWR | O_NOCTTY | O_NONBLOCK);
    if master < 0 {
        write_all(1, b"SHJOB-FAIL PTMX-OPEN\nSHJOB-RESULT FAIL\n");
        return 1;
    }
    let master = master as usize;
    let unlock = 0u32;
    if ioctl_ptr_const(master, TIOCSPTLCK, &unlock) < 0 {
        write_all(1, b"SHJOB-FAIL PTMX-UNLOCK\nSHJOB-RESULT FAIL\n");
        return 1;
    }
    let mut ptn = 0u32;
    if ioctl_ptr(master, TIOCGPTN, &mut ptn) < 0 {
        write_all(1, b"SHJOB-FAIL PTMX-NUM\nSHJOB-RESULT FAIL\n");
        return 1;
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
        write_all(1, b"SHJOB-FAIL SLAVE-OPEN\nSHJOB-RESULT FAIL\n");
        return 1;
    }
    let ws = Winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let _ = ioctl_ptr_const(master, TIOCSWINSZ, &ws);

    let argv: [&[u8]; 2] = [b"sh", b"-i"];
    let envp: [&[u8]; 4] = [
        b"PATH=/bin:/disk/bin",
        b"HOME=/",
        b"PS1=SHP> ",
        b"TERM=dumb",
    ];
    let spawned = spawn_ex(
        b"/bin/sh",
        &argv,
        &envp,
        slave as isize,
        slave as isize,
        slave as isize,
    );
    let _ = close(slave as usize);
    if spawned <= 0 {
        write_all(1, b"SHJOB-FAIL SH-SPAWN\nSHJOB-RESULT FAIL\n");
        return 1;
    }
    let shpid = spawned as u32;

    let mut all = true;
    all &= marker("SETSID", sid_ok);

    if !wait_prompt(master, 0, 30000) {
        marker("PROMPT", false);
        marker("SUMMARY", false);
        write_all(1, b"SHJOB-RESULT FAIL\n");
        return 1;
    }
    all &= marker("PROMPT", true);

    // --- background job + jobs + $! --------------------------------------
    let mut from = tlen();
    let mut base = count_prompts();
    send_bytes(master, b"sleep 30 &\n");
    let ok = wait_prompt(master, base, 15000);
    all &= marker(
        "BG",
        ok && contains_from(from, b"[1]") && contains_from(from, b"sleep 30"),
    );

    from = tlen();
    base = count_prompts();
    send_bytes(master, b"echo bgpid=$!\n");
    let ok = wait_prompt(master, base, 15000);
    all &= marker("BGPID", ok && bgpid_ok(from));

    from = tlen();
    base = count_prompts();
    send_bytes(master, b"jobs\n");
    let ok = wait_prompt(master, base, 15000);
    all &= marker(
        "JOBS-RUNNING",
        ok && contains_from(from, b"Running") && contains_from(from, b"sleep 30"),
    );

    // --- fg %1, Ctrl-Z, stopped notification -----------------------------
    from = tlen();
    base = count_prompts();
    send_bytes(master, b"fg %1\n");
    let started = wait_contains(master, from, b"sleep 30", 10000);
    // The shell prints the job command after TIOCSPGRP, so Ctrl-Z now targets
    // the job's pgrp.  \x1a is VSUSP only because the PTY line discipline is
    // still ISIG|ICANON at this point.
    sleep(100);
    send_bytes(master, b"\x1a");
    let ok = wait_prompt(master, base, 15000);
    all &= marker("FG", started);
    all &= marker("STOPPED", ok && contains_from(from, b"Stopped"));

    // --- bg %1, continued job, jobs shows Running ------------------------
    from = tlen();
    base = count_prompts();
    send_bytes(master, b"bg %1\n");
    let ok = wait_prompt(master, base, 15000);
    all &= marker("BG-CONT", ok && contains_from(from, b"sleep 30"));

    from = tlen();
    base = count_prompts();
    send_bytes(master, b"jobs\n");
    let ok = wait_prompt(master, base, 15000);
    all &= marker("JOBS-BG", ok && contains_from(from, b"Running"));

    // --- kill %1, wait status 143, job disappears -------------------------
    // Keep kill/wait/echo on one line: a prompt between `kill` and `wait`
    // would let the shell's prompt-time reap remove the job before `wait %1`
    // can resolve it (the notification is intentionally asynchronous).
    from = tlen();
    base = count_prompts();
    send_bytes(master, b"kill %1; wait %1; echo wait=$?\n");
    let ok = wait_prompt(master, base, 20000);
    all &= marker("KILL", ok);
    all &= marker("WAIT-STATUS", ok && contains_from(from, b"wait=143"));

    from = tlen();
    base = count_prompts();
    send_bytes(master, b"jobs\n");
    let ok = wait_prompt(master, base, 15000);
    all &= marker(
        "JOBS-GONE",
        ok && !contains_from(from, b"Running") && !contains_from(from, b"sleep 30"),
    );

    // --- Ctrl-C on a foreground job -> SIGINT status 130 ------------------
    from = tlen();
    base = count_prompts();
    // The command echo contains the literal source, so print a marker whose
    // *output* differs from its source text (`FGST$((1))` -> `FGST1`) and
    // wait for that.  Otherwise Ctrl-C can race ahead of job start.
    send_bytes(master, b"/bin/sh -c 'echo FGST$((1)); sleep 30'\n");
    let started = wait_contains(master, from, b"FGST1", 15000);
    send_bytes(master, b"\x03");
    let ok = wait_prompt(master, base, 15000);
    from = tlen();
    base = count_prompts();
    send_bytes(master, b"echo int=$?\n");
    let ok2 = wait_prompt(master, base, 15000);
    all &= marker("SIGINT", started && ok && ok2 && contains_from(from, b"int=130"));

    // --- exit 7 and reap the shell ---------------------------------------
    base = count_prompts();
    send_bytes(master, b"exit 7\n");
    let mut status = 0u32;
    let mut exit_code = -1i32;
    for _ in 0..750 {
        let r = wait_status(shpid as usize, WNOHANG, &mut status);
        if r == shpid as isize {
            exit_code = if wifexited(status) {
                wexitstatus(status) as i32
            } else if wifsignaled(status) {
                128 + wtermsig(status) as i32
            } else {
                -1
            };
            break;
        }
        pump(master);
        sleep(20);
    }
    let _ = base;
    all &= marker("EXIT 7", exit_code == 7);

    pump(master);
    if all {
        write_all(1, b"SHJOB-RESULT PASS\n");
        0
    } else {
        write_all(1, b"SHJOB-RESULT FAIL\n");
        1
    }
}
