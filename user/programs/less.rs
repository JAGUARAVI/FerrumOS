// less: a small forward-only pager for files or piped stdin.
//
// It pages one newline-terminated line per terminal row (long wrapped lines
// therefore occupy the terminal without advancing the page counter), prompts
// with `--More--`, and accepts space (next page), enter (one line) and q
// (quit).  When stdin is a pipe and a controlling terminal exists, keys are
// read from /dev/tty; otherwise content is streamed unpaged.  The saved
// termios is restored on EOF, q and fatal-signal paths.
//
// Not a less(1) replacement: no backward paging, search, filtering, -S,
// horizontal scrolling or alternate-screen handling.
#![no_std]
#![no_main]

include!("../userlib.rs");

const MAX_FILES: usize = 16;

static mut SAVED: Termios = Termios::zeroed();
static mut SAVED_OK: bool = false;
static mut KEYFD: usize = 0;
static mut ROWS: usize = 24;

fn save_termios(fd: usize) -> Option<Termios> {
    let mut cur = Termios::zeroed();
    if ioctl_ptr(fd, TCGETS, &mut cur) < 0 {
        return None;
    }
    Some(cur)
}

fn enter_raw(fd: usize) -> Option<Termios> {
    let cur = save_termios(fd)?;
    unsafe {
        SAVED = cur;
        SAVED_OK = true;
        KEYFD = fd;
    }
    let _ = signal(SIGINT, on_signal as *const () as usize);
    let _ = signal(SIGQUIT, on_signal as *const () as usize);
    let _ = signal(SIGTERM, on_signal as *const () as usize);
    let _ = signal(SIGHUP, on_signal as *const () as usize);
    let mut raw = cur;
    raw.lflag &= !(ICANON | ECHO);
    raw.lflag |= ISIG;
    if ioctl_ptr_const(fd, TCSETS, &raw) < 0 {
        return None;
    }
    Some(cur)
}

fn restore() {
    unsafe {
        if SAVED_OK {
            let t = core::ptr::addr_of!(SAVED) as *const Termios;
            let _ = ioctl(KEYFD, TCSETS, t as usize);
            SAVED_OK = false;
        }
    }
}

extern "C" fn on_signal(sig: usize) {
    unsafe { SAVED_OK = true };
    restore();
    let _ = write(1, b"\n");
    exit(128 + sig);
}

fn query_rows() -> usize {
    let mut ws = Winsize::zeroed();
    if ioctl_ptr(1, TIOCGWINSZ, &mut ws) == 0 && ws.ws_row > 0 {
        return (ws.ws_row as usize).clamp(4, 100);
    }
    24
}

fn is_tty(fd: usize) -> bool {
    let mut t = Termios::zeroed();
    ioctl_ptr(fd, TCGETS, &mut t) == 0
}

fn read_key(fd: usize) -> Option<u8> {
    loop {
        let mut b = [0u8; 1];
        let n = read(fd, &mut b);
        if n == 1 {
            return Some(b[0]);
        }
        if n == EINTR {
            continue;
        }
        if n == EAGAIN {
            sleep(5);
            continue;
        }
        return None;
    }
}

enum Prompt {
    NextPage,
    NextLine,
    Quit,
}

/// Show the page prompt and classify the key.
fn more_prompt(keyfd: usize) -> Prompt {
    loop {
        write_all(1, b"--More-- (space next, enter line, q quit)");
        let k = match read_key(keyfd) {
            Some(k) => k,
            None => return Prompt::Quit,
        };
        write_all(1, b"\r\x1b[K");
        match k {
            b'q' | b'Q' | 0x03 | 0x04 => return Prompt::Quit,
            b' ' | b'f' | b'F' => return Prompt::NextPage,
            b'\r' | b'\n' => return Prompt::NextLine,
            _ => continue,
        }
    }
}

/// Stream `fd` to stdout.  Returns (ok, quit-early).
fn page_fd(fd: usize, keyfd: Option<usize>, paged: bool) -> (bool, bool) {
    let rows = unsafe { ROWS };
    let page = rows.saturating_sub(1).max(1);
    let mut lines = 0usize;
    let mut buf = [0u8; 4096];
    let mut last_nl = true;
    loop {
        let n = read(fd, &mut buf);
        if n == EINTR {
            continue;
        }
        if n < 0 {
            return (false, false);
        }
        if n == 0 {
            break;
        }
        let n = n as usize;
        let mut start = 0usize;
        for i in 0..n {
            if buf[i] != b'\n' {
                continue;
            }
            lines += 1;
            last_nl = true;
            if paged && lines >= page {
                write_all(1, &buf[start..=i]);
                start = i + 1;
                lines = 0;
                let fd_key = match keyfd {
                    Some(k) => k,
                    None => {
                        // Cannot ask for a key: degrade to an unbounded stream.
                        continue;
                    }
                };
                match more_prompt(fd_key) {
                    Prompt::Quit => {
                        write_all(1, &buf[start..n]);
                        if !last_nl {
                            write_all(1, b"\n");
                        }
                        return (true, true);
                    }
                    Prompt::NextPage => {}
                    // One more line: the next newline re-enters the prompt.
                    Prompt::NextLine => {
                        lines = page.saturating_sub(1);
                    }
                }
            } else {
                last_nl = buf[i] == b'\n';
            }
        }
        if start < n {
            write_all(1, &buf[start..n]);
            last_nl = buf[n - 1] == b'\n';
        }
    }
    if !last_nl {
        write_all(1, b"\n");
    }
    (true, false)
}

fn stream_plain(fd: usize) -> bool {
    let mut buf = [0u8; 4096];
    loop {
        let n = read(fd, &mut buf);
        if n == EINTR {
            continue;
        }
        if n <= 0 {
            return n == 0;
        }
        write_all(1, &buf[..n as usize]);
    }
}

fn usage() {
    println!("usage: less [FILE...]");
    println!("  pages files or piped stdin, one terminal row per line");
    println!("  space = next page, enter = next line, q = quit");
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut files: [&[u8]; MAX_FILES] = [b""; MAX_FILES];
    let mut nfiles = 0usize;
    let mut only_paths = false;
    for i in 1..argc {
        let Some(arg) = (unsafe { argv_get(argc, argv, i) }) else { continue };
        if !only_paths && arg == b"--" {
            only_paths = true;
            continue;
        }
        if !only_paths && arg.len() > 1 && arg[0] == b'-' {
            match arg {
                b"-h" | b"--help" => {
                    usage();
                    return 0;
                }
                b"-" => {
                    // Explicit stdin marker: an empty path is handled like
                    // no-file stdin below, so store an empty entry.
                }
                _ => {
                    usage();
                    return 2;
                }
            }
        }
        if nfiles >= MAX_FILES {
            println!("less: too many files");
            return 2;
        }
        files[nfiles] = arg;
        nfiles += 1;
    }

    let out_tty = is_tty(1);
    // Keys come from stdin when it is a terminal, otherwise from /dev/tty.
    let mut keyfd = if is_tty(0) {
        Some(0usize)
    } else {
        let fd = open(b"/dev/tty", O_RDWR | O_NOCTTY);
        if fd >= 0 {
            Some(fd as usize)
        } else {
            None
        }
    };
    let paged = out_tty && keyfd.is_some();
    if paged {
        let fd = keyfd.unwrap();
        if enter_raw(fd).is_none() {
            keyfd = None;
        }
    }
    unsafe { ROWS = query_rows() };

    let mut status = 0;
    if nfiles == 0 {
        if is_tty(0) {
            if paged {
                restore();
            }
            println!("less: no input (stdin is a terminal)");
            return 2;
        }
        let (ok, quit) = if paged {
            page_fd(0, keyfd, true)
        } else {
            (stream_plain(0), false)
        };
        if !ok {
            status = 1;
        }
        let _ = quit;
    } else {
        for (idx, path) in files[..nfiles].iter().enumerate() {
            let path = *path;
            if path.is_empty() {
                if is_tty(0) {
                    status = 1;
                    continue;
                }
                let (ok, _) = if paged {
                    page_fd(0, keyfd, true)
                } else {
                    (stream_plain(0), false)
                };
                if !ok {
                    status = 1;
                }
                continue;
            }
            let fd = open(path, O_RDONLY | O_NOFOLLOW);
            if fd < 0 {
                write_all(2, b"less: ");
                write_all(2, path);
                write_all(2, b": cannot open\n");
                status = 1;
                continue;
            }
            let fd = fd as usize;
            if nfiles > 1 && paged {
                write_all(1, b"==> ");
                write_all(1, path);
                write_all(1, b" <==\n");
            }
            let (ok, quit) = if paged {
                page_fd(fd, keyfd, true)
            } else {
                (stream_plain(fd), false)
            };
            let _ = close(fd);
            if !ok {
                status = 1;
            }
            let _ = idx;
            if quit {
                break;
            }
        }
    }

    // Restore the line discipline before closing a /dev/tty key descriptor.
    restore();
    if paged {
        if let Some(fd) = keyfd {
            if fd != 0 {
                let _ = close(fd);
            }
        }
    }
    status
}
