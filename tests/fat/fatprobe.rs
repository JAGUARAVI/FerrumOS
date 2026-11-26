// fatprobe: native-ABI checks for the read-only FAT12/FAT16 driver.
//
// Built by tests/fat/fat12_16_test.py with the userland flags and injected
// into the seed FFS2 image at /bin/fatprobe.  It runs with a FAT12 volume at
// `/mnt/f12` and a FAT16 volume at `/mnt/f16` and verifies:
//
//   * `open`/`read`/`lseek` of a small file and a file larger than one
//     cluster at a non-zero offset (exact bytes);
//   * `readdir` enumerates a >=200-entry directory completely and reports the
//     documented kind for a file and a directory;
//   * `stat`/`stat_meta` report the exact size and the directory type;
//   * every mutation is refused with EROFS (-30): create, truncate, unlink,
//     mkdir, rename and chmod.
//
// The harness supplies the expected byte counts on argv:
//   fatprobe <small-bytes> <big-bytes> <many-entries> <nested-bytes>
#![no_std]
#![no_main]

include!("../../user/userlib.rs");

const KIND_FILE: u32 = 0;
const KIND_DIR: u32 = 1;

static mut PASS: u32 = 0;
static mut FAIL: u32 = 0;
static mut ARGC: usize = 0;
static mut ARGV: *const *const u8 = core::ptr::null();

fn ok(name: &[u8]) {
    unsafe { PASS += 1 }
    print!("FATPROBE-OK ");
    write_all(1, name);
    write_all(1, b"\n");
}

fn bad(name: &[u8], detail: isize) {
    unsafe { FAIL += 1 }
    print!("FATPROBE-FAIL ");
    write_all(1, name);
    print!(" ({})", Dec(detail as i64));
    write_all(1, b"\n");
}

fn check(name: &[u8], cond: bool, detail: isize) {
    if cond {
        ok(name)
    } else {
        bad(name, detail)
    }
}

fn read_all(path: &[u8], out: &mut [u8]) -> isize {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return fd;
    }
    let fd = fd as usize;
    let mut total = 0usize;
    loop {
        if total >= out.len() {
            break;
        }
        let n = read(fd, &mut out[total..]);
        if n < 0 {
            let _ = close(fd);
            return n;
        }
        if n == 0 {
            break;
        }
        total += n as usize;
    }
    let _ = close(fd);
    total as isize
}

/// Read exactly `out.len()` bytes starting at `offset`.
fn read_at_offset(path: &[u8], offset: usize, out: &mut [u8]) -> isize {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return fd;
    }
    let fd = fd as usize;
    let r = lseek(fd, offset as i64, SEEK_SET);
    if r < 0 {
        let _ = close(fd);
        return r;
    }
    let mut total = 0usize;
    loop {
        if total >= out.len() {
            break;
        }
        let n = read(fd, &mut out[total..]);
        if n < 0 {
            let _ = close(fd);
            return n;
        }
        if n == 0 {
            break;
        }
        total += n as usize;
    }
    let _ = close(fd);
    total as isize
}

fn parse_u64(s: &[u8]) -> Option<usize> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0usize;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (b - b'0') as usize;
    }
    Some(v)
}

fn arg(i: usize) -> usize {
    unsafe { argv_get(ARGC, ARGV, i) }
        .and_then(parse_u64)
        .unwrap_or(0)
}

/// Deterministic fixture pattern, byte `i` of the big file.
fn pattern(i: usize) -> u8 {
    ((i * 7 + 3) & 0xFF) as u8
}

fn stat_of(path: &[u8], want_size: usize, want_dir: bool, tag: &[u8]) {
    let mut st = FsStat {
        size: 0,
        kind: 2,
        _pad: 0,
    };
    let r = stat_ex(path, &mut st);
    if r < 0 {
        bad(tag, r);
        return;
    }
    check(tag, st.size as usize == want_size, st.size as isize);
    let want_kind = if want_dir { 1 } else { 0 };
    check(b"stat-kind", st.kind == want_kind, st.kind as isize);
    let mut meta = FsMeta::zeroed();
    let r = stat_meta(path, &mut meta);
    if r < 0 {
        bad(b"stat-meta", r);
        return;
    }
    check(b"stat-meta-size", meta.size as usize == want_size, meta.size as isize);
    let want_mk = if want_dir { KIND_DIR } else { KIND_FILE };
    check(b"stat-meta-kind", meta.kind == want_mk, meta.kind as isize);
}

fn expect_erofs(name: &[u8], r: isize) {
    if r == EROFS {
        ok(name);
    } else {
        bad(name, r);
    }
}

/// Build `root + "/" + leaf` in `out`, returning the used slice.
fn path_join(root: &[u8], leaf: &[u8], out: &mut [u8; 160]) -> Option<usize> {
    let mut n = 0usize;
    if root.is_empty() || root.len() + 1 + leaf.len() > out.len() {
        return None;
    }
    out[..root.len()].copy_from_slice(root);
    n += root.len();
    out[n] = b'/';
    n += 1;
    out[n..n + leaf.len()].copy_from_slice(leaf);
    n += leaf.len();
    Some(n)
}

fn main() -> i32 {
    let small = arg(1);
    let big = arg(2);
    let many = arg(3);
    let nested = arg(4);
    // Root mount points differ per boot; the harness passes them as argv 5/6.
    let mut pbuf = [0u8; 160];
    let mut qbuf = [0u8; 160];
    let r12 = unsafe { argv_get(ARGC, ARGV, 5) }.unwrap_or(b"/mnt/f12");
    let r16 = unsafe { argv_get(ARGC, ARGV, 6) }.unwrap_or(b"/mnt/f16");
    macro_rules! p {
        ($leaf:expr, $buf:expr) => {{
            let b: &mut [u8; 160] = &mut $buf;
            match path_join(r12, $leaf, b) {
                Some(n) => &b[..n],
                None => $leaf,
            }
        }};
    }
    macro_rules! q {
        ($leaf:expr, $buf:expr) => {{
            let b: &mut [u8; 160] = &mut $buf;
            match path_join(r16, $leaf, b) {
                Some(n) => &b[..n],
                None => $leaf,
            }
        }};
    }

    // ---- small file: exact content, whole-file and offset reads ----
    {
        let want = b"fat12 read ok\n";
        let mut buf = [0u8; 128];
        let n = read_all(p!(b"HELLO.TXT", pbuf), &mut buf);
        check(b"small-size", n as usize == small, n);
        check(
            b"small-content",
            n as usize == small && &buf[..small] == &want[..small],
            0,
        );
        let half = small / 2;
        let mut tail = [0u8; 128];
        let m = read_at_offset(p!(b"HELLO.TXT", pbuf), half, &mut tail[..small - half]);
        check(b"small-offset-size", m as usize == small - half, m);
        check(
            b"small-offset-bytes",
            m as usize == small - half && &tail[..m as usize] == &want[half..small],
            0,
        );
    }

    // ---- file larger than one cluster, read at a non-zero offset ----
    {
        let mut buf = [0u8; 1024];
        let n = read_all(p!(b"BIG.BIN", pbuf), &mut buf);
        let want_n = core::cmp::min(big, buf.len());
        check(b"big-size", n as usize == want_n, n);
        let mut head_ok = true;
        for i in 0..core::cmp::min(want_n, buf.len()) {
            if buf[i] != pattern(i) {
                head_ok = false;
                break;
            }
        }
        check(b"big-content", head_ok, 0);
        // Non-zero offset that lands past the first cluster boundary and may
        // straddle a later sector boundary.
        let off = big / 2;
        let want_len = 300.min(big - off);
        let mut tail = [0u8; 300];
        let m = read_at_offset(p!(b"BIG.BIN", pbuf), off, &mut tail[..want_len]);
        check(b"big-offset-size", m as usize == want_len, m);
        let mut identical = m as usize == want_len;
        for i in 0..want_len {
            if tail[i] != pattern(off + i) {
                identical = false;
                break;
            }
        }
        check(b"big-offset-bytes", identical, 0);
    }

    // ---- nested directory with a file ----
    {
        let want = b"fat12 inner ok\n";
        let mut buf = [0u8; 64];
        let n = read_all(p!(b"NESTED/INNER.TXT", pbuf), &mut buf);
        check(b"nested-size", n as usize == nested, n);
        check(
            b"nested-content",
            n as usize == nested && &buf[..nested] == &want[..nested],
            0,
        );
    }

    // ---- >=200-entry directory enumerated completely ----
    {
        let mut dir = [Dirent::zeroed(); 512];
        let n = readdir(p!(b"MANY", pbuf), &mut dir);
        check(b"many-count", n as usize == many, n);
        let mut files = 0usize;
        let mut dirs = 0usize;
        let mut versions_ok = true;
        let mut have_sub = false;
        for d in dir[..n.max(0) as usize].iter() {
            if d.version != DIRENT_VERSION {
                versions_ok = false;
            }
            if d.kind == 1 {
                dirs += 1;
                let end = d.name.iter().position(|&b| b == 0).unwrap_or(64);
                if &d.name[..end] == b"SUBDIR0" {
                    have_sub = true;
                }
            } else {
                files += 1;
            }
        }
        check(b"many-files", files == many - 1, files as isize);
        check(b"many-dir", dirs == 1, dirs as isize);
        check(b"many-subdir-name", have_sub, 0);
        check(b"many-dirent-version", versions_ok, 0);
    }

    // ---- stat size/kind, including the fixed root and a subdirectory ----
    stat_of(p!(b"HELLO.TXT", pbuf), small, false, b"stat-file-size");
    stat_of(p!(b"NESTED", pbuf), 0, true, b"stat-dir");
    stat_of(r12, 0, true, b"stat-root");
    stat_of(q!(b"HELLO.TXT", qbuf), small, false, b"stat16-file-size");
    stat_of(q!(b"NESTED", qbuf), 0, true, b"stat16-dir");

    // ---- FAT16 nested read ----
    {
        let mut buf = [0u8; 64];
        let n = read_all(q!(b"NESTED/INNER.TXT", qbuf), &mut buf);
        check(b"nested16-size", n as usize == nested, n);
    }

    // ---- every mutating path is EROFS on both volumes ----
    expect_erofs(b"erofs-create", open(p!(b"NEW.TXT", pbuf), O_WRONLY | O_CREAT));
    expect_erofs(b"erofs-create16", open(q!(b"NEW.TXT", qbuf), O_WRONLY | O_CREAT));
    expect_erofs(b"erofs-truncate", {
        let fd = open(p!(b"HELLO.TXT", pbuf), O_WRONLY);
        if fd < 0 {
            fd
        } else {
            let r = ftruncate(fd as usize, 0);
            let _ = close(fd as usize);
            r
        }
    });
    expect_erofs(b"erofs-unlink", unlink(p!(b"HELLO.TXT", pbuf)));
    expect_erofs(b"erofs-unlink16", unlink(q!(b"HELLO.TXT", qbuf)));
    expect_erofs(b"erofs-rmdir", rmdir(p!(b"NESTED", pbuf)));
    expect_erofs(b"erofs-mkdir", mkdir(p!(b"NEWDIR", pbuf)));
    expect_erofs(b"erofs-mkdir16", mkdir(q!(b"NEWDIR", qbuf)));
    {
        // Two distinct buffers: `rename` needs both paths alive at once.
        let mut src = [0u8; 160];
        let mut dst = [0u8; 160];
        let ns = path_join(r12, b"HELLO.TXT", &mut src).unwrap_or(0);
        let nd = path_join(r12, b"RENAMED.TXT", &mut dst).unwrap_or(0);
        let r = if ns > 0 && nd > 0 {
            rename(&src[..ns], &dst[..nd])
        } else {
            -1
        };
        expect_erofs(b"erofs-rename", r);
    }
    expect_erofs(b"erofs-chmod", chmod(p!(b"HELLO.TXT", pbuf), 0o777));

    // A directory listing after the refused mutations must be unchanged.
    {
        let mut dir = [Dirent::zeroed(); 32];
        let n = readdir(r12, &mut dir);
        let mut saw_hello = false;
        let mut saw_new = false;
        for d in dir[..n.max(0) as usize].iter() {
            let end = d.name.iter().position(|&b| b == 0).unwrap_or(64);
            let name = &d.name[..end];
            if name.eq_ignore_ascii_case(b"HELLO.TXT") {
                saw_hello = true;
            }
            if name.eq_ignore_ascii_case(b"NEW.TXT")
                || name.eq_ignore_ascii_case(b"NEWDIR")
                || name.eq_ignore_ascii_case(b"RENAMED.TXT")
            {
                saw_new = true;
            }
        }
        check(b"refused-left-tree-intact", saw_hello && !saw_new, n);
    }

    unsafe {
        if FAIL == 0 {
            println!("FATPROBE-RESULT PASS pass={} fail=0", PASS);
            0
        } else {
            println!("FATPROBE-RESULT FAIL pass={} fail={}", PASS, FAIL);
            1
        }
    }
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    unsafe {
        ARGC = argc;
        ARGV = argv;
    }
    main()
}
