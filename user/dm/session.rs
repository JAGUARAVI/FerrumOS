//! `ferrum-session`: the graphical session launcher used by the display
//! manager (and usable directly from a root shell).
//!
//! dm authenticates the account, creates the kernel session and transitions
//! credentials before exec'ing this program.  This launcher therefore runs as
//! the logged-in user.  It validates the Wayland socket and session type,
//! supplies the XDG/Wayland environment (including the PAM session entries
//! inherited from dm), and execs the selected desktop.
//!
//! `DISPLAY` is left unset here: the selected descriptor is the authority.
//! `/bin/session` starts the descriptor's nested Wayland compositor or, for
//! an installed `xsessions` descriptor, the rootless Xwayland server that
//! provides `DISPLAY` to the X11 client.
#![no_std]
#![no_main]

include!("../userlib.rs");

const MAX_PATH: usize = 128;

unsafe fn arg(argc: usize, argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    argv_get(argc, argv, i)
}

fn path_exists(p: &[u8]) -> bool {
    let fd = open(p, O_RDONLY);
    if fd < 0 {
        return false;
    }
    close(fd as usize);
    true
}

fn session_runtime_dir(out: &mut [u8; 128]) -> usize {
    // One directory per *login*, not per pid.  The launcher fork inherits a
    // pid from the display manager's task slot and this kernel reuses slot 11
    // for every session leader, so a pid-only key made the second login reuse
    // `run-11` while the previous Sway still owned its nested socket; Sway
    // then failed with `Unable to open wayland socket`.  The slot is chosen by
    // trying `mkdir` on successive candidates: `mkdir` is atomic, so two live
    // logins can never pick the same directory, and this needs no clock.
    let prefix: &[u8] = b"/tmp/ferrum-dm-session/run-";
    let pid = getpid() as u64;
    for attempt in 0u64..4096 {
        let mut n = prefix.len();
        out[..n].copy_from_slice(prefix);
        let mut v = pid.wrapping_add(attempt);
        let mut digits = [0u8; 24];
        let mut d = 0usize;
        if v == 0 {
            digits[0] = b'0';
            d = 1;
        } else {
            while v > 0 && d < digits.len() {
                digits[d] = b'0' + (v % 10) as u8;
                v /= 10;
                d += 1;
            }
        }
        while d > 0 {
            d -= 1;
            if n < out.len() {
                out[n] = digits[d];
                n += 1;
            }
        }
        // The native `mkdir` is mkdir-p (an existing directory returns Ok),
        // so it cannot be the uniqueness probe.  Test existence first; the
        // display manager serialises logins, so test-then-create is enough.
        if stat(&out[..n]) >= 0 {
            continue;
        }
        let r = mkdir(&out[..n]);
        if r == 0 {
            let _ = chmod(&out[..n], 0o700);
            return n;
        }
    }
    // Every plausible slot exists (a pathological leak); fall back to the pid
    // directory rather than failing the login.
    let mut n = prefix.len();
    out[..n].copy_from_slice(prefix);
    let mut v = pid;
    let mut digits = [0u8; 24];
    let mut d = 0usize;
    while v > 0 && d < digits.len() {
        digits[d] = b'0' + (v % 10) as u8;
        v /= 10;
        d += 1;
    }
    while d > 0 {
        d -= 1;
        out[n] = digits[d];
        n += 1;
    }
    n
}

fn socket_exists(p: &[u8]) -> bool {
    let fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if fd < 0 {
        return false;
    }
    let sa = SockAddrUn::path_name(p);
    let r = connect_unix(fd as usize, sa.as_bytes());
    close(fd as usize);
    r == 0
}

fn copy_env<'a>(
    out: &'a mut [[u8; 256]; 24],
    n: &mut usize,
    key: &[u8],
    fallback: &[u8],
) {
    if *n >= out.len() {
        return;
    }
    let value = env_lookup(key).unwrap_or(fallback);
    if key.len() + 1 + value.len() >= 256 {
        return;
    }
    let slot = &mut out[*n];
    slot[..key.len()].copy_from_slice(key);
    slot[key.len()] = b'=';
    slot[key.len() + 1..key.len() + 1 + value.len()].copy_from_slice(value);
    let len = key.len() + 1 + value.len();
    // Keep the slice NUL-terminated for diagnostics; ExecString uses len.
    slot[len] = 0;
    *n += 1;
}

fn usage() -> ! {
    println!("usage: ferrum-session [--session desktop|browser|shell] [--socket PATH] [--desktop PATH]");
    exit(2)
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if let Some(v) = env_lookup(b"FERRUM_PAM_ENV") {
        println!(
            "FERRUM-SESSION-PAM-ENV FERRUM_PAM_ENV={}",
            core::str::from_utf8(v).unwrap_or("?")
        );
    }
    if let Some(v) = env_lookup(b"PAM_KEYINIT") {
        println!(
            "FERRUM-SESSION-PAM-ENV PAM_KEYINIT={}",
            core::str::from_utf8(v).unwrap_or("?")
        );
    }
    if let Some(v) = env_lookup(b"PAM_GNOME_KEYRING") {
        println!(
            "FERRUM-SESSION-PAM-ENV PAM_GNOME_KEYRING={}",
            core::str::from_utf8(v).unwrap_or("?")
        );
    }
    let mut session: &[u8] = &b"desktop"[..];
    let mut socket = [0u8; MAX_PATH];
    let mut socket_len = 0usize;
    let mut desktop: &[u8] = &b"/disk/bin/ferrum-desktop"[..];
    let mut i = 1usize;
    while i < argc {
        let Some(a) = (unsafe { arg(argc, argv, i) }) else {
            usage();
        };
        match a {
            b"--session" => {
                i += 1;
                let Some(v) = (unsafe { arg(argc, argv, i) }) else { usage() };
                session = v;
            }
            b"--socket" => {
                i += 1;
                let Some(v) = (unsafe { arg(argc, argv, i) }) else { usage() };
                if v.is_empty() || v.len() >= socket.len() {
                    println!("ferrum-session: bad socket path");
                    return 2;
                }
                socket[..v.len()].copy_from_slice(v);
                socket_len = v.len();
            }
            b"--desktop" => {
                i += 1;
                let Some(v) = (unsafe { arg(argc, argv, i) }) else { usage() };
                desktop = v;
            }
            b"-h" | b"--help" => usage(),
            _ => usage(),
        }
        i += 1;
    }
    if socket_len == 0 {
        socket[..b"/tmp/ferrum-dm-session/session.sock".len()]
            .copy_from_slice(b"/tmp/ferrum-dm-session/session.sock");
        socket_len = b"/tmp/ferrum-dm-session/session.sock".len();
    }

    // The selected session is a real branch: desktop launches the native
    // shell, browser launches the native kiosk browser as an xdg_toplevel,
    // and shell is an explicit TTY session.
    if session == &b"shell"[..] {
        let sh = b"/bin/sh";
        if !path_exists(sh) {
            println!("ferrum-session: /bin/sh missing");
            return 1;
        }
        let mut env = [[0u8; 256]; 24];
        let mut en = 0usize;
        copy_env(&mut env, &mut en, b"HOME", b"/");
        copy_env(&mut env, &mut en, b"USER", b"user");
        copy_env(&mut env, &mut en, b"LOGNAME", b"user");
        copy_env(&mut env, &mut en, b"SHELL", sh);
        copy_env(&mut env, &mut en, b"PATH", b"/bin:/disk/bin");
        copy_env(&mut env, &mut en, b"TERM", b"ferrum");
        let mut es = [ExecString { ptr: 0, len: 0 }; 24];
        for k in 0..en {
            let len = env[k].iter().position(|&b| b == 0).unwrap_or(255);
            es[k] = ExecString { ptr: env[k].as_ptr() as usize, len };
        }
        let args = [ExecString { ptr: sh.as_ptr() as usize, len: sh.len() }];
        let rc = exec(sh, &args, &es[..en]);
        println!("ferrum-session: exec shell failed ({})", Dec(rc as i64));
        return 1;
    }

    if session != &b"desktop"[..] && session != &b"browser"[..] {
        // A freedesktop session selected in the greeter (Sway, GNOME,
        // Hyprland, ...).  The descriptor is the authority; the session
        // launcher re-parses it and keeps the display-manager compositor as
        // the parent display.
        let mut valid = !session.is_empty() && session.len() <= 48;
        for &b in session {
            if !(b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.') {
                valid = false;
            }
        }
        if !valid {
            println!("ferrum-session: invalid session name");
            return 2;
        }
        let p1: &[u8] = b"/disk/usr/share/wayland-sessions/";
        let p2: &[u8] = b"/usr/share/wayland-sessions/";
        let p3: &[u8] = b"/disk/usr/share/xsessions/";
        let p4: &[u8] = b"/usr/share/xsessions/";
        let suffix: &[u8] = b".desktop";
        let mut path = [0u8; MAX_PATH];
        let mut plen = 0usize;
        let mut found = false;
        for prefix in [p1, p2, p3, p4] {
            let n = prefix.len() + session.len() + suffix.len();
            if n >= path.len() {
                continue;
            }
            path[..prefix.len()].copy_from_slice(prefix);
            path[prefix.len()..prefix.len() + session.len()].copy_from_slice(session);
            let off = prefix.len() + session.len();
            path[off..off + suffix.len()].copy_from_slice(suffix);
            plen = n;
            if path_exists(&path[..n]) {
                found = true;
                break;
            }
        }
        if !found {
            println!(
                "ferrum-session: session descriptor missing: {}",
                core::str::from_utf8(session).unwrap_or("?")
            );
            return 2;
        }
        if !socket_exists(&socket[..socket_len]) {
            println!(
                "ferrum-session: Wayland socket missing: {}",
                core::str::from_utf8(&socket[..socket_len]).unwrap_or("?")
            );
            return 1;
        }
        let mut env = [[0u8; 256]; 24];
        let mut en = 0usize;
        copy_env(&mut env, &mut en, b"XDG_SESSION_TYPE", b"wayland");
        copy_env(&mut env, &mut en, b"XDG_SESSION_CLASS", b"user");
        copy_env(&mut env, &mut en, b"XDG_SEAT", b"seat0");
        copy_env(&mut env, &mut en, b"XDG_VTNR", b"0");
        copy_env(&mut env, &mut en, b"XDG_SESSION_ID", b"");
        copy_env(&mut env, &mut en, b"XDG_SESSION_DESKTOP", session);
        copy_env(&mut env, &mut en, b"XDG_CURRENT_DESKTOP", session);
        copy_env(&mut env, &mut en, b"DESKTOP_SESSION", session);
        copy_env(&mut env, &mut en, b"XDG_RUNTIME_DIR", b"/tmp/ferrum-dm-session");
        copy_env(&mut env, &mut en, b"WAYLAND_DISPLAY", &socket[..socket_len]);
        // A freedesktop session needs a writable home.  The initrd root is
        // read-only for normal file creation; /tmp is the memfs and the
        // session launcher creates/owns /tmp/home for the account.
        copy_env(&mut env, &mut en, b"HOME", b"/tmp/home");
        copy_env(&mut env, &mut en, b"USER", b"user");
        copy_env(&mut env, &mut en, b"LOGNAME", b"user");
        copy_env(&mut env, &mut en, b"SHELL", b"/bin/sh");
        copy_env(&mut env, &mut en, b"PATH", b"/bin:/disk/bin");
        copy_env(&mut env, &mut en, b"LANG", b"C.UTF-8");
        copy_env(&mut env, &mut en, b"TERM", b"ferrum");
        let mut es = [ExecString { ptr: 0, len: 0 }; 24];
        for k in 0..en {
            let len = env[k].iter().position(|&b| b == 0).unwrap_or(255);
            es[k] = ExecString { ptr: env[k].as_ptr() as usize, len };
        }
        let sessbin: &[u8] = b"/disk/bin/session";
        if !path_exists(sessbin) {
            println!("ferrum-session: /disk/bin/session missing");
            return 1;
        }
        let mut rdir = [0u8; 128];
        let rlen = session_runtime_dir(&mut rdir);
        let args = [
            ExecString { ptr: sessbin.as_ptr() as usize, len: sessbin.len() },
            ExecString { ptr: b"start".as_ptr() as usize, len: 5 },
            ExecString { ptr: session.as_ptr() as usize, len: session.len() },
            ExecString { ptr: b"--no-parent".as_ptr() as usize, len: 11 },
            ExecString { ptr: b"--parent-display".as_ptr() as usize, len: 16 },
            ExecString { ptr: socket.as_ptr() as usize, len: socket_len },
            ExecString { ptr: b"--runtime-dir".as_ptr() as usize, len: 13 },
            ExecString { ptr: rdir.as_ptr() as usize, len: rlen },
            ExecString { ptr: b"--inherit-display".as_ptr() as usize, len: 17 },
        ];
        println!(
            "FERRUM-SESSION-EXEC session={} descriptor={} socket={} env={}",
            core::str::from_utf8(session).unwrap_or("?"),
            core::str::from_utf8(&path[..plen]).unwrap_or("?"),
            core::str::from_utf8(&socket[..socket_len]).unwrap_or("?"),
            Dec(en as i64)
        );
        let rc = exec(sessbin, &args, &es[..en]);
        println!("ferrum-session: exec session failed ({})", Dec(rc as i64));
        return 1;
    }
    if !socket_exists(&socket[..socket_len]) {
        println!("ferrum-session: Wayland socket missing: {}", core::str::from_utf8(&socket[..socket_len]).unwrap_or("?"));
        return 1;
    }
    if session == &b"browser"[..] {
        let browser = b"/bin/browser";
        if !path_exists(browser) {
            println!("ferrum-session: browser binary missing");
            return 1;
        }
        let mut env = [[0u8; 256]; 24];
        let mut en = 0usize;
        copy_env(&mut env, &mut en, b"XDG_SESSION_TYPE", b"wayland");
        copy_env(&mut env, &mut en, b"XDG_SESSION_CLASS", b"user");
        copy_env(&mut env, &mut en, b"XDG_SEAT", b"seat0");
        copy_env(&mut env, &mut en, b"XDG_VTNR", b"0");
        copy_env(&mut env, &mut en, b"XDG_SESSION_ID", b"");
        copy_env(&mut env, &mut en, b"XDG_RUNTIME_DIR", b"/tmp/ferrum-dm-session");
        copy_env(&mut env, &mut en, b"WAYLAND_DISPLAY", &socket[..socket_len]);
        copy_env(&mut env, &mut en, b"FERRUM_WAYLAND", &socket[..socket_len]);
        copy_env(&mut env, &mut en, b"HOME", b"/");
        copy_env(&mut env, &mut en, b"USER", b"user");
        copy_env(&mut env, &mut en, b"LOGNAME", b"user");
        copy_env(&mut env, &mut en, b"PATH", b"/bin:/disk/bin");
        copy_env(&mut env, &mut en, b"LANG", b"C.UTF-8");
        let mut es = [ExecString { ptr: 0, len: 0 }; 24];
        for k in 0..en {
            let len = env[k].iter().position(|&b| b == 0).unwrap_or(255);
            es[k] = ExecString { ptr: env[k].as_ptr() as usize, len };
        }
        let args = [
            ExecString { ptr: b"browser".as_ptr() as usize, len: 7 },
            ExecString { ptr: b"--wayland".as_ptr() as usize, len: 9 },
            ExecString { ptr: socket.as_ptr() as usize, len: socket_len },
        ];
        println!(
            "FERRUM-SESSION-EXEC session=browser socket={} env={}",
            core::str::from_utf8(&socket[..socket_len]).unwrap_or("?"),
            Dec(en as i64)
        );
        let rc = exec(browser, &args, &es[..en]);
        println!("ferrum-session: exec browser failed ({})", Dec(rc as i64));
        return 1;
    }
    if !path_exists(desktop) {
        println!("ferrum-session: desktop binary missing");
        return 1;
    }

    let mut env = [[0u8; 256]; 24];
    let mut en = 0usize;
    copy_env(&mut env, &mut en, b"XDG_SESSION_TYPE", b"wayland");
    copy_env(&mut env, &mut en, b"XDG_SESSION_CLASS", b"user");
    copy_env(&mut env, &mut en, b"XDG_SEAT", b"seat0");
    copy_env(&mut env, &mut en, b"XDG_VTNR", b"0");
    copy_env(&mut env, &mut en, b"XDG_SESSION_ID", b"");
    copy_env(&mut env, &mut en, b"XDG_RUNTIME_DIR", b"/tmp/ferrum-dm-session");
    copy_env(&mut env, &mut en, b"WAYLAND_DISPLAY", &socket[..socket_len]);
    copy_env(&mut env, &mut en, b"HOME", b"/");
    copy_env(&mut env, &mut en, b"USER", b"user");
    copy_env(&mut env, &mut en, b"LOGNAME", b"user");
    copy_env(&mut env, &mut en, b"SHELL", b"/bin/sh");
    copy_env(&mut env, &mut en, b"PATH", b"/bin:/disk/bin");
    copy_env(&mut env, &mut en, b"LANG", b"C.UTF-8");
    copy_env(&mut env, &mut en, b"TERM", b"ferrum");

    let mut es = [ExecString { ptr: 0, len: 0 }; 24];
    for k in 0..en {
        let len = env[k].iter().position(|&b| b == 0).unwrap_or(255);
        es[k] = ExecString { ptr: env[k].as_ptr() as usize, len };
    }
    let mut args = [ExecString { ptr: 0, len: 0 }; 6];
    args[0] = ExecString { ptr: desktop.as_ptr() as usize, len: desktop.len() };
    args[1] = ExecString { ptr: b"--socket".as_ptr() as usize, len: 8 };
    args[2] = ExecString { ptr: socket.as_ptr() as usize, len: socket_len };
    let nargs = 3;

    println!(
        "FERRUM-SESSION-EXEC session={} socket={} desktop={} env={}",
        core::str::from_utf8(session).unwrap_or("?"),
        core::str::from_utf8(&socket[..socket_len]).unwrap_or("?"),
        core::str::from_utf8(desktop).unwrap_or("?"),
        Dec(en as i64)
    );
    let rc = exec(desktop, &args[..nargs], &es[..en]);
    println!("ferrum-session: exec desktop failed ({})", Dec(rc as i64));
    1
}
