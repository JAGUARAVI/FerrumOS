//! `pipeprobe`: native `spawn_ex` stdin/stdout pipe regression probe.
//!
//! It proves both halves of the `SYS_SPAWN_EX` descriptor contract:
//!
//!  * `SPAWN_F_EXPLICIT_STDIO` installs only the requested stdio descriptors,
//!    so a child that reads stdin to EOF observes EOF when the parent closes
//!    the write end (and its stdout pipe reports EOF after it exits);
//!  * plain `spawn_ex` still inherits the caller's descriptors, so the same
//!    child keeps an inherited copy of the stdin write end and cannot observe
//!    EOF.  That is the historical behaviour, and the reason pipe helpers
//!    must opt into explicit stdio.
//!
//! The password helper used by PolicyKit is the real-world case: it read the
//! password and then blocked forever because it also held the write end.
//!
//! Usage: pipeprobe            (parent; prints PIPEPROBE-* and exits 0)
//!        pipeprobe --child    (reads stdin to EOF, prints the byte count)

#![no_std]
#![no_main]

include!("../userlib.rs");

const BUF: usize = 64;

fn child() -> i32 {
    let mut buf = [0u8; BUF];
    let mut n = 0usize;
    loop {
        let r = read(0, &mut buf);
        if r < 0 {
            println!("PIPEPROBE-CHILD read-error={}", r);
            return 1;
        }
        if r == 0 {
            break;
        }
        n += r as usize;
    }
    println!("PIPEPROBE-CHILD-EOF n={}", n);
    0
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn spawn_child(stdin_fd: i32, stdout_fd: i32, flags: u32) -> isize {
    let argv: [&[u8]; 2] = [b"pipeprobe", b"--child"];
    spawn_ex_flags(b"/bin/pipeprobe", &argv, &[], stdin_fd as isize,
                   stdout_fd as isize, -1, flags)
}

fn main_parent() -> i32 {
    // 1. Explicit stdio: the child must see EOF on both pipes.
    let mut inp = [0i32; 2];
    let mut outp = [0i32; 2];
    if pipe(&mut inp) < 0 || pipe(&mut outp) < 0 {
        println!("PIPEPROBE-EXPLICIT result=pipe-fail");
        return 1;
    }
    let pid = spawn_child(inp[0], outp[1], SPAWN_F_EXPLICIT_STDIO);
    close(inp[0] as usize);
    close(outp[1] as usize);
    if pid <= 0 {
        println!("PIPEPROBE-EXPLICIT result=spawn-fail pid={}", pid);
        return 1;
    }
    let written = write_all(inp[1] as usize, b"ferrum");
    close(inp[1] as usize);
    let mut status = 0u32;
    let wr = wait_status(pid as usize, 0, &mut status);
    let mut got = [0u8; BUF];
    let mut n = 0usize;
    loop {
        let r = read(outp[0] as usize, &mut got[n..]);
        if r < 0 {
            break;
        }
        if r == 0 {
            break;
        }
        n += r as usize;
        if n >= got.len() {
            break;
        }
    }
    close(outp[0] as usize);
    let eof_seen = contains(&got[..n], b"PIPEPROBE-CHILD-EOF");
    if wr == pid as isize && wifexited(status) && wexitstatus(status) == 0
        && written == 6 && eof_seen
    {
        println!("PIPEPROBE-EXPLICIT result=ok child-status={} bytes={}", status, n);
    } else {
        println!("PIPEPROBE-EXPLICIT result=fail wait={} child-status={} written={} bytes={} eof={}",
                 wr, status, written, n, eof_seen as u8);
        return 1;
    }

    // 2. Legacy inheritance: the child keeps the write end, so it reads the
    //    six bytes and then blocks waiting for EOF.  Poll for a bounded time
    //    and kill it; a future change to inheritance is reported honestly.
    let mut lin = [0i32; 2];
    let mut lout = [0i32; 2];
    if pipe(&mut lin) < 0 || pipe(&mut lout) < 0 {
        println!("PIPEPROBE-LEGACY result=pipe-fail");
        return 1;
    }
    let lpid = spawn_child(lin[0], lout[1], 0);
    close(lin[0] as usize);
    close(lout[1] as usize);
    if lpid <= 0 {
        println!("PIPEPROBE-LEGACY result=spawn-fail pid={}", lpid);
        return 1;
    }
    let _ = write_all(lin[1] as usize, b"ferrum");
    close(lin[1] as usize);
    let mut blocked = true;
    for _ in 0..30 {
        let mut st = 0u32;
        let r = wait_status(lpid as usize, WNOHANG, &mut st);
        if r != 0 {
            blocked = false;
            break;
        }
        sleep(50);
    }
    let mut lstatus = 0u32;
    if blocked {
        kill(lpid as u32, 9);
    }
    let _ = wait_status(lpid as usize, 0, &mut lstatus);
    close(lout[0] as usize);
    println!("PIPEPROBE-LEGACY blocked={} child-status={}", blocked as u8, lstatus);
    println!("PIPEPROBE-DONE result=ok");
    0
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if unsafe { argv_get(argc, argv, 1) } == Some(b"--child".as_slice()) {
        return child();
    }
    main_parent()
}
