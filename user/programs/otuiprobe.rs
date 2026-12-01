// otuiprobe: drive the optional Linux-ABI OpenTUI flex through a real PTY.
//
// The shipping flex is the native /bin/flex.  This probe exists for the
// separate OpenTUI experiment: it allocates /dev/ptmx, spawns the Linux-ABI
// `/disk/bin/flex-opentui` with the slave on all three stdio descriptors,
// waits for a real rendered frame, sends real key bytes, checks that `q`
// exits 0, and checks that the exact initial termios was restored.
//
// The child is an ordinary Linux task created through SYS_SPAWN_LINUX, the
// same bridge the desktop terminal and `linux` shell command use.  No kernel
// change is required.
#![no_std]
#![no_main]

include!("../userlib.rs");

const OUT_MAX: usize = 262144;
static mut TRANSCRIPT: [u8; OUT_MAX] = [0; OUT_MAX];
static mut TLEN: usize = 0;

fn treset() {
    unsafe { TLEN = 0 };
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

fn tslice() -> &'static [u8] {
    unsafe {
        core::slice::from_raw_parts(
            core::ptr::addr_of!(TRANSCRIPT) as *const u8,
            TLEN,
        )
    }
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

fn pump(master: usize) {
    let mut buf = [0u8; 4096];
    loop {
        let n = read(master, &mut buf);
        if n > 0 {
            let n = n as usize;
            tappend(&buf[..n]);
            continue;
        }
        if n == EINTR {
            continue;
        }
        break;
    }
}

fn pump_for(master: usize, ms: u32) {
    let mut waited = 0u32;
    while waited < ms {
        pump(master);
        sleep(20);
        waited += 20;
    }
    pump(master);
}

fn wait_needle(master: usize, from: usize, needle: &[u8], timeout_ms: u32) -> bool {
    let mut waited = 0u32;
    loop {
        pump(master);
        if find_from(tslice(), needle, from).is_some() {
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
        if waited >= 10_000 {
            return;
        }
        sleep(10);
        waited += 10;
    }
}

fn alloc_pty(rows: u16, cols: u16) -> Option<(usize, isize)> {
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
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let _ = ioctl_ptr_const(master, TIOCSWINSZ, &ws);
    Some((master, slave))
}

struct Tui {
    master: usize,
    pid: u32,
    initial: Termios,
}

fn spawn_tui(path: &[u8]) -> Option<Tui> {
    treset();
    let (master, slave) = alloc_pty(32, 100)?;
    let mut initial = Termios::zeroed();
    if ioctl_ptr(master, TCGETS, &mut initial) < 0 {
        let _ = close(master);
        let _ = close(slave as usize);
        return None;
    }
    let argv: [ExecString; 1] = [es(b"flex-opentui")];
    let env: [ExecString; 6] = [
        es(b"PATH=/bin:/disk/bin"),
        es(b"HOME=/tmp"),
        es(b"TERM=xterm-256color"),
        es(b"COLORTERM=truecolor"),
        es(b"LANG=C.UTF-8"),
        es(b"TZ=UTC"),
    ];
    let pid = spawn_linux(
        path,
        &argv,
        &env,
        slave as i32,
        slave as i32,
        slave as i32,
    );
    let _ = close(slave as usize);
    if pid <= 0 {
        let _ = close(master);
        return None;
    }
    Some(Tui {
        master,
        pid: pid as u32,
        initial,
    })
}

fn es(s: &[u8]) -> ExecString {
    ExecString {
        ptr: s.as_ptr() as usize,
        len: s.len(),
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

fn termios_restored(t: &Tui) -> bool {
    let mut now = Termios::zeroed();
    ioctl_ptr(t.master, TCGETS, &mut now) == 0 && termios_same(&t.initial, &now)
}

fn termios_raw(t: &Tui) -> bool {
    let mut now = Termios::zeroed();
    ioctl_ptr(t.master, TCGETS, &mut now) == 0 && now.lflag & (ICANON | ECHO | ISIG) == 0
}

/// Current scheduler state of `pid` from SYS_PS, or None if it is gone.
fn task_state(pid: u32) -> Option<u8> {
    let mut tasks = [PsEntry::zeroed(); 128];
    let n = ps(&mut tasks);
    if n <= 0 {
        return None;
    }
    for e in &tasks[..(n as usize).min(tasks.len())] {
        if e.pid == pid {
            return Some(e.state);
        }
    }
    None
}

/// Wait for the Linux child to become a zombie, then reap it from this
/// (process-leader) thread.  wait_status(2) deliberately rejects Linux
/// children, and wait(2) from a native *thread* would never be woken because
/// the kernel wakes the process leader on child exit; the PTY/termios state
/// tells us when the app has left its raw screen, and SYS_PS distinguishes a
/// zombie from a process that restored the terminal and then hung.
fn wait_exit(t: &Tui, timeout_ms: u32) -> i32 {
    let mut waited = 0u32;
    loop {
        pump(t.master);
        let st = task_state(t.pid);
        let restored = termios_restored(t);
        if restored && (st.is_none() || st == Some(5)) {
            return wait(t.pid) as i32;
        }
        if waited >= timeout_ms {
            let _ = kill(t.pid, 9);
            pump_for(t.master, 200);
            return -1;
        }
        sleep(20);
        waited += 20;
    }
}

fn marker(name: &[u8], ok: bool) {
    print!("OTUI-");
    if ok {
        print!("OK ");
    } else {
        print!("FAIL ");
    }
    write_all(1, name);
    println!("");
}

/// Print a best-effort printable view of the PTY transcript.  The serial
/// console interprets ANSI itself, so dumping raw escape sequences would lose
/// the screen text; drop CSI/OSC/control bytes and keep the readable cells.
fn dump_transcript() {
    println!("OTUI-TRANSCRIPT-BEGIN");
    let hay = tslice();
    let mut state = 0u8; // 0 normal, 1 ESC, 2 CSI, 3 OSC
    let mut one = [0u8; 1];
    for &b in hay {
        match state {
            0 if b == 0x1b => state = 1,
            0 if b == b'\n' || b == b'\r' || (0x20..0x7f).contains(&b) => {
                one[0] = b;
                write_all(1, &one);
            }
            0 => {}
            1 => {
                state = if b == b'[' {
                    2
                } else if b == b']' {
                    3
                } else {
                    0
                };
            }
            2 => {
                if (0x40..=0x7e).contains(&b) {
                    state = 0;
                }
            }
            3 => {
                if b == 0x07 || b == 0x1b {
                    state = 0;
                }
            }
            _ => state = 0,
        }
    }
    println!("");
    println!("OTUI-TRANSCRIPT-END");
}

fn main() -> i32 {
    let started = uptime();
    let t = match spawn_tui(b"/disk/bin/flex-opentui") {
        Some(t) => t,
        None => {
            marker(b"SPAWN", false);
            return 1;
        }
    };
    let ready = wait_needle(t.master, 0, b"OPENTUI // FERRUMOS", 240000);
    let ready_ms = uptime().saturating_sub(started);
    let art = wait_needle(t.master, 0, b"S Y S T E M   O N L I N E", 60000);
    let panel = wait_needle(t.master, 0, b"MEM", 30000);
    let network = wait_needle(t.master, 0, b"IFACE", 30000);
    let health = wait_needle(t.master, 0, b"HEALTH  ", 30000);
    // Keep draining the PTY: a paused reader lets a full output buffer
    // block the child before it can read a key.
    let raw = termios_raw(&t);
    pump_for(t.master, 900);
    send_bytes(t.master, b"g");
    pump_for(t.master, 300);
    send_bytes(t.master, b" ");
    pump_for(t.master, 300);
    send_bytes(t.master, b"q");
    let status = wait_exit(&t, 60000);
    let restored = termios_restored(&t);
    let _ = close(t.master);
    println!("OTUI-TIMING ready_ms={}", ready_ms);
    println!(
        "OTUI-INFO raw={} ready_ms={} exit={} restored={} transcript={}",
        raw,
        ready_ms,
        status,
        restored,
        tslice().len()
    );
    marker(b"RAW", raw);
    marker(b"READY", ready);
    marker(b"ART", art);
    marker(b"PANEL", panel);
    marker(b"NET", network);
    marker(b"HEALTH", health);
    marker(b"QUIT", status == 0 && restored);
    if !(raw && ready && art && panel && network && health && status == 0 && restored) {
        dump_transcript();
    }
    if raw && ready && art && panel && network && health && status == 0 && restored {
        println!("OTUI-RESULT PASS");
        0
    } else {
        println!("OTUI-RESULT FAIL");
        1
    }
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    main()
}
