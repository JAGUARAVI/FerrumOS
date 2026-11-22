// shtool: small native helper used by the shell regression suite.
//
// It is a normal native FerrumOS ELF (userlib, native syscall table), not a
// shell builtin.  The shell tests use it to prove argv/envp/fd inheritance and
// real pipelines between independently spawned processes.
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
            let mut i = 0;
            while let Some(e) = env_get(i) {
                if e.len() > want.len() && e[want.len()] == b'=' && &e[..want.len()] == want {
                    write_all(1, &e[want.len() + 1..]);
                    write_all(1, b"\n");
                    return 0;
                }
                i += 1;
            }
            1
        }
        "pwd" => {
            let mut i = 0;
            while let Some(e) = env_get(i) {
                if e.starts_with(b"PWD=") {
                    write_all(1, &e[4..]);
                    write_all(1, b"\n");
                    return 0;
                }
                i += 1;
            }
            1
        }
        "emit" => {
            if n < 4 {
                return 2;
            }
            let count: usize = match args[2].parse() {
                Ok(v) => v,
                Err(_) => return 2,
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
                args[2].parse::<i32>().unwrap_or(2) & 0xff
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
