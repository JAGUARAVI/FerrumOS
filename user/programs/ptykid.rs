// ptykid: native PTY child for tests/nativepty.
//
// The parent (`ptyprobe`) gives this task the PTY slave as stdin/stdout/stderr
// and makes its process group the terminal's foreground group.  This program
// proves the native job-control surface:
//
//   * setsid was performed by the parent, the child inherits the session and
//     creates its own process group with setpgid(0, 0);
//   * tcgetpgrp reports the child's group and TIOCGWINSZ/TCGETS work;
//   * Ctrl-C (0x03) delivered through the line discipline runs the SIGINT
//     handler and read(2) returns EINTR;
//   * Ctrl-Z (0x1a) runs a caught SIGTSTP handler, then the default action
//     stops the task (observed by the parent with WUNTRACED);
//   * SIGCONT resumes it (observed with WCONTINUED) and a later read succeeds;
//   * closing the master sends SIGHUP and makes the slave read fail with EIO.
//
// Exit code 42 tells the parent that both the SIGHUP handler ran and the read
// failed with EIO; 43 is any other outcome.

#![no_std]
#![no_main]

include!("../userlib.rs");

use core::sync::atomic::{AtomicBool, Ordering};

static GOT_INT: AtomicBool = AtomicBool::new(false);
static GOT_TSTP: AtomicBool = AtomicBool::new(false);
static GOT_HUP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_int(_sig: usize) {
    GOT_INT.store(true, Ordering::Relaxed);
}

extern "C" fn on_tstp(_sig: usize) {
    GOT_TSTP.store(true, Ordering::Relaxed);
}

extern "C" fn on_hup(_sig: usize) {
    GOT_HUP.store(true, Ordering::Relaxed);
}

fn read_one() -> (isize, u8) {
    let mut b = [0u8; 8];
    let r = read(0, &mut b);
    (r, b[0])
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let pid = getpid();
    let ppid = getppid();
    // Join a new process group.  The parent may race us with the same call;
    // both outcomes are valid and POSIX permits either.
    let _ = setpgid(0, 0);
    let pgrp = getpgrp();
    if pgrp != pid {
        println!("NATIVEPTY-CHILD-FAIL pgrp={} pid={}", Dec(pgrp as i64), Dec(pid as i64));
        return 1;
    }
    // The parent is the session leader (`ptyprobe` called setsid).
    if getsid(0) != ppid {
        println!(
            "NATIVEPTY-CHILD-FAIL sid={} ppid={}",
            Dec(getsid(0) as i64),
            Dec(ppid as i64)
        );
        return 1;
    }
    signal(SIGINT, on_int as usize);
    signal(SIGTSTP, on_tstp as usize);
    signal(SIGHUP, on_hup as usize);

    // Wait until the parent moves us to the foreground.  TIOCGPGRP is not
    // gated by the background rule, so this loop cannot self-stop.
    let mut fg: u32 = 0;
    for _ in 0..400 {
        let r = ioctl_ptr(0, TIOCGPGRP, &mut fg);
        if r == 0 && fg as isize == pgrp {
            break;
        }
        sleep(10);
    }
    if fg as isize != pgrp {
        println!(
            "NATIVEPTY-CHILD-FAIL fg={} pgrp={}",
            Dec(fg as i64),
            Dec(pgrp as i64)
        );
        return 1;
    }

    let mut ws = Winsize::zeroed();
    let wr = ioctl_ptr(0, TIOCGWINSZ, &mut ws);
    println!(
        "NATIVEPTY-CHILD-READY pid={} pgrp={} sid={} fg={} winsz={}x{}",
        Dec(pid as i64),
        Dec(pgrp as i64),
        Dec(getsid(0) as i64),
        Dec(fg as i64),
        Dec(ws.ws_col as i64),
        Dec(ws.ws_row as i64)
    );
    if wr != 0 || ws.ws_row != 40 || ws.ws_col != 100 {
        println!(
            "NATIVEPTY-CHILD-FAIL winsz row={} col={}",
            Dec(ws.ws_row as i64),
            Dec(ws.ws_col as i64)
        );
        return 1;
    }

    let mut tio = Termios::zeroed();
    let gr = ioctl_ptr(0, TCGETS, &mut tio);
    let sr = ioctl_ptr_const(0, TCSETS, &tio);
    println!(
        "NATIVEPTY-CHILD-TERMIOS get={} set={} isig={} icanon={}",
        Dec(gr as i64),
        Dec(sr as i64),
        Dec((tio.lflag & ISIG != 0) as i64),
        Dec((tio.lflag & ICANON != 0) as i64)
    );
    if gr != 0 || sr != 0 || tio.lflag & ISIG == 0 || tio.lflag & ICANON == 0 {
        return 1;
    }

    let tty = open(b"/dev/tty", O_RDWR | O_NOCTTY);
    println!("NATIVEPTY-CHILD-DEVTTY fd={}", Dec(tty as i64));
    if tty >= 0 {
        close(tty as usize);
    }

    // --- Ctrl-C: handler + EINTR -----------------------------------------
    let (r, c) = read_one();
    println!(
        "NATIVEPTY-CHILD-INTR ret={} c={} got={}",
        Dec(r as i64),
        Dec(c as i64),
        Dec(GOT_INT.load(Ordering::Relaxed) as i64)
    );
    if r != EINTR || !GOT_INT.load(Ordering::Relaxed) {
        return 1;
    }

    // --- Ctrl-Z: caught SIGTSTP handler ----------------------------------
    let (r, _c) = read_one();
    println!(
        "NATIVEPTY-CHILD-TSTP ret={} got={}",
        Dec(r as i64),
        Dec(GOT_TSTP.load(Ordering::Relaxed) as i64)
    );
    if r != EINTR || !GOT_TSTP.load(Ordering::Relaxed) {
        return 1;
    }
    // Reset to the default action so the next Ctrl-Z stops the task.
    signal(SIGTSTP, SIG_DFL);

    let (r, _c) = read_one();
    println!("NATIVEPTY-CHILD-STOPRET ret={}", Dec(r as i64));
    if r != EINTR {
        return 1;
    }

    // The parent writes "g\n" once it has seen WCONTINUED.
    let (r, c) = read_one();
    println!(
        "NATIVEPTY-CHILD-GOT ret={} c={}",
        Dec(r as i64),
        Dec(c as i64)
    );
    if r < 1 || c != b'g' {
        return 1;
    }
    // Drain a possible second byte of "g\n" so the hangup read can block.
    loop {
        let mut avail: i32 = 0;
        if ioctl_ptr(0, FIONREAD, &mut avail) != 0 || avail <= 0 {
            break;
        }
        let mut tmp = [0u8; 8];
        let r = read(0, &mut tmp);
        if r <= 0 {
            break;
        }
    }

    println!("NATIVEPTY-CHILD-HUP-READY");
    let (r, _c) = read_one();
    let hup = GOT_HUP.load(Ordering::Relaxed);
    // The slave is hung up: writes fail now, so the exit code is the report.
    if r == EIO && hup {
        42
    } else if hup {
        44
    } else if r == EIO {
        45
    } else if r < 0 {
        (50 + (-r).min(9)) as i32
    } else {
        46
    }
}
