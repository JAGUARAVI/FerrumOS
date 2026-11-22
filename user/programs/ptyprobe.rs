// ptyprobe: native PTY + controlling-terminal + job-control gate.
//
// Run as `/bin/ptyprobe` from the kernel shell.  The program:
//
//   * reserves /dev/ptmx, TIOCGPTN/TIOCSPTLCK, opens /dev/pts/N;
//   * calls setsid, TIOCSCTTY, checks tcgetpgrp and the winsize/termios
//     ioctls, and proves /dev/tty resolves through the session;
//   * TIOCNOTTY + SIGHUP + reacquire;
//   * blocks/unblocks SIGUSR1 with SYS_SIGPROCMASK and verifies delivery;
//   * dup2's the slave onto stdin/stdout/stderr and spawns /bin/ptykid,
//     making its process group the foreground group with TIOCSPGRP;
//   * sends Ctrl-C and Ctrl-Z through the master and checks the child's
//     SIGINT handler, caught SIGTSTP handler, default stop (WUNTRACED),
//     SIGCONT (WCONTINUED) and post-continue read;
//   * closes the master and checks the child observed SIGHUP + EIO.
//
// All markers are printed on the console after the transcript is replayed.

#![no_std]
#![no_main]

include!("../userlib.rs");

use core::sync::atomic::{AtomicBool, Ordering};

static GOT_HUP: AtomicBool = AtomicBool::new(false);
static GOT_USR1: AtomicBool = AtomicBool::new(false);

extern "C" fn on_hup(_sig: usize) {
    GOT_HUP.store(true, Ordering::Relaxed);
}

extern "C" fn on_usr1(_sig: usize) {
    GOT_USR1.store(true, Ordering::Relaxed);
}

const TRANSCRIPT_MAX: usize = 16384;

fn pump(master: usize, tr: &mut [u8], len: &mut usize) {
    loop {
        let mut avail: i32 = 0;
        if ioctl_ptr(master, FIONREAD, &mut avail) != 0 || avail <= 0 {
            break;
        }
        if *len >= tr.len() {
            break;
        }
        let mut tmp = [0u8; 512];
        let want = (avail as usize).min(tmp.len()).min(tr.len() - *len);
        let r = read(master, &mut tmp[..want]);
        if r <= 0 {
            break;
        }
        let n = r as usize;
        tr[*len..*len + n].copy_from_slice(&tmp[..n]);
        *len += n;
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || hay.len() < needle.len() {
        return false;
    }
    hay.windows(needle.len()).any(|w| w == needle)
}

fn main_body() -> i32 {
    let pid = getpid();
    let mut failures = 0i32;

    // The legacy int 0x80 entry shares the native table and the new
    // NativeRegs frame; prove it dispatches after the signal-frame rewrite.
    let ipid = unsafe { syscall0_int80(SYS_GETPID) };
    if ipid == pid {
        println!("NATIVEPTY-OK INT80 pid={}", Dec(ipid as i64));
    } else {
        println!("NATIVEPTY-FAIL INT80 ret={} pid={}", Dec(ipid as i64), Dec(pid as i64));
        failures += 1;
    }

    // No controlling terminal yet: /dev/tty must fail.
    let t0 = open(b"/dev/tty", O_RDWR | O_NOCTTY);
    if t0 < 0 {
        println!("NATIVEPTY-OK DEVTTY-ENXIO ret={}", Dec(t0 as i64));
    } else {
        println!("NATIVEPTY-FAIL DEVTTY-ENXIO ret={}", Dec(t0 as i64));
        close(t0 as usize);
        failures += 1;
    }

    // A non-tty descriptor must reject termios ioctls.
    let f = open(b"/etc/motd", O_RDONLY);
    if f >= 0 {
        let r = ioctl(f as usize, TCGETS, 0);
        if r == ENOTTY {
            println!("NATIVEPTY-OK NONTTY-ENOTTY");
        } else {
            println!("NATIVEPTY-FAIL NONTTY-ENOTTY ret={}", Dec(r as i64));
            failures += 1;
        }
        close(f as usize);
    } else {
        println!("NATIVEPTY-FAIL open /etc/motd ret={}", Dec(f as i64));
        failures += 1;
    }

    // The probe is a child of the kernel shell and inherited its process
    // group, so it is not a group leader and setsid must succeed.
    let sid = setsid();
    if sid == pid {
        println!("NATIVEPTY-OK SETSID sid={}", Dec(sid as i64));
    } else {
        println!("NATIVEPTY-FAIL SETSID ret={} pid={}", Dec(sid as i64), Dec(pid as i64));
        return 1;
    }

    let master = open(b"/dev/ptmx", O_RDWR | O_CLOEXEC);
    if master < 0 {
        println!("NATIVEPTY-FAIL open ptmx ret={}", Dec(master as i64));
        return 1;
    }
    let mut ptn: u32 = 0;
    let gr = ioctl_ptr(master as usize, TIOCGPTN, &mut ptn);
    let unlock: u32 = 0;
    let ur = ioctl_ptr_const(master as usize, TIOCSPTLCK, &unlock);
    println!(
        "NATIVEPTY-OK PTMX fd={} ptn={} getptn={} unlock={}",
        Dec(master as i64),
        Dec(ptn as i64),
        Dec(gr as i64),
        Dec(ur as i64)
    );
    if gr != 0 || ur != 0 {
        failures += 1;
    }

    let mut spath = [0u8; 20];
    let prefix = b"/dev/pts/";
    spath[..prefix.len()].copy_from_slice(prefix);
    let mut v = ptn as usize;
    let mut digits = [0u8; 3];
    let mut nd = 0usize;
    if v == 0 {
        digits[0] = b'0';
        nd = 1;
    } else {
        while v > 0 && nd < digits.len() {
            digits[nd] = b'0' + (v % 10) as u8;
            v /= 10;
            nd += 1;
        }
        digits[..nd].reverse();
    }
    spath[prefix.len()..prefix.len() + nd].copy_from_slice(&digits[..nd]);
    let plen = prefix.len() + nd;
    let slave = open(&spath[..plen], O_RDWR | O_NOCTTY);
    if slave < 0 {
        println!(
            "NATIVEPTY-FAIL open slave {:.3} ret={}",
            core::str::from_utf8(&spath[..plen]).unwrap_or("?"),
            Dec(slave as i64)
        );
        return 1;
    }
    println!("NATIVEPTY-OK SLAVE fd={}", Dec(slave as i64));

    let ws = Winsize {
        ws_row: 40,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let sr = ioctl_ptr_const(master as usize, TIOCSWINSZ, &ws);
    let mut got = Winsize::zeroed();
    let gr = ioctl_ptr(slave as usize, TIOCGWINSZ, &mut got);
    if sr == 0 && gr == 0 && got.ws_row == 40 && got.ws_col == 100 {
        println!("NATIVEPTY-OK WINSZ 40x100");
    } else {
        println!(
            "NATIVEPTY-FAIL WINSZ row={} col={}",
            Dec(got.ws_row as i64),
            Dec(got.ws_col as i64)
        );
        failures += 1;
    }

    let cr = ioctl(slave as usize, TIOCSCTTY, 0);
    let mut fg: u32 = 0;
    let pr = ioctl_ptr(slave as usize, TIOCGPGRP, &mut fg);
    if cr == 0 && pr == 0 && fg as isize == pid {
        println!("NATIVEPTY-OK CTTY TIOCSCTTY fg={}", Dec(fg as i64));
    } else {
        println!(
            "NATIVEPTY-FAIL CTTY ret={} pgrp_ret={} fg={}",
            Dec(cr as i64),
            Dec(pr as i64),
            Dec(fg as i64)
        );
        failures += 1;
    }

    let mut tio = Termios::zeroed();
    let tgr = ioctl_ptr(slave as usize, TCGETS, &mut tio);
    let tsr = ioctl_ptr_const(slave as usize, TCSETS, &tio);
    if tgr == 0 && tsr == 0 && tio.lflag & ISIG != 0 && tio.lflag & ICANON != 0 {
        println!("NATIVEPTY-OK TERMIOS isig=1 icanon=1");
    } else {
        println!(
            "NATIVEPTY-FAIL TERMIOS get={} set={} lflag={}",
            Dec(tgr as i64),
            Dec(tsr as i64),
            Hex(tio.lflag as u64)
        );
        failures += 1;
    }

    let t1 = open(b"/dev/tty", O_RDWR | O_NOCTTY);
    let mut tfg: u32 = 0;
    let tr = if t1 >= 0 {
        ioctl_ptr(t1 as usize, TIOCGPGRP, &mut tfg)
    } else {
        -1
    };
    if t1 >= 0 && tr == 0 && tfg as isize == pid {
        println!("NATIVEPTY-OK DEVTTY fd={}", Dec(t1 as i64));
    } else {
        println!(
            "NATIVEPTY-FAIL DEVTTY fd={} pgrp={} fg={}",
            Dec(t1 as i64),
            Dec(tr as i64),
            Dec(tfg as i64)
        );
        failures += 1;
    }
    if t1 >= 0 {
        close(t1 as usize);
    }

    // --- TIOCNOTTY / SIGHUP / reacquire ---------------------------------
    signal(SIGHUP, on_hup as usize);
    GOT_HUP.store(false, Ordering::Relaxed);
    let nr = ioctl(slave as usize, TIOCNOTTY, 0);
    let hup = GOT_HUP.load(Ordering::Relaxed);
    let t2 = open(b"/dev/tty", O_RDWR | O_NOCTTY);
    let ar = ioctl(slave as usize, TIOCSCTTY, 0);
    let t3 = open(b"/dev/tty", O_RDWR | O_NOCTTY);
    if nr == 0 && hup && t2 < 0 && ar == 0 && t3 >= 0 {
        println!("NATIVEPTY-OK NOTTY hup=1 reacquired=1");
    } else {
        println!(
            "NATIVEPTY-FAIL NOTTY ret={} hup={} tty_before={} reacquire={} tty_after={}",
            Dec(nr as i64),
            Dec(hup as i64),
            Dec(t2 as i64),
            Dec(ar as i64),
            Dec(t3 as i64)
        );
        failures += 1;
    }
    if t2 >= 0 {
        close(t2 as usize);
    }
    if t3 >= 0 {
        close(t3 as usize);
    }

    // --- SIGPROCMASK: a blocked signal is not delivered -----------------
    signal(SIGUSR1, on_usr1 as usize);
    GOT_USR1.store(false, Ordering::Relaxed);
    let mask = sig_mask(SIGUSR1);
    let mut old: u64 = 0;
    let br = sigprocmask(SIG_BLOCK, &mask, Some(&mut old));
    let kr = kill_sig(pid as i32, SIGUSR1);
    sleep(30);
    let blocked = !GOT_USR1.load(Ordering::Relaxed);
    let mut old2: u64 = 0;
    let unr = sigprocmask(SIG_UNBLOCK, &mask, Some(&mut old2));
    sleep(20);
    let delivered = GOT_USR1.load(Ordering::Relaxed);
    if br == 0 && kr == 0 && unr == 0 && blocked && delivered {
        println!("NATIVEPTY-OK SIGMASK blocked=1 delivered=1");
    } else {
        println!(
            "NATIVEPTY-FAIL SIGMASK br={} kr={} unr={} blocked={} delivered={}",
            Dec(br as i64),
            Dec(kr as i64),
            Dec(unr as i64),
            Dec(blocked as i64),
            Dec(delivered as i64)
        );
        failures += 1;
    }

    // --- spawn the child with the slave as fd 0/1/2 ---------------------
    let saved = dup2(1, 9);
    let d0 = dup2(slave as usize, 0);
    let d1 = dup2(slave as usize, 1);
    let d2 = dup2(slave as usize, 2);
    if saved != 9 || d0 != 0 || d1 != 1 || d2 != 2 {
        println!(
            "NATIVEPTY-FAIL DUP2 saved={} d0={} d1={} d2={}",
            Dec(saved as i64),
            Dec(d0 as i64),
            Dec(d1 as i64),
            Dec(d2 as i64)
        );
        return 1;
    }
    let child = spawn(b"/bin/ptykid", -1);
    // Restore the console before any output.
    let _ = dup2(9, 1);
    let _ = dup2(9, 2);
    close(9);
    if child <= 0 {
        println!("NATIVEPTY-FAIL SPAWN ret={}", Dec(child as i64));
        return 1;
    }
    println!("NATIVEPTY-OK SPAWN pid={}", Dec(child as i64));
    let mut cpgrp = child as u32;
    let _ = setpgid(child as usize, child as usize);
    let spr = ioctl_ptr(slave as usize, TIOCSPGRP, &mut cpgrp);
    let mut nowfg: u32 = 0;
    let fgr = ioctl_ptr(slave as usize, TIOCGPGRP, &mut nowfg);
    if spr == 0 && fgr == 0 && nowfg as isize == child {
        println!("NATIVEPTY-OK FOREGROUND pgrp={}", Dec(nowfg as i64));
    } else {
        println!(
            "NATIVEPTY-FAIL FOREGROUND ret={} pgrp_ret={} fg={} child={}",
            Dec(spr as i64),
            Dec(fgr as i64),
            Dec(nowfg as i64),
            Dec(child as i64)
        );
        failures += 1;
    }

    let mut tr = [0u8; TRANSCRIPT_MAX];
    let mut tlen = 0usize;
    let mut sent_intr = false;
    let mut sent_tstp1 = false;
    let mut sent_tstp2 = false;
    let mut sent_go = false;
    let mut closed = false;
    let mut stop_ok = false;
    let mut cont_ok = false;
    let mut child_status: u32 = 0;
    let mut child_exited = false;

    for _ in 0..2000 {
        pump(master as usize, &mut tr, &mut tlen);
        if !sent_intr && contains(&tr[..tlen], b"NATIVEPTY-CHILD-READY") {
            let _ = write(master as usize, &[0x03]);
            sent_intr = true;
        }
        if sent_intr && !sent_tstp1 && contains(&tr[..tlen], b"NATIVEPTY-CHILD-INTR") {
            let _ = write(master as usize, &[0x1a]);
            sent_tstp1 = true;
        }
        if sent_tstp1 && !sent_tstp2 && contains(&tr[..tlen], b"NATIVEPTY-CHILD-TSTP") {
            let _ = write(master as usize, &[0x1a]);
            sent_tstp2 = true;
            let mut st: u32 = 0;
            let r = wait_status(child as usize, WUNTRACED, &mut st);
            if r == child && wifstopped(st) && wstopsig(st) as usize == SIGTSTP {
                stop_ok = true;
                let _ = kill_sig(child as i32, SIGCONT);
                let mut st2: u32 = 0;
                let r2 = wait_status(child as usize, WCONTINUED, &mut st2);
                cont_ok = r2 == child && wifcontinued(st2);
            }
        }
        if sent_tstp2 && !sent_go && contains(&tr[..tlen], b"NATIVEPTY-CHILD-STOPRET") {
            let _ = write(master as usize, b"g\n");
            sent_go = true;
        }
        if sent_go && !closed && contains(&tr[..tlen], b"NATIVEPTY-CHILD-HUP-READY") {
            close(master as usize);
            closed = true;
            let mut st: u32 = 0;
            let r = wait_status(child as usize, 0, &mut st);
            if r == child {
                child_status = st;
                child_exited = true;
            }
        }
        if child_exited {
            break;
        }
        sleep(20);
    }

    // Replay the child transcript so the serial log contains its evidence.
    println!("NATIVEPTY-TRANSCRIPT-BEGIN");
    let _ = write_all(1, &tr[..tlen]);
    println!("\nNATIVEPTY-TRANSCRIPT-END");

    if !contains(&tr[..tlen], b"NATIVEPTY-CHILD-INTR ret=-7") {
        println!("NATIVEPTY-FAIL CHILD-SIGINT");
        failures += 1;
    } else {
        println!("NATIVEPTY-OK CHILD-SIGINT");
    }
    if !contains(&tr[..tlen], b"NATIVEPTY-CHILD-TSTP ret=-7") {
        println!("NATIVEPTY-FAIL CHILD-TSTP");
        failures += 1;
    } else {
        println!("NATIVEPTY-OK CHILD-TSTP");
    }
    if stop_ok && cont_ok {
        println!("NATIVEPTY-OK STOPCONT WUNTRACED+WCONTINUED");
    } else {
        println!(
            "NATIVEPTY-FAIL STOPCONT stop={} cont={}",
            Dec(stop_ok as i64),
            Dec(cont_ok as i64)
        );
        failures += 1;
    }
    if !contains(&tr[..tlen], b"NATIVEPTY-CHILD-GOT") {
        println!("NATIVEPTY-FAIL CHILD-GOT");
        failures += 1;
    } else {
        println!("NATIVEPTY-OK CHILD-GOT");
    }
    if child_exited && wifexited(child_status) && wexitstatus(child_status) == 42 {
        println!(
            "NATIVEPTY-OK HUP child_status={} exit=42",
            Hex(child_status as u64)
        );
    } else {
        println!(
            "NATIVEPTY-FAIL HUP exited={} status={}",
            Dec(child_exited as i64),
            Hex(child_status as u64)
        );
        failures += 1;
    }

    // A final tcgetpgrp after the child left: the pty is hung up and the
    // session association was cleared, so only report the raw value.
    let mut lastfg: u32 = 0;
    let lr = ioctl_ptr(slave as usize, TIOCGPGRP, &mut lastfg);
    println!("NATIVEPTY-INFO FINAL fg_ret={} fg={}", Dec(lr as i64), Dec(lastfg as i64));
    close(slave as usize);

    // Fatal default action: SIGTERM has no handler, so the child must die and
    // wait_status must encode WIFSIGNALED/WTERMSIG.
    let sleeper = spawn(b"/bin/sleepy", -1);
    if sleeper > 0 {
        let kr = kill_sig(sleeper as i32, SIGTERM);
        let mut st: u32 = 0;
        let r = wait_status(sleeper as usize, 0, &mut st);
        if kr == 0
            && r == sleeper
            && wifsignaled(st)
            && wtermsig(st) as usize == SIGTERM
        {
            println!(
                "NATIVEPTY-OK SIGTERM pid={} status={}",
                Dec(sleeper as i64),
                Hex(st as u64)
            );
        } else {
            println!(
                "NATIVEPTY-FAIL SIGTERM kill={} wait={} status={}",
                Dec(kr as i64),
                Dec(r as i64),
                Hex(st as u64)
            );
            failures += 1;
        }
    } else {
        println!("NATIVEPTY-FAIL SIGTERM spawn={}", Dec(sleeper as i64));
        failures += 1;
    }

    failures
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let failures = main_body();
    if failures == 0 {
        println!("NATIVEPTY-RESULT PASS");
        0
    } else {
        println!("NATIVEPTY-RESULT FAIL failures={}", Dec(failures as i64));
        1
    }
}
