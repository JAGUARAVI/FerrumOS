// fsprobe: exercises the native file API (open flags, write/read, seek,
// fstat, ftruncate, rmdir, chmod/chown, links, symlinks and readlink).
#![no_std]
#![no_main]

include!("../userlib.rs");

static mut BUF: [u8; 64] = [0; 64];

fn zero_stat() -> FsStat {
    FsStat { size: 0, kind: 2, _pad: 0 }
}

fn fail(what: &str, r: isize) -> i32 {
    print!("NATIVEFS-FAIL ");
    write_all(1, what.as_bytes());
    println!(" ({})", Dec(r as i64));
    1
}

fn read_file(path: &[u8], out: &mut [u8]) -> isize {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return fd;
    }
    let fd = fd as usize;
    let n = read(fd, out);
    let _ = close(fd);
    n
}

fn expect_file(path: &[u8], want: &[u8]) -> bool {
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(BUF) };
    let n = read_file(path, &mut buf[..want.len()]);
    if n < 0 {
        fail("read", n);
        return false;
    }
    if n as usize != want.len() || &buf[..want.len()] != want {
        fail("content", n);
        return false;
    }
    true
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let base = b"/tmp/nativefs";
    let a = b"/tmp/nativefs/a";
    let b = b"/tmp/nativefs/b";
    let c = b"/tmp/nativefs/c";

    // Best-effort cleanup so a rerun is idempotent.
    let _ = unlink(c);
    let _ = unlink(b);
    let _ = unlink(a);
    let _ = rmdir(base);

    let r = mkdir(base);
    if r < 0 {
        return fail("mkdir", r);
    }

    let fd = open(a, O_CREAT | O_RDWR | O_TRUNC | O_CLOEXEC);
    if fd < 0 {
        return fail("open create", fd);
    }
    let fd = fd as usize;
    let r = write(fd, b"hello");
    if r != 5 {
        return fail("write", r);
    }
    let r = lseek(fd, 0, SEEK_SET);
    if r != 0 {
        return fail("lseek set", r);
    }
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(BUF) };
    let r = read(fd, &mut buf[..5]);
    if r != 5 || &buf[..5] != b"hello" {
        return fail("read", r);
    }
    let r = lseek(fd, 0, SEEK_END);
    if r != 5 {
        return fail("lseek end", r);
    }
    if write(fd, b" world") != 6 {
        return fail("append write", -1);
    }
    let mut st = zero_stat();
    if fstat(fd, &mut st) < 0 || st.size != 11 {
        return fail("fstat size", st.size as isize);
    }
    if ftruncate(fd, 5) < 0 {
        return fail("ftruncate", -1);
    }
    if fstat(fd, &mut st) < 0 || st.size != 5 {
        return fail("fstat truncate", st.size as isize);
    }
    if close(fd) < 0 {
        return fail("close", -1);
    }

    // O_APPEND must ignore the current offset and write at EOF.
    let afd = open(a, O_WRONLY | O_APPEND);
    if afd < 0 {
        return fail("open append", afd);
    }
    let afd = afd as usize;
    if write(afd, b"!") != 1 {
        return fail("append", -1);
    }
    if lseek(afd, 0, SEEK_SET) != 0 {
        return fail("append seek", -1);
    }
    if write(afd, b"?") != 1 {
        return fail("append after seek", -1);
    }
    if close(afd) < 0 {
        return fail("close append", -1);
    }
    if !expect_file(a, b"hello!?") {
        return 1;
    }

    if chmod(a, 0o600) < 0 {
        return fail("chmod", -1);
    }
    if chown(a, 0, 0) < 0 {
        return fail("chown", -1);
    }
    if link(a, b) < 0 {
        return fail("link", -1);
    }
    if !expect_file(b, b"hello!?") {
        return 1;
    }
    if symlink(b"a", c) < 0 {
        return fail("symlink", -1);
    }
    let mut lbuf = [0u8; 16];
    let n = readlink(c, &mut lbuf);
    if n != 1 || lbuf[0] != b'a' {
        return fail("readlink", n);
    }
    if !expect_file(c, b"hello!?") {
        return 1;
    }
    // O_NOFOLLOW must reject the link itself.
    if open(c, O_RDONLY | O_NOFOLLOW) >= 0 {
        return fail("O_NOFOLLOW opened a link", -1);
    }
    // O_DIRECTORY is enforced in both directions.
    if open(base, O_RDONLY) >= 0 {
        return fail("opened a directory without O_DIRECTORY", -1);
    }
    let dfd = open(base, O_RDONLY | O_DIRECTORY);
    if dfd < 0 {
        return fail("open O_DIRECTORY", dfd);
    }
    let _ = close(dfd as usize);

    if unlink(c) < 0 || unlink(b) < 0 || unlink(a) < 0 {
        return fail("unlink", -1);
    }
    if rmdir(base) < 0 {
        return fail("rmdir", -1);
    }
    println!("NATIVEFS-OK");
    0
}
