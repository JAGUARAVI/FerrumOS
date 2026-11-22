// linuxspawn: native -> Linux ABI spawn bridge gate.
//
// A native FerrumOS process creates Linux children (static glibc, the static
// fixture, and dynamic dash through ld.so), gives them explicit stdin/stdout
// pipes, waits for their status and reads the captured output.  It also kills
// a long-running Linux child and proves wait() reaps it.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn es(bytes: &[u8]) -> ExecString {
    ExecString {
        ptr: bytes.as_ptr() as usize,
        len: bytes.len(),
    }
}

fn put_dec(buf: &mut [u8], mut v: usize) -> usize {
    if v == 0 {
        buf[0] = b'0';
        return 1;
    }
    let mut n = 0usize;
    while v != 0 && n < buf.len() {
        buf[n] = b'0' + (v % 10) as u8;
        v /= 10;
        n += 1;
    }
    buf[..n].reverse();
    n
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || hay.len() < needle.len() {
        return needle.is_empty();
    }
    hay.windows(needle.len()).any(|w| w == needle)
}

fn read_all(fd: i32, out: &mut [u8]) -> usize {
    let mut n = 0usize;
    loop {
        if n >= out.len() {
            break;
        }
        let r = read(fd as usize, &mut out[n..]);
        if r <= 0 {
            break;
        }
        n += r as usize;
    }
    n
}

fn fail(what: &[u8]) -> ! {
    write_all(2, b"LINUXSPAWN: FAIL ");
    write_all(2, what);
    write_all(2, b"\n");
    exit(1)
}

fn close_fd(fd: i32) {
    if fd >= 0 {
        let _ = close(fd as usize);
    }
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    println!("LINUXSPAWN: start pid={}", Dec(getpid() as i64));

    // ---- static glibc child with explicit stdin/stdout and an extra pipe ----
    let mut stdin_pipe = [0i32; 2];
    let mut stdout_pipe = [0i32; 2];
    let mut extra_pipe = [0i32; 2];
    if pipe(&mut stdin_pipe) < 0 || pipe(&mut stdout_pipe) < 0 || pipe(&mut extra_pipe) < 0 {
        fail(b"pipe");
    }
    let mut fd_buf = [0u8; 24];
    let fd_len = put_dec(&mut fd_buf, extra_pipe[1] as usize);
    let argv = [
        es(b"linux-child"),
        es(&fd_buf[..fd_len]),
    ];
    let envp = [es(b"NL_TOKEN=ferrum-native-linux-ok")];
    let pid = spawn_linux(
        b"/disk/bin/linux-child",
        &argv,
        &envp,
        stdin_pipe[0],
        stdout_pipe[1],
        stdout_pipe[1],
    );
    if pid < 0 {
        fail(b"spawn linux-child");
    }
    // Parent-side ends: the child owns duplicate references.
    close_fd(stdin_pipe[0]);
    close_fd(stdout_pipe[1]);
    close_fd(extra_pipe[1]);
    let _ = write(stdin_pipe[1] as usize, b"stdin-data\n");
    close_fd(stdin_pipe[1]);

    let status = wait(pid as u32);
    let mut out = [0u8; 8192];
    let n = read_all(stdout_pipe[0], &mut out);
    let mut extra = [0u8; 256];
    let en = read_all(extra_pipe[0], &mut extra);
    close_fd(stdout_pipe[0]);
    close_fd(extra_pipe[0]);
    let output = &out[..n];
    if status != 7 {
        println!("LINUXSPAWN: child status {}", Dec(status as i64));
        fail(b"static child status");
    }
    for marker in [
        b"LINUX-CHILD: hello".as_slice(),
        b"LINUX-CHILD: env=ferrum-native-linux-ok".as_slice(),
        b"LINUX-CHILD: stdin=stdin-data".as_slice(),
        b"LINUX-CHILD: file ok".as_slice(),
    ] {
        if !contains(output, marker) {
            write_all(2, b"LINUXSPAWN: missing marker ");
            write_all(2, marker);
            write_all(2, b"\n");
            fail(b"static child output");
        }
    }
    if !contains(&extra[..en], b"EXTRA-PIPE-OK") {
        fail(b"extra inherited pipe");
    }
    println!(
        "LINUXSPAWN: static child ok pid={} status={} bytes={}",
        Dec(pid as i64),
        Dec(status as i64),
        Dec(n as i64)
    );

    // ---- compat/artifacts/linux-hello static fixture ----
    let mut hello_pipe = [0i32; 2];
    if pipe(&mut hello_pipe) < 0 {
        fail(b"pipe hello");
    }
    let hpid = spawn_linux(
        b"/disk/bin/linux-hello",
        &[es(b"linux-hello")],
        &[],
        -1,
        hello_pipe[1],
        hello_pipe[1],
    );
    if hpid < 0 {
        fail(b"spawn linux-hello");
    }
    close_fd(hello_pipe[1]);
    let hstatus = wait(hpid as u32);
    let mut hout = [0u8; 4096];
    let hn = read_all(hello_pipe[0], &mut hout);
    close_fd(hello_pipe[0]);
    if hstatus != 0 || !contains(&hout[..hn], b"FerrumOS") {
        fail(b"linux-hello");
    }
    println!("LINUXSPAWN: static fixture ok status=0 bytes={}", Dec(hn as i64));

    // ---- dynamic dash through the in-tree ld.so ----
    let mut dash_pipe = [0i32; 2];
    if pipe(&mut dash_pipe) < 0 {
        fail(b"pipe dash");
    }
    let script = b"echo DASH-CHILD-OK; printf 'dash-file\\n' > /tmp/native-linux-dash.txt; read line < /tmp/native-linux-dash.txt; echo $line; exit 0";
    let dash_argv = [es(b"dash"), es(b"-c"), es(script)];
    let dash_env = [
        es(b"LD_LIBRARY_PATH=/disk/lib:/disk/lib64"),
        es(b"PATH=/disk/bin:/bin"),
    ];
    let dpid = spawn_linux(
        b"/disk/bin/dash",
        &dash_argv,
        &dash_env,
        -1,
        dash_pipe[1],
        dash_pipe[1],
    );
    if dpid < 0 {
        fail(b"spawn dash");
    }
    close_fd(dash_pipe[1]);
    let dstatus = wait(dpid as u32);
    let mut dout = [0u8; 8192];
    let dn = read_all(dash_pipe[0], &mut dout);
    close_fd(dash_pipe[0]);
    if dstatus != 0
        || !contains(&dout[..dn], b"DASH-CHILD-OK")
        || !contains(&dout[..dn], b"dash-file")
    {
        write_all(2, &dout[..dn]);
        fail(b"dynamic dash");
    }
    println!("LINUXSPAWN: dynamic dash ok status=0 bytes={}", Dec(dn as i64));

    // ---- kill + wait a long-running Linux child ----
    let spid = spawn_linux(
        b"/disk/bin/linux-sleep",
        &[es(b"linux-sleep")],
        &[],
        -1,
        -1,
        -1,
    );
    if spid < 0 {
        fail(b"spawn sleep");
    }
    let _ = sleep(300);
    if kill(spid as u32, 9) != 0 {
        fail(b"kill linux child");
    }
    let kstatus = wait(spid as u32);
    if kstatus != 9 {
        println!("LINUXSPAWN: killed child status {}", Dec(kstatus as i64));
        fail(b"killed child status");
    }
    println!("LINUXSPAWN: kill+wait ok status=9");

    println!("LINUXSPAWN: PASS");
    0
}
