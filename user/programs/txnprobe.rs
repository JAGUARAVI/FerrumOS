// txnprobe: focused native probe for the SYS_FS_TXN grouped-commit path.
//
// It deliberately does not call fs_txn_end() in the exit/hold/crash modes:
// the kernel's task-exit and kill paths must publish the batch so a mount can
// never remain in group-commit mode.  A crash mode that is followed by a hard
// QEMU kill exercises the no-publication path instead; the previous superblock
// must still be the recovery target.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn dec(mut v: u64, out: &mut [u8]) -> usize {
    let mut tmp = [0u8; 20];
    let mut n = 0usize;
    if v == 0 {
        out[0] = b'0';
        return 1;
    }
    while v > 0 {
        tmp[n] = b'0' + (v % 10) as u8;
        v /= 10;
        n += 1;
    }
    for i in 0..n {
        out[i] = tmp[n - 1 - i];
    }
    n
}

fn build_path(dir: &[u8], name: &[u8], idx: Option<u64>, out: &mut [u8]) -> usize {
    let mut n = 0usize;
    out[..dir.len()].copy_from_slice(dir);
    n += dir.len();
    if out[n - 1] != b'/' {
        out[n] = b'/';
        n += 1;
    }
    out[n..n + name.len()].copy_from_slice(name);
    n += name.len();
    if let Some(v) = idx {
        out[n] = b'-';
        n += 1;
        n += dec(v, &mut out[n..]);
        out[n] = b'.';
        n += 1;
        out[n] = b'b';
        n += 1;
        out[n] = b'i';
        n += 1;
        out[n] = b'n';
        n += 1;
    }
    n
}

fn put_file(path: &[u8], seed: u8, len: usize) -> bool {
    let fd = open(path, O_CREAT | O_WRONLY | O_TRUNC);
    if fd < 0 {
        return false;
    }
    let mut buf = [0u8; 4096];
    for i in 0..buf.len() {
        buf[i] = seed.wrapping_add((i as u8).wrapping_mul(7));
    }
    let mut done = 0usize;
    while done < len {
        let n = write(fd as usize, &buf[..core::cmp::min(buf.len(), len - done)]);
        if n <= 0 {
            let _ = close(fd as usize);
            return false;
        }
        done += n as usize;
    }
    close(fd as usize) >= 0
}

fn usage() -> i32 {
    println!("txnprobe: usage: txnprobe baseline|exit|hold|crash DIR [COUNT]");
    println!("                   txnprobe begin");
    2
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mode = match unsafe { argv_get(argc, argv, 1) } {
        Some(v) => v,
        None => return usage(),
    };
    if mode == b"begin" {
        let r = fs_txn_begin();
        println!("TXNPROBE begin={}", Dec(r as i64));
        if r == 0 {
            let e = fs_txn_end();
            println!("TXNPROBE end={}", Dec(e as i64));
            if e != 0 {
                return 1;
            }
        }
        return 0;
    }
    let dir = match unsafe { argv_get(argc, argv, 2) } {
        Some(v) => v,
        None => return usage(),
    };
    let count = unsafe { argv_get(argc, argv, 3) }
        .map(|v| {
            let mut n = 0u64;
            for &b in v {
                if b.is_ascii_digit() {
                    n = n.saturating_mul(10).saturating_add((b - b'0') as u64);
                }
            }
            n
        })
        .unwrap_or(4);
    if mkdir(dir) < 0 && mkdir(b"/disk/txn") < 0 {
        // Existing directory is fine; a failure to create the fallback is not.
    }
    let mut path = [0u8; 512];
    if mode == b"baseline" {
        let n = build_path(dir, b"baseline.txt", None, &mut path);
        let ok = put_file(&path[..n], 0x5a, 512);
        println!("TXNPROBE BASELINE ok={}", if ok { 1 } else { 0 });
        return if ok { 0 } else { 1 };
    }
    let begin = fs_txn_begin();
    if begin != 0 {
        println!("TXNPROBE begin_error={}", Dec(begin as i64));
        return 1;
    }
    let mut i = 0u64;
    while i < count {
        let n = build_path(dir, b"staged", Some(i), &mut path);
        if !put_file(&path[..n], i as u8, 4096) {
            println!("TXNPROBE write_error index={}", Dec(i as i64));
            return 1;
        }
        i += 1;
    }
    if mode == b"exit" {
        println!("TXNPROBE EXIT wrote={}", Dec(count as i64));
        return 0;
    }
    if mode == b"hold" {
        println!("TXNPROBE HOLD pid={} wrote={}", Dec(getpid() as i64),
                 Dec(count as i64));
        loop {
            sleep(1000);
        }
    }
    if mode == b"crash" {
        println!("TXNPROBE CRASH-READY wrote={}", Dec(count as i64));
        loop {
            sleep(1000);
        }
    }
    println!("TXNPROBE unknown mode");
    2
}
