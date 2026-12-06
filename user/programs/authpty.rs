// authpty: end-to-end login/su/passwd + prompt gate on a real PTY.
//
// The probe allocates /dev/ptmx, runs `/bin/login ferrum` with the slave on
// stdio, drives the shadow/Argon2id prompt, then checks the authenticated
// native shell prompt, the POSIX dash prompt (ENV=/etc/profile), PS1 override,
// and the setuid `/disk/bin/su` and `/disk/bin/passwd` paths.  It prints
// AUTHPTY-OK / AUTHPTY-FAIL markers; the Python harness owns the image seed.
#![no_std]
#![no_main]

include!("../userlib.rs");

#[path = "../auth/mod.rs"]
mod auth;
#[path = "../authflow.rs"]
mod authflow;

use authflow::{group_gids, lookup_account, switch_to_uid};

const OUT_MAX: usize = 131072;
static mut TRANSCRIPT: [u8; OUT_MAX] = [0; OUT_MAX];
static mut TLEN: usize = 0;

fn tlen() -> usize {
    unsafe { TLEN }
}

fn tslice() -> &'static [u8] {
    unsafe { core::slice::from_raw_parts(core::ptr::addr_of!(TRANSCRIPT) as *const u8, TLEN) }
}

fn tappend(data: &[u8]) {
    unsafe {
        let n = TLEN;
        if n >= OUT_MAX {
            return;
        }
        let take = data.len().min(OUT_MAX - n);
        let base = core::ptr::addr_of_mut!(TRANSCRIPT) as *mut u8;
        core::ptr::copy_nonoverlapping(data.as_ptr(), base.add(n), take);
        TLEN = n + take;
    }
}

fn contains_from(from: usize, needle: &[u8]) -> bool {
    let hay = tslice();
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

fn send_bytes(master: usize, s: &[u8]) {
    let mut off = 0usize;
    let mut waited = 0u32;
    while off < s.len() {
        let n = write(master, &s[off..]);
        if n > 0 {
            off += n as usize;
            waited = 0;
            continue;
        }
        // The PTY master is O_NONBLOCK.  A full input queue (the shell is
        // still running the previous command) used to drop the tail of a
        // command silently; retry within a bounded window instead.
        if waited >= 10_000 {
            return;
        }
        sleep(10);
        waited += 10;
    }
}

/// Spawn a Linux shell on a fresh PTY and require an authenticated prompt.
/// The child is never waited on synchronously: a misbehaving interactive
/// shell must not wedge the rest of the auth matrix.
fn linux_prompt(
    path: &[u8],
    argv: &[ExecString],
    envp: &[ExecString],
    needle: &[u8],
) -> bool {
    let Some((master, slave)) = open_pty() else {
        return false;
    };
    let pid = spawn_linux(
        path,
        argv,
        envp,
        slave as i32,
        slave as i32,
        slave as i32,
    );
    let _ = close(slave);
    if pid <= 0 {
        let _ = close(master);
        return false;
    }
    let hit = wait_contains(master, 0, needle, 90000)
        && !contains_from(0, b"evil@");
    send_bytes(master, b"exit\n");
    sleep(200);
    let _ = kill(pid as u32, 9);
    let _ = close(master);
    hit
}

fn marker(name: &str, ok: bool) -> bool {
    if ok {
        write_all(1, b"AUTHPTY-OK ");
        write_all(1, name.as_bytes());
    } else {
        write_all(1, b"AUTHPTY-FAIL ");
        write_all(1, name.as_bytes());
    }
    write_all(1, b"\n");
    ok
}

fn open_pty() -> Option<(usize, usize)> {
    let master = open(b"/dev/ptmx", O_RDWR | O_NOCTTY | O_NONBLOCK);
    if master < 0 {
        return None;
    }
    let master = master as usize;
    let unlock = 0u32;
    if ioctl_ptr_const(master, TIOCSPTLCK, &unlock) < 0 {
        return None;
    }
    let mut ptn = 0u32;
    if ioctl_ptr(master, TIOCGPTN, &mut ptn) < 0 {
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
        return None;
    }
    Some((master, slave as usize))
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let _ = setsid();
    let Some((master, slave)) = open_pty() else {
        write_all(1, b"AUTHPTY-FAIL PTMX\nAUTHPTY-RESULT FAIL\n");
        return 1;
    };
    let ws = Winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let _ = ioctl_ptr_const(master, TIOCSWINSZ, &ws);

    let argv: [&[u8]; 2] = [b"login", b"ferrum"];
    let envp: [&[u8]; 2] = [b"PATH=/bin:/disk/bin", b"HOME=/root"];
    let login = spawn_ex(
        b"/bin/login",
        &argv,
        &envp,
        slave as isize,
        slave as isize,
        slave as isize,
    );
    let _ = close(slave as usize);
    if login <= 0 {
        write_all(1, b"AUTHPTY-FAIL SPAWN\nAUTHPTY-RESULT FAIL\n");
        return 1;
    }

    let mut all = true;
    let mut from = tlen();
    all &= marker(
        "PASSWORD-PROMPT",
        wait_contains(master, from, b"Password: ", 30000),
    );
    from = tlen();
    send_bytes(master, b"ferrum\n");
    all &= marker(
        "LOGIN-SHELL",
        wait_contains(master, from, b"ferrum:ferrum@ferrum:", 120000),
    );

    // The inherited USER/HOSTNAME must not choose \u/\h.
    from = tlen();
    send_bytes(
        master,
        b"printf 'echo ENVOK\\nexit\\n' | USER=evil HOSTNAME=evil /bin/sh -i\n",
    );
    let env_ok = wait_contains(
        master,
        from,
        b"ferrum:ferrum@ferrum:/$ ENVOK\r\n",
        60000,
    ) && !contains_from(from, b"evil@");
    all &= marker("NATIVE-IDENTITY", env_ok);

    // An explicit PS1 still wins.
    from = tlen();
    send_bytes(
        master,
        b"printf 'echo PS1OK\\nexit\\n' | PS1='CUSTOM> ' /bin/sh -i\n",
    );
    all &= marker(
        "PS1-OVERRIDE",
        wait_contains(master, from, b"CUSTOM> PS1OK\r\n", 60000),
    );

    // hostname command and native prompt read the same configured file.
    from = tlen();
    send_bytes(master, b"test \"$(hostname)\" = ferrum && echo HOSTOK\n");
    all &= marker("HOSTNAME", wait_contains(master, from, b"HOSTOK\r\n", 30000));

    // Linux exec transition: the 04755 /disk/bin/credexec probe is launched
    // as uid 1000 and then execve()s itself.  It checks euid 0 + AT_SECURE 1,
    // and euid 1000 + AT_SECURE 0 under no_new_privs.
    from = tlen();
    send_bytes(master, b"/disk/bin/credexec parent\n");
    let setid_ok = wait_contains(master, from, b"CREDEXEC-SETID-OK\r\n", 60000);
    send_bytes(master, b"/disk/bin/credexec parent-nnp\n");
    let nnp_ok = wait_contains(master, from, b"CREDEXEC-NNP-OK\r\n", 60000);
    all &= marker("LINUX-SETID-EXEC", setid_ok && nnp_ok);

    // POSIX dash: /etc/profile sets \u@\h:\w\$ only for interactive shells.
    // Drop this probe to the authenticated user and give dash its own real
    // PTY.  Running `dash -i` as a native-shell pipeline child stalls in the
    // Linux job-control/controlling-terminal path; a direct PTY child is the
    // same shape as the working dash PTY tests and still exercises
    // getpwuid/gethostname plus /etc/profile PS1 expansion.
    let dash_ok = match lookup_account(b"ferrum") {
        Some(account) => {
            let mut groups = [0u32; 16];
            let ng = group_gids(account.name(), account.gid, &mut groups);
            if switch_to_uid(&account, &groups[..ng]) != 0 {
                false
            } else {
                let argv = [
                    ExecString {
                        ptr: b"dash".as_ptr() as usize,
                        len: 4,
                    },
                    ExecString {
                        ptr: b"-i".as_ptr() as usize,
                        len: 2,
                    },
                ];
                let envp = [
                    ExecString { ptr: b"ENV=/etc/profile".as_ptr() as usize, len: 16 },
                    ExecString { ptr: b"USER=evil".as_ptr() as usize, len: 9 },
                    ExecString { ptr: b"HOSTNAME=evil".as_ptr() as usize, len: 13 },
                    ExecString { ptr: b"PATH=/bin:/disk/bin".as_ptr() as usize, len: 19 },
                    ExecString { ptr: b"HOME=/home/ferrum".as_ptr() as usize, len: 17 },
                    ExecString { ptr: b"TERM=dumb".as_ptr() as usize, len: 9 },
                ];
                linux_prompt(b"/disk/bin/dash", &argv, &envp, b"ferrum@ferrum:")
            }
        }
        None => false,
    };
    all &= marker("DASH-PROFILE-PROMPT", dash_ok);

    // BusyBox ash reads the same ENV profile.  It is a static Linux ABI
    // binary injected as /bin/busybox.
    let bb_ok = {
        let argv = [
            ExecString { ptr: b"busybox".as_ptr() as usize, len: 7 },
            ExecString { ptr: b"ash".as_ptr() as usize, len: 3 },
            ExecString { ptr: b"-i".as_ptr() as usize, len: 2 },
        ];
        let envp = [
            ExecString { ptr: b"ENV=/etc/profile".as_ptr() as usize, len: 16 },
            ExecString { ptr: b"USER=evil".as_ptr() as usize, len: 9 },
            ExecString { ptr: b"HOSTNAME=evil".as_ptr() as usize, len: 13 },
            ExecString { ptr: b"PATH=/bin:/disk/bin".as_ptr() as usize, len: 19 },
            ExecString { ptr: b"HOME=/home/ferrum".as_ptr() as usize, len: 17 },
            ExecString { ptr: b"TERM=dumb".as_ptr() as usize, len: 9 },
        ];
        linux_prompt(b"/disk/bin/busybox", &argv, &envp, b"ferrum@ferrum:")
    };
    all &= marker("BUSYBOX-PROFILE-PROMPT", bb_ok);

    // passwd: old check + policy + Argon2id update through the setuid image.
    // The new token must satisfy /etc/pam.d/passwd (minlen=8 difok=1), so a
    // short reuse is refused and a compliant token is written.
    from = tlen();
    send_bytes(master, b"passwd\n");
    let p1 = wait_contains(master, from, b"Current password: ", 30000);
    send_bytes(master, b"ferrum\n");
    let p2 = wait_contains(master, from, b"New password: ", 30000);
    send_bytes(master, b"ferrum2\n");
    let p3 = wait_contains(master, from, b"Retype new password: ", 30000);
    send_bytes(master, b"ferrum2\n");
    let weak = p1 && p2 && p3
        && wait_contains(master, from, b"Password quality check failed", 180000);
    all &= marker("PASSWD-QUALITY", weak);
    // Retry with a compliant token (the refused attempt left the old one).
    from = tlen();
    send_bytes(master, b"passwd\n");
    let q1 = wait_contains(master, from, b"Current password: ", 30000);
    send_bytes(master, b"ferrum\n");
    let q2 = wait_contains(master, from, b"New password: ", 30000);
    send_bytes(master, b"Ferrum-Pass-77\n");
    let q3 = wait_contains(master, from, b"Retype new password: ", 30000);
    send_bytes(master, b"Ferrum-Pass-77\n");
    all &= marker(
        "PASSWD",
        q1 && q2 && q3 && wait_contains(master, from, b"password updated", 180000),
    );

    // su uses the new ferrum password to authenticate root (setuid exec).
    from = tlen();
    send_bytes(master, b"su root\n");
    let s1 = wait_contains(master, from, b"Password: ", 30000);
    send_bytes(master, b"Ferrum-Pass-77\n");
    let s2 = wait_contains(master, from, b"ferrum:root@ferrum:", 120000);
    from = tlen();
    send_bytes(master, b"id\n");
    let s3 = wait_contains(master, from, b"uid=0", 30000);
    all &= marker("SU-ROOT", s1 && s2 && s3);
    send_bytes(master, b"exit\n");
    let _ = wait_contains(master, from, b"ferrum:ferrum@ferrum:", 30000);

    send_bytes(master, b"exit\n");
    let _ = wait(login as u32);
    let _ = close(master);

    if all {
        write_all(1, b"AUTHPTY-RESULT PASS\n");
        0
    } else {
        write_all(1, b"AUTHPTY-RESULT FAIL\n");
        1
    }
}
