// shtool: small native helper used by the shell and exec regression suites.
//
// It is a normal native FerrumOS ELF (userlib, native syscall table), not a
// shell builtin.  The shell tests use it to prove argv/envp/fd inheritance and
// real pipelines between independently spawned processes.  `shtool check` is
// also the target of the native in-place exec probe: it verifies that pid,
// argv, envp and the descriptor table survived image replacement.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn read_all_stdin(out: &mut [u8]) -> usize {
    let mut n = 0usize;
    while n < out.len() {
        let r = read(0, &mut out[n..]);
        if r <= 0 {
            break;
        }
        n += r as usize;
    }
    n
}

fn mode_upper() -> i32 {
    let mut buf = [0u8; 512];
    loop {
        let n = read(0, &mut buf);
        if n < 0 {
            return 1;
        }
        if n == 0 {
            return 0;
        }
        let n = n as usize;
        for b in &mut buf[..n] {
            if b.is_ascii_lowercase() {
                *b = b.to_ascii_uppercase();
            }
        }
        if write_all(1, &buf[..n]) != n {
            return 1;
        }
    }
}

fn mode_cat() -> i32 {
    let mut buf = [0u8; 512];
    loop {
        let n = read(0, &mut buf);
        if n < 0 {
            return 1;
        }
        if n == 0 {
            return 0;
        }
        if write_all(1, &buf[..n as usize]) != n as usize {
            return 1;
        }
    }
}

fn mode_wc() -> i32 {
    let mut buf = [0u8; 512];
    let mut bytes = 0usize;
    let mut lines = 0usize;
    loop {
        let n = read(0, &mut buf);
        if n < 0 {
            return 1;
        }
        if n == 0 {
            break;
        }
        let n = n as usize;
        bytes += n;
        lines += buf[..n].iter().filter(|&&b| b == b'\n').count();
    }
    println!("{} {} {}", Dec(bytes as i64), Dec(lines as i64), Dec(0));
    0
}

fn parse_usize(s: &str) -> Option<usize> {
    if s.is_empty() || s.len() > 20 {
        return None;
    }
    let mut v = 0usize;
    for b in s.bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((b - b'0') as usize)?;
    }
    Some(v)
}

fn check_fail(what: &[u8]) -> i32 {
    write_all(1, b"SHTOOL: FAIL ");
    write_all(1, what);
    write_all(2, b"SHTOOL: FAIL ");
    write_all(2, what);
    write_all(2, b"\n");
    1
}

/// `shtool check PID KEEPFd CLOSEDFd TOKEN`: entered through `SYS_EXEC`.
fn mode_check(args: &[&str], n: usize) -> i32 {
    if n < 6 {
        return check_fail(b"argc");
    }
    let expect_pid = match parse_usize(args[2]) {
        Some(v) => v,
        None => return check_fail(b"argv[2]"),
    };
    let keep_fd = match parse_usize(args[3]) {
        Some(v) => v,
        None => return check_fail(b"argv[3]"),
    };
    let closed_fd = match parse_usize(args[4]) {
        Some(v) => v,
        None => return check_fail(b"argv[4]"),
    };
    if getpid() as usize != expect_pid {
        return check_fail(b"pid changed");
    }
    match env_lookup(b"EXECPROBE_TOKEN") {
        Some(v) if v == b"ferrum-exec-ok" => {}
        _ => return check_fail(b"env EXECPROBE_TOKEN"),
    }
    if args[5] != "ferrum-exec-ok" {
        return check_fail(b"argv[5]");
    }
    if lseek(keep_fd, 0, SEEK_SET) != 0 {
        return check_fail(b"lseek keep");
    }
    let mut buf = [0u8; 16];
    let got = read(keep_fd, &mut buf);
    if got != 7 || &buf[..7] != b"keepfd\n" {
        return check_fail(b"keep fd content");
    }
    if write(closed_fd, b"x") >= 0 {
        return check_fail(b"CLOEXEC fd still open");
    }
    println!(
        "SHTOOL: PASS pid={} argv env keepfd cloexec",
        Dec(expect_pid as i64)
    );
    0
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut args = [""; 16];
    let mut n = 0usize;
    for i in 0..argc.min(16) {
        if let Some(a) = unsafe { argv_get(argc, argv, i) } {
            if let Ok(s) = core::str::from_utf8(a) {
                args[n] = s;
                n += 1;
            }
        }
    }
    if n < 2 {
        eprintln!("shtool: usage: shtool MODE [args]");
        return 2;
    }
    match args[1] {
        "upper" => mode_upper(),
        "cat" => mode_cat(),
        "wc" => mode_wc(),
        "check" => mode_check(&args, n),
        "args" => {
            for (i, a) in args[..n].iter().enumerate() {
                println!("ARG[{}]={}", Dec(i as i64), a);
            }
            0
        }
        "env" => {
            let mut i = 0;
            while let Some(e) = env_get(i) {
                if let Ok(s) = core::str::from_utf8(e) {
                    println!("ENV {}", s);
                }
                i += 1;
            }
            0
        }
        "getenv" => {
            if n < 3 {
                return 2;
            }
            let want = args[2].as_bytes();
            if let Some(v) = env_lookup(want) {
                write_all(1, v);
                write_all(1, b"\n");
                return 0;
            }
            1
        }
        "pwd" => {
            if let Some(v) = env_lookup(b"PWD") {
                write_all(1, v);
                write_all(1, b"\n");
                return 0;
            }
            1
        }
        "emit" => {
            if n < 4 {
                return 2;
            }
            let count: usize = match parse_usize(args[2]) {
                Some(v) => v,
                None => return 2,
            };
            for _ in 0..count {
                println!("{}", args[3]);
            }
            0
        }
        "stderr" => {
            if n >= 3 {
                write_all(2, args[2].as_bytes());
                write_all(2, b"\n");
            }
            0
        }
        "exit" => {
            if n >= 3 {
                parse_usize(args[2]).map(|v| (v & 0xff) as i32).unwrap_or(2)
            } else {
                2
            }
        }
        "readbyte" => {
            let mut b = [0u8; 1];
            let r = read(0, &mut b);
            if r == 1 {
                write_all(1, &b);
                write_all(1, b"\n");
                0
            } else {
                1
            }
        }
        other => {
            eprintln!("shtool: unknown mode {}", other);
            2
        }
    }
}
