// tuiprobe: drive /bin/htop and /bin/flex through real PTYs.
//
// The serial console is not a termios terminal, so a full-screen program can
// only be verified from a native terminal emulator.  This probe allocates a
// PTY, spawns the TUI on the slave, waits for its first frame, sends real key
// bytes, checks that q exits 0, and checks that the exact initial termios is
// restored.  It prints TUI-OK/TUI-FAIL lines and a TUI-RESULT summary.

#![no_std]
#![no_main]

include!("../userlib.rs");

const OUT_MAX: usize = 131072;
static mut TRANSCRIPT: [u8; OUT_MAX] = [0; OUT_MAX];
static mut TLEN: usize = 0;

const TOOL_ENV: [&[u8]; 4] = [
    b"PATH=/bin:/disk/bin",
    b"HOME=/tmp",
    b"TERM=xterm",
    b"TZ=UTC",
];

fn tlen() -> usize { unsafe { TLEN } }
fn treset() { unsafe { TLEN = 0 }; }

fn tappend(data: &[u8]) {
    unsafe {
        let n = TLEN;
        if n >= OUT_MAX { return; }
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

fn pump(master: usize) {
    let mut buf = [0u8; 4096];
    loop {
        let n = read(master, &mut buf);
        if n > 0 {
            let n = n as usize;
            tappend(&buf[..n]);
            write_all(1, &buf[..n]);
            continue;
        }
        if n == EINTR { continue; }
        break;
    }
}

fn wait_needle(master: usize, from: usize, needle: &[u8], timeout_ms: u32) -> bool {
    let mut waited = 0u32;
    loop {
        pump(master);
        if find_from(tslice(), needle, from).is_some() {
            return true;
        }
        if waited >= timeout_ms { return false; }
        sleep(20);
        waited += 20;
    }
}

fn send_bytes(master: usize, s: &[u8]) {
    write_all(master, s);
}

fn alloc_pty() -> Option<(usize, isize)> {
    let master = open(b"/dev/ptmx", O_RDWR | O_NOCTTY | O_NONBLOCK);
    if master < 0 { return None; }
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
    let ws = Winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 };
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
    let (master, slave) = alloc_pty()?;
    let mut initial = Termios::zeroed();
    if ioctl_ptr(master, TCGETS, &mut initial) < 0 {
        let _ = close(master);
        let _ = close(slave as usize);
        return None;
    }
    let argv: [&[u8]; 1] = [b"tui"];
    let pid = spawn_ex(path, &argv, &TOOL_ENV, slave, slave, slave);
    let _ = close(slave as usize);
    if pid <= 0 {
        let _ = close(master);
        return None;
    }
    Some(Tui { master, pid: pid as u32, initial })
}

fn termios_same(a: &Termios, b: &Termios) -> bool {
    a.iflag == b.iflag && a.oflag == b.oflag && a.cflag == b.cflag
        && a.lflag == b.lflag && a.line == b.line && a.cc == b.cc
}

fn termios_restored(t: &Tui) -> bool {
    let mut now = Termios::zeroed();
    ioctl_ptr(t.master, TCGETS, &mut now) == 0 && termios_same(&t.initial, &now)
}

fn wait_exit(t: &Tui, timeout_ms: u32) -> i32 {
    let mut status = 0u32;
    let mut waited = 0u32;
    loop {
        let r = wait_status(t.pid as usize, WNOHANG, &mut status);
        if r == t.pid as isize {
            if wifexited(status) { return wexitstatus(status) as i32; }
            if wifsignaled(status) { return 128 + wtermsig(status) as i32; }
            return -1;
        }
        pump(t.master);
        if waited >= timeout_ms { return -1; }
        sleep(20);
        waited += 20;
    }
}

fn marker(name: &[u8], ok: bool) {
    print!("TUI-");
    if ok { print!("OK "); } else { print!("FAIL "); }
    write_all(1, name);
    println!("");
}

fn htop_test() -> bool {
    let t = match spawn_tui(b"/bin/htop") {
        Some(t) => t,
        None => { marker(b"HTOP-SPAWN", false); return false; }
    };
    let ready = wait_needle(t.master, 0, b"FERRUMOS htop", 60000);
    let table = wait_needle(t.master, 0, b"COMMAND", 30000);
    let sched = wait_needle(t.master, 0, b"Sched", 30000);
    sleep(1100);
    pump(t.master);
    send_bytes(t.master, b"s");
    sleep(200);
    pump(t.master);
    send_bytes(t.master, b"q");
    let status = wait_exit(&t, 20000);
    let restored = termios_restored(&t);
    let _ = close(t.master);
    marker(b"HTOP-READY", ready);
    marker(b"HTOP-TABLE", table);
    marker(b"HTOP-SCHED", sched);
    marker(b"HTOP-QUIT", status == 0 && restored);
    ready && table && sched && status == 0 && restored
}

fn flex_test() -> bool {
    let t = match spawn_tui(b"/bin/flex") {
        Some(t) => t,
        None => { marker(b"FLEX-SPAWN", false); return false; }
    };
    let ready = wait_needle(t.master, 0, b"FLEX // FERRUMOS", 60000);
    let art = wait_needle(t.master, 0, b"#####", 30000);
    let panel = wait_needle(t.master, 0, b"MEM", 30000);
    sleep(700);
    pump(t.master);
    send_bytes(t.master, b"g");
    sleep(250);
    pump(t.master);
    send_bytes(t.master, b" ");
    sleep(200);
    pump(t.master);
    send_bytes(t.master, b"q");
    let status = wait_exit(&t, 20000);
    let restored = termios_restored(&t);
    let _ = close(t.master);
    marker(b"FLEX-READY", ready);
    marker(b"FLEX-ART", art);
    marker(b"FLEX-PANEL", panel);
    marker(b"FLEX-QUIT", status == 0 && restored);
    ready && art && panel && status == 0 && restored
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let a = htop_test();
    let b = flex_test();
    if a && b {
        println!("TUI-RESULT PASS");
        0
    } else {
        println!("TUI-RESULT FAIL");
        1
    }
}
