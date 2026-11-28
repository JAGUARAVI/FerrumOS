// fatwriteprobe: native-ABI write checks for the FAT12/FAT16/FAT32 driver.
//
// Built by tests/fat/fat_write_test.py with the userland flags and injected
// into the seed FFS2 image at /bin/fatwriteprobe.  It runs against one
// writable FAT mount (argv[1]) and exercises the shared mutators:
//
//   * create + write a small file, read it back byte-exactly;
//   * append at EOF (O_APPEND) and write at a non-zero offset;
//   * open-for-write without O_TRUNC preserves the existing prefix;
//   * write a file larger than one cluster and read every byte back;
//   * ftruncate down and up (grow zero-fills), verifying size and bytes;
//   * create long-named files (LFN chains) at the root and in a subdirectory;
//   * rename within one directory and across directories;
//   * mkdir, rmdir the non-empty dir (ENOTEMPTY), remove the file, then rmdir
//     the empty directory;
//   * unlink a file and confirm it is gone;
//   * fill the volume to ENOSPC, then prove the pre-existing files still read
//     back byte-exactly and the failed writes left nothing behind.
//
// `verify` mode re-opens the persisted tree on a second boot and re-writes a
// file, proving the on-disk encoding (not just the in-memory cache).
//
// Output is line-oriented: "FATWRITE-OK <name>" / "FATWRITE-FAIL <name> (<n>)"
// and a final "FATWRITE-RESULT PASS|FAIL pass=.. fail=..".
#![no_std]
#![no_main]

include!("../../user/userlib.rs");

static mut PASS: u32 = 0;
static mut FAIL: u32 = 0;
static mut ARGC: usize = 0;
static mut ARGV: *const *const u8 = core::ptr::null();

fn ok(name: &[u8]) {
    unsafe { PASS += 1 }
    print!("FATWRITE-OK ");
    write_all(1, name);
    write_all(1, b"\n");
}

fn bad(name: &[u8], detail: isize) {
    unsafe { FAIL += 1 }
    print!("FATWRITE-FAIL ");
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

fn arg_str(i: usize) -> &'static [u8] {
    unsafe { argv_get(ARGC, ARGV, i) }.unwrap_or(b"/mnt/fat")
}

fn pattern(i: usize) -> u8 {
    ((i * 37 + 11) & 0xFF) as u8
}

/// `root + "/" + leaf`, or `None` when it does not fit.
fn join(root: &[u8], leaf: &[u8], out: &mut [u8; 220]) -> Option<usize> {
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

fn size_of(path: &[u8]) -> isize {
    let mut st = FsStat {
        size: 0,
        kind: 2,
        _pad: 0,
    };
    let r = stat_ex(path, &mut st);
    if r < 0 {
        return r;
    }
    st.size as isize
}

fn write_whole(path: &[u8], data: &[u8]) -> isize {
    let fd = open(path, O_WRONLY | O_CREAT | O_TRUNC);
    if fd < 0 {
        return fd;
    }
    let fd = fd as usize;
    let n = write_all(fd, data) as isize;
    let c = close(fd);
    if c < 0 {
        return c;
    }
    n
}

fn expect_bytes(name: &[u8], path: &[u8], want: &[u8]) {
    let mut buf = [0u8; 8192];
    let n = read_all(path, &mut buf);
    if n < 0 {
        bad(name, n);
        return;
    }
    let n = n as usize;
    let mut same = n == want.len();
    if same {
        for i in 0..n {
            if buf[i] != want[i] {
                same = false;
                break;
            }
        }
    }
    check(name, same, n as isize);
}

/// Re-open a volume after a remount and prove the persisted tree is intact
/// and still writable.  Used on the second boot of the gate.
fn verify(root: &[u8]) -> i32 {
    let mut b1 = [0u8; 220];
    let mut b2 = [0u8; 220];
    let mut wbuf = [0u8; 220];
    let wdlen = join(root, b"WDIR", &mut wbuf).unwrap_or(0);
    let wd = &wbuf[..wdlen];

    let mut data = [0u8; 6000];
    for i in 0..data.len() {
        data[i] = pattern(i);
    }
    let n = join(wd, b"KEEP.DAT", &mut b2).unwrap_or(0);
    expect_bytes(b"verify-keep", &b2[..n], &data);

    let ldata: &[u8] = b"fat long name write ok\n";
    let n = join(wd, b"Long File Name 2026.txt", &mut b1).unwrap_or(0);
    expect_bytes(b"verify-lfn", &b1[..n], ldata);

    let n = join(wd, b"Rename-B-Long-Name.txt", &mut b2).unwrap_or(0);
    expect_bytes(b"verify-renamed", &b2[..n], b"rename me\n");

    let n = join(wd, b"OFFSET.DAT", &mut b1).unwrap_or(0);
    let mut want = [0u8; 526];
    want[522..526].copy_from_slice(b"EFGH");
    expect_bytes(b"verify-offset", &b1[..n], &want);
    check(b"verify-offset-size", size_of(&b1[..n]) == 526, size_of(&b1[..n]));

    // The work directory must list exactly the surviving files.
    let mut dirs = [Dirent::zeroed(); 32];
    let count = readdir(wd, &mut dirs);
    let count = count.max(0) as usize;
    let mut names = 0usize;
    let mut saw_keep = false;
    let mut saw_lfn = false;
    for d in dirs[..count].iter() {
        let end = d.name.iter().position(|&b| b == 0).unwrap_or(256);
        let name = &d.name[..end];
        if name.is_empty() {
            continue;
        }
        names += 1;
        if name.eq_ignore_ascii_case(b"KEEP.DAT") {
            saw_keep = true;
        }
        if name.eq_ignore_ascii_case(b"Long File Name 2026.txt") {
            saw_lfn = true;
        }
    }
    check(b"verify-dir-count", names == 5, names as isize);
    check(b"verify-dir-keep", saw_keep, 0);
    check(b"verify-dir-lfn", saw_lfn, 0);

    // Still writable after the remount: create, read, unlink.
    let n = join(wd, b"AFTER.TXT", &mut b2).unwrap_or(0);
    let after = &b2[..n];
    check(b"verify-create", write_whole(after, b"after remount\n") == 14, 0);
    expect_bytes(b"verify-create-bytes", after, b"after remount\n");
    check(b"verify-unlink", unlink(after) == 0, 0);

    unsafe {
        if FAIL == 0 {
            println!("FATWRITE-VERIFY PASS pass={} fail=0", PASS);
            0
        } else {
            println!("FATWRITE-VERIFY FAIL pass={} fail={}", PASS, FAIL);
            1
        }
    }
}

fn main() -> i32 {
    if arg_str(1) == b"verify" {
        return verify(arg_str(2));
    }
    let root = arg_str(1);
    // Harness supplies the volume's usable byte size so the ENOSPC fill is
    // bounded: a full volume that keeps accepting data is itself a failure.
    let capacity = arg(2);
    // Filling a multi-hundred-megabyte volume to ENOSPC would dominate the
    // gate's runtime; the caller enables it for the small volumes where a
    // full FAT (including the 12-bit packed entries) is the interesting case.
    let fill_mode = unsafe { argv_get(ARGC, ARGV, 3) }
        .map(|a| a == b"fill")
        .unwrap_or(false);

    let mut b1 = [0u8; 220];
    let mut b2 = [0u8; 220];
    let mut b3 = [0u8; 220];
    let mut b4 = [0u8; 220];
    let mut wbuf = [0u8; 220];

    let wdlen = join(root, b"WDIR", &mut wbuf).unwrap_or(0);
    let wd = &wbuf[..wdlen];
    let _ = rmdir(wd);
    let r = mkdir(wd);
    check(b"mkdir-workdir", r >= 0, r);

    // ---- create + exact bytes + size ----
    let small: &[u8] = b"fat write ok\n";
    let n = join(wd, b"SMALL.TXT", &mut b2).unwrap_or(0);
    let small_buf = &mut b2[..n];
    check(
        b"create-small",
        write_whole(small_buf, small) == small.len() as isize,
        0,
    );
    expect_bytes(b"small-bytes", small_buf, small);
    check(
        b"small-size",
        size_of(small_buf) == small.len() as isize,
        size_of(small_buf),
    );

    // ---- append at EOF through O_APPEND ----
    {
        let fd = open(small_buf, O_WRONLY | O_APPEND);
        check(b"append-open", fd >= 0, fd);
        if fd >= 0 {
            let fd = fd as usize;
            let w = write(fd, b"appended\n");
            check(b"append-write", w == 9, w);
            let _ = close(fd);
        }
        let mut want = [0u8; 64];
        want[..small.len()].copy_from_slice(small);
        want[small.len()..small.len() + 9].copy_from_slice(b"appended\n");
        let want = &want[..small.len() + 9];
        expect_bytes(b"append-bytes", small_buf, want);
        check(
            b"append-size",
            size_of(small_buf) == want.len() as isize,
            size_of(small_buf),
        );
    }

    // ---- write at a non-zero offset (gap zero-filled) in a fresh file ----
    {
        let n = join(wd, b"OFFSET.DAT", &mut b3).unwrap_or(0);
        let off_buf = &mut b3[..n];
        let fd = open(off_buf, O_WRONLY | O_CREAT | O_TRUNC);
        check(b"offset-open", fd >= 0, fd);
        if fd >= 0 {
            let fd = fd as usize;
            let s = lseek(fd, 522, SEEK_SET);
            check(b"offset-seek", s == 522, s);
            let w = write(fd, b"EFGH");
            check(b"offset-write", w == 4, w);
            let _ = close(fd);
        }
        let mut want = [0u8; 526];
        want[522..526].copy_from_slice(b"EFGH");
        expect_bytes(b"offset-bytes", off_buf, &want);
        check(b"offset-size", size_of(off_buf) == 526, size_of(off_buf));
    }

    // ---- open for write without O_TRUNC must preserve the prefix ----
    {
        let fd = open(small_buf, O_WRONLY);
        check(b"no-trunc-open", fd >= 0, fd);
        if fd >= 0 {
            let fd = fd as usize;
            let w = write(fd, b"FAT");
            check(b"no-trunc-write", w == 3, w);
            let _ = close(fd);
        }
        let mut want = [0u8; 64];
        want[..small.len()].copy_from_slice(small);
        want[small.len()..small.len() + 9].copy_from_slice(b"appended\n");
        want[..3].copy_from_slice(b"FAT");
        expect_bytes(b"no-trunc-bytes", small_buf, &want[..small.len() + 9]);
    }

    // ---- file bigger than one cluster ----
    let big_len = 6000usize;
    let mut big = [0u8; 6000];
    for i in 0..big_len {
        big[i] = pattern(i);
    }
    let n = join(wd, b"BIG.BIN", &mut b1).unwrap_or(0);
    let big_buf = &mut b1[..n];
    check(
        b"big-write",
        write_whole(big_buf, &big) == big_len as isize,
        0,
    );
    check(
        b"big-size",
        size_of(big_buf) == big_len as isize,
        size_of(big_buf),
    );
    expect_bytes(b"big-bytes", big_buf, &big);

    // ---- ftruncate: shrink then grow with zero fill ----
    {
        let fd = open(big_buf, O_WRONLY);
        check(b"trunc-open", fd >= 0, fd);
        if fd >= 0 {
            let fd = fd as usize;
            let r = ftruncate(fd, 100);
            check(b"trunc-shrink", r == 0, r);
            let _ = close(fd);
        }
        check(b"trunc-size", size_of(big_buf) == 100, size_of(big_buf));
        expect_bytes(b"trunc-prefix", big_buf, &big[..100]);
        let fd = open(big_buf, O_WRONLY);
        if fd >= 0 {
            let fd = fd as usize;
            let r = ftruncate(fd, 300);
            check(b"trunc-grow", r == 0, r);
            let _ = close(fd);
        }
        let mut want = [0u8; 300];
        want[..100].copy_from_slice(&big[..100]);
        expect_bytes(b"trunc-zero-fill", big_buf, &want);
        check(b"trunc-grow-size", size_of(big_buf) == 300, size_of(big_buf));
    }

    // ---- a file that must survive a remount (bigger than one cluster) ----
    {
        let n = join(wd, b"KEEP.DAT", &mut b2).unwrap_or(0);
        let keep = &b2[..n];
        let mut data = [0u8; 6000];
        for i in 0..data.len() {
            data[i] = pattern(i);
        }
        check(b"keep-write", write_whole(keep, &data) == 6000, 0);
        check(b"keep-size", size_of(keep) == 6000, size_of(keep));
    }

    // ---- LFN create at the root of the work directory ----
    let lname: &[u8] = b"Long File Name 2026.txt";
    let ldata: &[u8] = b"fat long name write ok\n";
    let ll = join(wd, lname, &mut b2).unwrap_or(0);
    let lpath = &b2[..ll];
    check(b"lfn-create", write_whole(lpath, ldata) == ldata.len() as isize, 0);
    expect_bytes(b"lfn-bytes", lpath, ldata);

    // ---- nested directory with its own long name ----
    {
        let nd = join(wd, b"NWORK", &mut b3).unwrap_or(0);
        let ndir = &b3[..nd];
        check(b"nested-mkdir", mkdir(ndir) >= 0, 0);
        let nested_name: &[u8] = b"Nested Long Name Number One.data";
        let nn = join(ndir, nested_name, &mut b4).unwrap_or(0);
        let npath = &b4[..nn];
        check(
            b"nested-lfn-create",
            write_whole(npath, ldata) == ldata.len() as isize,
            0,
        );
        expect_bytes(b"nested-lfn-bytes", npath, ldata);
        // rmdir on a non-empty directory must fail ENOTEMPTY.
        let e = rmdir(ndir);
        check(b"rmdir-nonempty", e == ENOTEMPTY, e);
        check(b"nested-unlink", unlink(npath) == 0, 0);
        let e = rmdir(ndir);
        check(b"nested-rmdir", e == 0, e);
    }

    // ---- rename within one directory ----
    {
        let an = join(wd, b"RENAME-A.TXT", &mut b1).unwrap_or(0);
        let a = &b1[..an];
        let bn = join(wd, b"Rename-B-Long-Name.txt", &mut b3).unwrap_or(0);
        let b = &b3[..bn];
        check(b"rename-create", write_whole(a, b"rename me\n") == 10, 0);
        let r = rename(a, b);
        check(b"rename-same-dir", r == 0, r);
        check(b"rename-old-gone", open(a, O_RDONLY) < 0, 0);
        expect_bytes(b"rename-new-bytes", b, b"rename me\n");
    }

    // ---- rename across directories (and back) ----
    {
        let nd = join(wd, b"XDIR", &mut b4).unwrap_or(0);
        let xdir = &b4[..nd];
        check(b"xdir-mkdir", mkdir(xdir) >= 0, 0);
        let sn = join(wd, b"BIG.BIN", &mut b1).unwrap_or(0);
        let s = &b1[..sn];
        let dn = join(xdir, b"MOVED.BIN", &mut b3).unwrap_or(0);
        let d = &b3[..dn];
        let r = rename(s, d);
        check(b"rename-cross-dir", r == 0, r);
        let mut want = [0u8; 300];
        want[..100].copy_from_slice(&big[..100]);
        expect_bytes(b"rename-cross-bytes", d, &want);
        check(b"rename-cross-size", size_of(d) == 300, size_of(d));
        let r = rename(d, s);
        check(b"rename-cross-back", r == 0, r);
        let e = rmdir(xdir);
        check(b"xdir-rmdir", e == 0, e);
    }

    // ---- unlink ----
    {
        let n = join(wd, b"SMALL.TXT", &mut b3).unwrap_or(0);
        let u = &b3[..n];
        check(b"unlink-file", unlink(u) == 0, 0);
        check(b"unlink-gone", open(u, O_RDONLY) < 0, 0);
    }

    // The LFN file must still be intact after all of that.
    expect_bytes(b"lfn-survives", lpath, ldata);

    // ---- fill to ENOSPC ----
    if fill_mode {
        // Two phases: 64 KiB writes drain the volume quickly, then 512-byte
        // writes consume the last few clusters so "full" really means no
        // cluster is free (a 64 KiB failure alone would only prove that the
        // *next* 64 KiB does not fit, and its rollback frees clusters again).
        let mut chunk = [0u8; 64 * 1024];
        for i in 0..chunk.len() {
            chunk[i] = pattern(i + 7);
        }
        // The drain sizes shrink so the last free clusters are consumed with
        // a handful of writes: every write costs a VFS sync, and one 512-byte
        // write per cluster would cost hundreds of flushes on a small volume.
        let mut drain = [0u8; 4096];
        for i in 0..drain.len() {
            drain[i] = pattern(i + 7);
        }
        let mut small = [0u8; 512];
        for i in 0..small.len() {
            small[i] = pattern(i + 7);
        }
        let n = join(wd, b"FILL.DAT", &mut b1).unwrap_or(0);
        let fpath = &b1[..n];
        let fd = open(fpath, O_WRONLY | O_CREAT | O_TRUNC);
        check(b"fill-open", fd >= 0, fd);
        let mut wrote = 0usize;
        let mut full = false;
        let mut hard_err = 0isize;
        if fd >= 0 {
            let fd = fd as usize;
            let cap = capacity * 4 + (1 << 20);
            while wrote < cap {
                let w = write(fd, &chunk);
                if w == ENOSPC {
                    break;
                }
                if w < 0 {
                    hard_err = w;
                    break;
                }
                if w == 0 {
                    hard_err = -1;
                    break;
                }
                wrote += w as usize;
            }
            // Drain the remainder: 4 KiB first, then single clusters.
            let mut stage = 0;
            while hard_err == 0 {
                let buf: &[u8] = if stage == 0 { &drain } else { &small };
                let w = write(fd, buf);
                if w == ENOSPC {
                    if stage == 0 {
                        stage = 1;
                        continue;
                    }
                    full = true;
                    break;
                }
                if w < 0 {
                    hard_err = w;
                    break;
                }
                if w == 0 {
                    hard_err = -1;
                    break;
                }
                wrote += w as usize;
            }
            let _ = close(fd);
        }
        check(b"fill-enospc", full, hard_err);
        check(b"fill-size", size_of(fpath) == wrote as isize, size_of(fpath));
        // Check the first bytes and the tail, not just a prefix: a
        // cluster-allocation bug that splices in the wrong block shows up at
        // the boundary.
        let mut buf = [0u8; 4096];
        let got = read_all(fpath, &mut buf);
        check(
            b"fill-prefix-size",
            got == core::cmp::min(wrote, buf.len()) as isize,
            got,
        );
        let mut diff = 0usize;
        for i in 0..core::cmp::min(got.max(0) as usize, buf.len()) {
            if buf[i] != pattern(i + 7) {
                diff += 1;
            }
        }
        check(b"fill-prefix-bytes", diff == 0, diff as isize);
        if wrote > 0 {
            let tail = core::cmp::min(wrote, 2048);
            let mut tbuf = [0u8; 2048];
            let fd = open(fpath, O_RDONLY);
            let mut tdiff = 0usize;
            if fd >= 0 {
                let fd = fd as usize;
                let off = wrote - tail;
                let s = lseek(fd, off as i64, SEEK_SET);
                if s != off as isize {
                    tdiff = 1;
                } else {
                    let mut got = 0usize;
                    while got < tail {
                        let r = read(fd, &mut tbuf[got..tail]);
                        if r <= 0 {
                            tdiff += 1;
                            break;
                        }
                        got += r as usize;
                    }
                    for i in 0..tail {
                        if tbuf[i] != pattern(off + i + 7) {
                            tdiff += 1;
                            break;
                        }
                    }
                }
                let _ = close(fd);
            }
            check(b"fill-tail-bytes", tdiff == 0, tdiff as isize);
        }
        expect_bytes(b"lfn-after-enospc", lpath, ldata);

        // Appending a large block must fail ENOSPC and leave the target file
        // exactly as it was (size and bytes), because the driver allocates the
        // extension before touching the directory entry.
        let n = join(wd, b"BIG.BIN", &mut b2).unwrap_or(0);
        let big2 = &b2[..n];
        let before = size_of(big2);
        let fd = open(big2, O_WRONLY | O_APPEND);
        check(b"enospc-append-open", fd >= 0, fd);
        if fd >= 0 {
            let fd = fd as usize;
            let w = write(fd, &chunk);
            check(b"enospc-append", w == ENOSPC, w);
            let _ = close(fd);
        }
        check(b"enospc-preserves-size", size_of(big2) == before, size_of(big2));
        let mut want = [0u8; 300];
        want[..100].copy_from_slice(&big[..100]);
        expect_bytes(b"enospc-preserves-bytes", big2, &want);

        // A brand-new file whose first cluster cannot be allocated: the create
        // may succeed (a slot is a separate resource) but the write must fail
        // ENOSPC and leave the entry at size 0, never with a dangling chain.
        let n = join(wd, b"TOOBIG.TXT", &mut b3).unwrap_or(0);
        let xpath = &b3[..n];
        let fd = open(xpath, O_WRONLY | O_CREAT | O_TRUNC);
        if fd >= 0 {
            let fd = fd as usize;
            let w = write(fd, &small);
            check(b"enospc-new-file", w == ENOSPC, w);
            let _ = close(fd);
            check(b"enospc-new-size", size_of(xpath) == 0, size_of(xpath));
            check(b"enospc-unlink", unlink(xpath) == 0, 0);
        } else {
            check(b"enospc-new-file", fd == ENOSPC, fd);
        }

        // Free the fill file again so the volume ends with room.
        let n = join(wd, b"FILL.DAT", &mut b1).unwrap_or(0);
        check(b"fill-unlink", unlink(&b1[..n]) == 0, 0);
    }

    unsafe {
        if FAIL == 0 {
            println!("FATWRITE-RESULT PASS pass={} fail=0", PASS);
            0
        } else {
            println!("FATWRITE-RESULT FAIL pass={} fail={}", PASS, FAIL);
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
