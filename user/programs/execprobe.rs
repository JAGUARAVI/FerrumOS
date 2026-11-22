// execprobe: native in-place exec gate.
//
// The probe first proves failure atomicity (a missing/invalid image leaves the
// pid and descriptors untouched), then execs /bin/shtool with a real argv/env
// and a non-CLOEXEC / CLOEXEC descriptor pair.  shtool verifies the state that
// survived the image swap and exits 0 only on a complete match.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn put_dec(buf: &mut [u8], mut v: usize) -> &[u8] {
    if v == 0 {
        buf[0] = b'0';
        return &buf[..1];
    }
    let mut n = 0usize;
    while v != 0 && n < buf.len() {
        buf[n] = b'0' + (v % 10) as u8;
        v /= 10;
        n += 1;
    }
    buf[..n].reverse();
    &buf[..n]
}

fn es(bytes: &[u8]) -> ExecString {
    ExecString {
        ptr: bytes.as_ptr() as usize,
        len: bytes.len(),
    }
}

fn fail(what: &[u8]) -> ! {
    write_all(2, b"EXECPROBE: FAIL ");
    write_all(2, what);
    write_all(2, b"\n");
    exit(1)
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let use_int80 = unsafe {
        argc > 1 && argv_get(argc, argv, 1).map(|a| a == b"int80").unwrap_or(false)
    };
    let do_exec = |path: &[u8], av: &[ExecString], ev: &[ExecString]| -> isize {
        if use_int80 {
            exec_int80(path, av, ev)
        } else {
            exec(path, av, ev)
        }
    };
    let pid = getpid() as usize;
    println!(
        "EXECPROBE: marker pid={} entry={}",
        Dec(pid as i64),
        if use_int80 { "int80" } else { "syscall" }
    );

    // Persist the expected pid so shtool can prove exec preserved it.
    let mut pidbuf = [0u8; 24];
    let pid_s = put_dec(&mut pidbuf, pid);
    let mut pidfile = [0u8; 24];
    let pid_len = pid_s.len();
    pidfile[..pid_len].copy_from_slice(pid_s);
    let pfd = open(b"/tmp/execprobe.pid", O_CREAT | O_TRUNC | O_RDWR);
    if pfd < 0 {
        fail(b"open pid");
    }
    if write_all(pfd as usize, &pidfile[..pid_len]) != pid_len {
        fail(b"write pid");
    }
    let _ = close(pfd as usize);

    // Non-CLOEXEC descriptor: must survive and keep its open-file offset.
    let keep = open(b"/tmp/execprobe.keep", O_CREAT | O_TRUNC | O_RDWR);
    if keep < 0 {
        fail(b"open keep");
    }
    if write_all(keep as usize, b"keepfd\n") != 7 {
        fail(b"write keep");
    }
    // CLOEXEC descriptor: must be closed by exec.
    let closed = open(
        b"/tmp/execprobe.closed",
        O_CREAT | O_TRUNC | O_WRONLY | O_CLOEXEC,
    );
    if closed < 0 {
        fail(b"open cloexec");
    }
    if write_all(closed as usize, b"closedfd\n") != 9 {
        fail(b"write cloexec");
    }

    // A readable, executable non-ELF reaches the loader and must still fail
    // without touching the live image.
    let nfd = open(
        b"/tmp/execprobe-notelf",
        O_CREAT | O_TRUNC | O_WRONLY,
    );
    if nfd < 0 {
        fail(b"open notelf");
    }
    if write_all(nfd as usize, b"not an ELF\n") != 11 {
        fail(b"write notelf");
    }
    let _ = close(nfd as usize);
    let _ = chmod(b"/tmp/execprobe-notelf", 0o755);

    // Failure atomicity: a missing image returns an error and changes nothing.
    let only = [es(b"execprobe")];
    let bad = do_exec(b"/bin/does-not-exist", &only, &[]);
    if bad >= 0 {
        fail(b"missing exec succeeded");
    }
    let bad2 = do_exec(b"/tmp/execprobe-notelf", &only, &[]);
    if bad2 >= 0 {
        fail(b"invalid ELF exec succeeded");
    }
    if getpid() as usize != pid {
        fail(b"pid changed after failed exec");
    }
    if lseek(keep as usize, 0, SEEK_SET) != 0 {
        fail(b"seek keep after failed exec");
    }
    let mut chk = [0u8; 16];
    let n = read(keep as usize, &mut chk);
    if n != 7 || &chk[..7] != b"keepfd\n" {
        fail(b"keep fd changed after failed exec");
    }
    if write(closed as usize, b"x") != 1 {
        fail(b"cloexec fd closed by failed exec");
    }
    println!(
        "EXECPROBE: failure ok missing={} invalid={} pid={}",
        Dec(bad as i64),
        Dec(bad2 as i64),
        Dec(pid as i64)
    );

    // Successful exec.  argv/env/fd numbers are verified by shtool.
    let mut keepbuf = [0u8; 24];
    let keep_s = put_dec(&mut keepbuf, keep as usize);
    let mut keep_copy = [0u8; 24];
    keep_copy[..keep_s.len()].copy_from_slice(keep_s);
    let keep_len = keep_s.len();

    let mut closedbuf = [0u8; 24];
    let closed_s = put_dec(&mut closedbuf, closed as usize);
    let mut closed_copy = [0u8; 24];
    closed_copy[..closed_s.len()].copy_from_slice(closed_s);
    let closed_len = closed_s.len();

    let mut pidarg = [0u8; 24];
    pidarg[..pid_len].copy_from_slice(&pidfile[..pid_len]);

    let argv = [
        es(b"shtool"),
        es(b"check"),
        es(&pidarg[..pid_len]),
        es(&keep_copy[..keep_len]),
        es(&closed_copy[..closed_len]),
        es(b"ferrum-exec-ok"),
    ];
    let envp = [
        es(b"EXECPROBE_TOKEN=ferrum-exec-ok"),
        es(b"PATH=/bin:/disk/bin"),
    ];
    println!("EXECPROBE: exec /bin/shtool pid={}", Dec(pid as i64));
    let r = do_exec(b"/bin/shtool", &argv, &envp);
    println!("EXECPROBE: exec returned {}", Dec(r as i64));
    1
}
