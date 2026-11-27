// ext4_rw_probe: exercise the ext2/ext3/ext4 read-write mount through the
// native ABI.
//
// Usage:
//   ext4_rw_probe <mountpoint> basic    write/append/truncate/rename/tree ops
//   ext4_rw_probe <mountpoint> big      multi-block write, remount verify
//   ext4_rw_probe <mountpoint> split    force directory block growth
//   ext4_rw_probe <mountpoint> fill     allocate until ENOSPC
//   ext4_rw_probe <mountpoint> verify   verify bytes written by a prior boot
//
// The images are built by `tests/ext4/ext4_rw_test.py` with host `mke2fs`;
// after the guest run the same script runs `e2fsck -fn` and `debugfs` on the
// image, so nothing here is checked only against the kernel's own view.
//
// Every check prints a `EXT4RW-...` marker; a failure returns 1 and prints
// the failing step, so the harness can name the exact operation.
#![no_std]
#![no_main]

include!("../../user/userlib.rs");

const MAX_ENTS: usize = 2048;
static mut IO: [u8; 64 * 1024] = [0; 64 * 1024];
static mut ENTS: [Dirent; MAX_ENTS] = [Dirent::zeroed(); MAX_ENTS];
static mut LAST_STEP: u32 = 0;
static mut FAILED: u32 = 0;

fn tick(n: u32) {
    unsafe {
        LAST_STEP = n;
    }
}

fn fail(what: &[u8], r: isize) -> isize {
    unsafe {
        FAILED += 1;
    }
    write_all(1, b"EXT4RW-FAIL ");
    write_all(1, what);
    print!(" ({}) step={}", Dec(r as i64), Dec(unsafe { LAST_STEP } as i64));
    println!();
    -1
}

fn join(base: &[u8], suffix: &[u8], out: &mut [u8; 220]) -> Option<usize> {
    if base.len() + suffix.len() >= out.len() {
        return None;
    }
    out[..base.len()].copy_from_slice(base);
    out[base.len()..base.len() + suffix.len()].copy_from_slice(suffix);
    Some(base.len() + suffix.len())
}

fn open_read(path: &[u8]) -> Result<usize, isize> {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return Err(fd);
    }
    Ok(fd as usize)
}

fn read_full(path: &[u8], off: u64, out: &mut [u8]) -> Result<usize, isize> {
    let fd = open_read(path)?;
    let r = lseek(fd, off as i64, SEEK_SET);
    if r < 0 {
        let _ = close(fd);
        return Err(r);
    }
    let mut done = 0usize;
    while done < out.len() {
        let n = read(fd, &mut out[done..]);
        if n <= 0 {
            let _ = close(fd);
            return Err(n);
        }
        done += n as usize;
    }
    let _ = close(fd);
    Ok(done)
}

/// Compare exactly `want.len()` bytes at `off`.
fn expect_at(path: &[u8], off: u64, want: &[u8]) -> Result<(), isize> {
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    read_full(path, off, &mut buf[..want.len()])?;
    if &buf[..want.len()] != want {
        return Err(-1);
    }
    Ok(())
}

fn expect_zero_at(path: &[u8], off: u64, len: usize) -> Result<(), isize> {
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    read_full(path, off, &mut buf[..len])?;
    for &b in &buf[..len] {
        if b != 0 {
            return Err(-1);
        }
    }
    Ok(())
}

fn stat_size(path: &[u8]) -> Result<u64, isize> {
    let mut m = FsMeta::zeroed();
    let r = stat_meta(path, &mut m);
    if r < 0 {
        return Err(r);
    }
    Ok(m.size)
}

fn write_all_at(path: &[u8], off: u64, data: &[u8]) -> isize {
    let fd = open(path, if off == 0 { O_WRONLY | O_CREAT } else { O_WRONLY });
    if fd < 0 {
        return fd;
    }
    let fd = fd as usize;
    let r = lseek(fd, off as i64, SEEK_SET);
    if r < 0 {
        let _ = close(fd);
        return r;
    }
    let mut done = 0usize;
    while done < data.len() {
        let n = write(fd, &data[done..]);
        if n <= 0 {
            let _ = close(fd);
            return n;
        }
        done += n as usize;
    }
    let _ = close(fd);
    done as isize
}

fn create_write(path: &[u8], data: &[u8]) -> isize {
    let fd = open(path, O_WRONLY | O_CREAT | O_TRUNC);
    if fd < 0 {
        return fd;
    }
    let fd = fd as usize;
    let mut done = 0usize;
    while done < data.len() {
        let n = write(fd, &data[done..]);
        if n <= 0 {
            let _ = close(fd);
            return n;
        }
        done += n as usize;
    }
    let _ = close(fd);
    done as isize
}

fn append(path: &[u8], data: &[u8]) -> isize {
    let fd = open(path, O_WRONLY | O_APPEND);
    if fd < 0 {
        return fd;
    }
    let fd = fd as usize;
    let mut done = 0usize;
    while done < data.len() {
        let n = write(fd, &data[done..]);
        if n <= 0 {
            let _ = close(fd);
            return n;
        }
        done += n as usize;
    }
    let _ = close(fd);
    done as isize
}

fn count_entries(path: &[u8]) -> isize {
    let ents = unsafe { &mut *core::ptr::addr_of_mut!(ENTS) };
    readdir(path, &mut ents[..])
}

fn exists(path: &[u8]) -> bool {
    let mut m = FsMeta::zeroed();
    stat_meta(path, &mut m) == 0
}

const HELLO: &[u8] = b"hello from writable ext4\n";
const APPEND: &[u8] = b"appended line\n";
const RENAMED: &[u8] = b"rename preserved these bytes\n";

/// basic: create, write, append, truncate, rename, mkdir, unlink, rmdir,
/// symlink and hard link, each verified through a fresh open.
fn run_basic(base: &[u8]) -> Result<(), isize> {
    let mut p = [0u8; 220];
    tick(1);
    // -- create + write -----------------------------------------------------
    let n = join(base, b"/hello.txt", &mut p).unwrap();
    let r = create_write(&p[..n], HELLO);
    if r != HELLO.len() as isize {
        return Err(fail(b"create+write", r));
    }
    if expect_at(&p[..n], 0, HELLO).is_err() {
        return Err(fail(b"read-back", -1));
    }
    if stat_size(&p[..n]).ok() != Some(HELLO.len() as u64) {
        return Err(fail(b"size-after-write", -1));
    }
    println!("EXT4RW-OK create-write");

    tick(2);
    // -- append -------------------------------------------------------------
    let r = append(&p[..n], APPEND);
    if r != APPEND.len() as isize {
        return Err(fail(b"append", r));
    }
    let mut want = [0u8; 128];
    want[..HELLO.len()].copy_from_slice(HELLO);
    want[HELLO.len()..HELLO.len() + APPEND.len()].copy_from_slice(APPEND);
    let total = HELLO.len() + APPEND.len();
    if expect_at(&p[..n], 0, &want[..total]).is_err() {
        return Err(fail(b"append-bytes", -1));
    }
    if stat_size(&p[..n]).ok() != Some(total as u64) {
        return Err(fail(b"size-after-append", -1));
    }
    println!("EXT4RW-OK append");

    tick(3);
    // -- truncate down, then up (sparse) ------------------------------------
    let fd = open(&p[..n], O_WRONLY);
    if fd < 0 {
        return Err(fail(b"open-truncate", fd));
    }
    let r = ftruncate(fd as usize, 8);
    let _ = close(fd as usize);
    if r < 0 {
        return Err(fail(b"ftruncate-8", r));
    }
    if stat_size(&p[..n]).ok() != Some(8) {
        return Err(fail(b"size-after-truncate", -1));
    }
    if expect_at(&p[..n], 0, &HELLO[..8]).is_err() {
        return Err(fail(b"truncate-prefix", -1));
    }
    let fd = open(&p[..n], O_WRONLY);
    let r = ftruncate(fd as usize, 4096 * 3 + 17);
    let _ = close(fd as usize);
    if r < 0 {
        return Err(fail(b"ftruncate-grow", r));
    }
    if stat_size(&p[..n]).ok() != Some(4096 * 3 + 17) {
        return Err(fail(b"size-after-grow", -1));
    }
    // The grown region is a hole: zeros.
    if expect_zero_at(&p[..n], 4096, 4096 * 2).is_err() {
        return Err(fail(b"grow-is-zero", -1));
    }
    println!("EXT4RW-OK truncate");

    tick(4);
    // -- overwrite in the middle -------------------------------------------
    let r = write_all_at(&p[..n], 4096, b"MIDDLE");
    if r != 6 {
        return Err(fail(b"overwrite-middle", r));
    }
    if expect_at(&p[..n], 4096, b"MIDDLE").is_err()
        || expect_at(&p[..n], 0, &HELLO[..8]).is_err()
    {
        return Err(fail(b"overwrite-context", -1));
    }
    println!("EXT4RW-OK overwrite");

    tick(5);
    // -- mkdir, file inside it, unlink, rmdir -------------------------------
    let n = join(base, b"/sub", &mut p).unwrap();
    let r = mkdir(&p[..n]);
    if r < 0 {
        return Err(fail(b"mkdir", r));
    }
    let n2 = join(base, b"/sub/nested.txt", &mut p).unwrap();
    let r = create_write(&p[..n2], b"nested payload\n");
    if r != 15 {
        return Err(fail(b"nested-write", r));
    }
    // rmdir of a non-empty directory must fail ENOTEMPTY, not succeed.
    let n = join(base, b"/sub", &mut p).unwrap();
    let r = rmdir(&p[..n]);
    if r != ENOTEMPTY {
        return Err(fail(b"rmdir-nonempty", r));
    }
    let n2 = join(base, b"/sub/nested.txt", &mut p).unwrap();
    let r = unlink(&p[..n2]);
    if r < 0 {
        return Err(fail(b"unlink-nested", r));
    }
    let n = join(base, b"/sub", &mut p).unwrap();
    let r = rmdir(&p[..n]);
    if r < 0 {
        return Err(fail(b"rmdir-empty", r));
    }
    if exists(&p[..n]) {
        return Err(fail(b"rmdir-still-there", -1));
    }
    println!("EXT4RW-OK mkdir-unlink-rmdir");

    tick(6);
    // -- rename same directory and across directories ------------------------
    let n = join(base, b"/renamed.txt", &mut p).unwrap();
    let r = create_write(&p[..n], RENAMED);
    if r != RENAMED.len() as isize {
        return Err(fail(b"write-rename-src", r));
    }
    let mut q = [0u8; 220];
    let n2 = join(base, b"/moved.txt", &mut q).unwrap();
    let r = rename(&p[..n], &q[..n2]);
    if r < 0 {
        return Err(fail(b"rename", r));
    }
    if exists(&p[..n]) {
        return Err(fail(b"rename-old-name-remains", -1));
    }
    if expect_at(&q[..n2], 0, RENAMED).is_err() {
        return Err(fail(b"rename-bytes", -1));
    }
    let n = join(base, b"/dir2", &mut p).unwrap();
    let r = mkdir(&p[..n]);
    if r < 0 {
        return Err(fail(b"mkdir-dir2", r));
    }
    // The file is still in `base` as /moved.txt; move it into /dir2.
    let mut src = [0u8; 220];
    let sn = join(base, b"/moved.txt", &mut src).unwrap();
    let n2 = join(base, b"/dir2/moved.txt", &mut q).unwrap();
    let r = rename(&src[..sn], &q[..n2]);
    if r < 0 {
        return Err(fail(b"rename-cross-dir", r));
    }
    if exists(&src[..sn]) {
        return Err(fail(b"rename-cross-old-remains", -1));
    }
    if expect_at(&q[..n2], 0, RENAMED).is_err() {
        return Err(fail(b"rename-cross-bytes", -1));
    }
    println!("EXT4RW-OK rename");

    tick(7);
    // -- symlink + hard link -------------------------------------------------
    let n = join(base, b"/link-to-moved", &mut p).unwrap();
    let r = symlink(b"dir2/moved.txt", &p[..n]);
    if r < 0 {
        return Err(fail(b"symlink", r));
    }
    if expect_at(&p[..n], 0, RENAMED).is_err() {
        return Err(fail(b"symlink-follow", -1));
    }
    let mut target = [0u8; 64];
    let r = readlink(&p[..n], &mut target);
    if r != 14 || &target[..14] != b"dir2/moved.txt" {
        return Err(fail(b"readlink", r));
    }
    let n2 = join(base, b"/hard.txt", &mut q).unwrap();
    let mut t = [0u8; 220];
    let tn = join(base, b"/dir2/moved.txt", &mut t).unwrap();
    let r = link(&t[..tn], &q[..n2]);
    if r < 0 {
        return Err(fail(b"hard-link", r));
    }
    if expect_at(&q[..n2], 0, RENAMED).is_err() {
        return Err(fail(b"hard-link-bytes", -1));
    }
    let mut m = FsMeta::zeroed();
    if stat_meta(&q[..n2], &mut m) < 0 || m.nlink != 2 {
        return Err(fail(b"hard-link-nlink", -1));
    }
    println!("EXT4RW-OK links");

    tick(8);
    // -- unlink the file, its links, and the directories ---------------------
    let n = join(base, b"/hello.txt", &mut p).unwrap();
    let r = unlink(&p[..n]);
    if r < 0 {
        return Err(fail(b"unlink-hello", r));
    }
    let n = join(base, b"/hard.txt", &mut p).unwrap();
    if unlink(&p[..n]) < 0 {
        return Err(fail(b"unlink-hard", -1));
    }
    let mut m = FsMeta::zeroed();
    let n = join(base, b"/dir2/moved.txt", &mut p).unwrap();
    if stat_meta(&p[..n], &mut m) < 0 || m.nlink != 1 {
        return Err(fail(b"nlink-after-unlink", -1));
    }
    let n = join(base, b"/link-to-moved", &mut p).unwrap();
    if unlink(&p[..n]) < 0 {
        return Err(fail(b"unlink-symlink", -1));
    }
    let n = join(base, b"/dir2/moved.txt", &mut p).unwrap();
    if unlink(&p[..n]) < 0 {
        return Err(fail(b"unlink-moved", -1));
    }
    let n = join(base, b"/dir2", &mut p).unwrap();
    let r = rmdir(&p[..n]);
    if r < 0 {
        return Err(fail(b"rmdir-dir2", r));
    }
    println!("EXT4RW-OK cleanup");
    Ok(())
}

/// big: a file larger than one block, with a per-block pattern, then read it
/// back in one pass.  The harness re-mounts after this run and verifies the
/// bytes again through a second boot.
fn run_big(base: &[u8]) -> Result<(), isize> {
    let mut p = [0u8; 220];
    tick(21);
    let n = join(base, b"/big.bin", &mut p).unwrap();
    let bs = 4096usize;
    let blocks = 40usize;
    let fd = open(&p[..n], O_WRONLY | O_CREAT | O_TRUNC);
    if fd < 0 {
        return Err(fail(b"big-create", fd));
    }
    let fd = fd as usize;
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    for blk in 0..blocks {
        for (i, b) in buf[..bs].iter_mut().enumerate() {
            *b = ((blk + i) & 0xff) as u8;
        }
        let mut done = 0usize;
        while done < bs {
            let r = write(fd, &buf[done..bs]);
            if r <= 0 {
                let _ = close(fd);
                return Err(fail(b"big-write", r));
            }
            done += r as usize;
        }
    }
    let _ = close(fd);
    let want = (blocks * bs) as u64;
    if stat_size(&p[..n]).ok() != Some(want) {
        return Err(fail(b"big-size", -1));
    }
    println!("EXT4RW-OK big-write size={}", Dec(want as i64));

    tick(22);
    // Verify each block's pattern and the block count via stat.
    for blk in 0..blocks {
        read_full(&p[..n], (blk * bs) as u64, &mut buf[..bs])?;
        for (i, &b) in buf[..bs].iter().enumerate() {
            if b != ((blk + i) & 0xff) as u8 {
                return Err(fail(b"big-pattern", blk as isize));
            }
        }
    }
    // The file must occupy >= 40 data blocks: a hole would still read zeros.
    let mut m = FsMeta::zeroed();
    if stat_meta(&p[..n], &mut m) < 0 {
        return Err(fail(b"big-stat", -1));
    }
    if (m.blocks as u64) < (blocks as u64 * 8) {
        return Err(fail(b"big-blocks", m.blocks as isize));
    }
    println!("EXT4RW-OK big-read");

    tick(23);
    // Rewrite one interior block, then truncate to a block boundary and
    // confirm the tail is gone.
    let r = write_all_at(&p[..n], (7 * bs) as u64, b"REWRITTEN-BLOCK!!");
    if r != 17 {
        return Err(fail(b"big-rewrite", r));
    }
    let r = ftruncate(open(&p[..n], O_WRONLY) as usize, (blocks as u64 / 2) * bs as u64);
    if r < 0 {
        return Err(fail(b"big-truncate", r));
    }
    if stat_size(&p[..n]).ok() != Some((blocks as u64 / 2) * bs as u64) {
        return Err(fail(b"big-truncate-size", -1));
    }
    // The surviving half still matches the pattern.
    read_full(&p[..n], (5 * bs) as u64, &mut buf[..bs])?;
    for (i, &b) in buf[..bs].iter().enumerate() {
        if b != ((5 + i) & 0xff) as u8 {
            return Err(fail(b"big-surviving", -1));
        }
    }
    println!("EXT4RW-OK big-truncate");
    Ok(())
}

/// split: create enough entries to force a directory block split and a new
/// directory block, keep long names so ~2 records fit per block.
fn run_split(base: &[u8]) -> Result<(), isize> {
    let mut p = [0u8; 220];
    tick(31);
    let n = join(base, b"/many", &mut p).unwrap();
    let r = mkdir(&p[..n]);
    if r < 0 {
        return Err(fail(b"mkdir-many", r));
    }
    let base = &p[..n];
    let mut path = [0u8; 220];
    let mut names = 0usize;
    // 90-byte names: 8+90 = 98 -> 100 bytes each, so ~40 per 4 KiB block;
    // 300 entries need 8 blocks.  The names carry their index so both the
    // guest and debugfs can verify the exact set.
    for i in 0..300usize {
        let mut name = [0u8; 120];
        let prefix = b"/e-with-a-long-name-to-fill-the-directory-block-";
        let mut k = 0usize;
        for &b in prefix {
            name[k] = b;
            k += 1;
        }
        let mut tmp = [0u8; 8];
        let mut digits = 0usize;
        let mut v = i;
        loop {
            tmp[digits] = b'0' + (v % 10) as u8;
            digits += 1;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        while digits > 0 {
            digits -= 1;
            name[k] = tmp[digits];
            k += 1;
        }
        if base.len() + k >= path.len() {
            return Err(fail(b"split-name-too-long", -1));
        }
        path[..base.len()].copy_from_slice(base);
        path[base.len()..base.len() + k].copy_from_slice(&name[..k]);
        let full = &path[..base.len() + k];
        if create_write(full, b"x") != 1 {
            return Err(fail(b"split-create", i as isize));
        }
        names += 1;
    }
    let count = count_entries(base);
    if count != names as isize {
        return Err(fail(b"split-count", count));
    }
    let mut m = FsMeta::zeroed();
    if stat_meta(base, &mut m) < 0 {
        return Err(fail(b"split-stat", -1));
    }
    if (m.size as usize) < 2 * 4096 {
        return Err(fail(b"split-size", m.size as isize));
    }
    println!(
        "EXT4RW-OK split entries={} dir_size={}",
        Dec(names as i64),
        Dec(m.size as i64)
    );
    Ok(())
}

/// fill: allocate fixed-size files until ENOSPC, then prove the volume still
/// answers reads and deletes what was written so a later run has room.
fn run_fill(base: &[u8]) -> Result<(), isize> {
    let mut p = [0u8; 220];
    tick(41);
    let bs = 4096usize;
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    for b in buf[..bs].iter_mut() {
        *b = 0x5a;
    }
    let mut made = 0usize;
    let mut hit_enospc = false;
    for i in 0..512usize {
        let mut name = [0u8; 40];
        let prefix = b"/f";
        name[..2].copy_from_slice(prefix);
        let mut k = 2usize;
        let mut tmp = [0u8; 8];
        let mut digits = 0usize;
        let mut v = i;
        loop {
            tmp[digits] = b'a' + (v % 26) as u8;
            digits += 1;
            v /= 26;
            if v == 0 && digits >= 3 {
                break;
            }
            if digits == 8 {
                break;
            }
        }
        while digits > 0 {
            digits -= 1;
            name[k] = tmp[digits];
            k += 1;
        }
        name[k] = b'.';
        name[k + 1] = b'b';
        name[k + 2] = b'i';
        name[k + 3] = b'n';
        k += 4;
        let n = join(base, &name[..k], &mut p).unwrap();
        let fd = open(&p[..n], O_WRONLY | O_CREAT | O_TRUNC);
        if fd < 0 {
            if fd == ENOSPC {
                hit_enospc = true;
                break;
            }
            return Err(fail(b"fill-open", fd));
        }
        // Each file is 64 KiB (16 blocks) so a small volume reaches ENOSPC
        // well inside the 512-name loop even at 4 KiB blocks.
        let total = bs * 16;
        let mut r = 0isize;
        let mut off = 0usize;
        while off < total {
            r = write(fd as usize, &buf[..bs]);
            if r <= 0 {
                break;
            }
            off += r as usize;
        }
        let _ = close(fd as usize);
        if r < 0 {
            if r == ENOSPC {
                // A short write is a valid ENOSPC; the file keeps its prefix.
                hit_enospc = true;
                let _ = unlink(&p[..n]);
                break;
            }
            return Err(fail(b"fill-write", r));
        }
        if off < total {
            hit_enospc = true;
            break;
        }
        made += 1;
    }
    if !hit_enospc {
        return Err(fail(b"fill-no-enospc", made as isize));
    }
    println!("EXT4RW-OK enospc files={}", Dec(made as i64));

    tick(42);
    // The volume must still be readable after the full condition: the files
    // created before ENOSPC keep their content.
    if made > 0 {
        // Recompute the last created name's path: iterate again to find it.
        for i in (0..512usize).rev() {
            let mut name = [0u8; 40];
            name[0] = b'/';
            name[1] = b'f';
            let mut k = 2usize;
            let mut tmp = [0u8; 8];
            let mut digits = 0usize;
            let mut v = i;
            loop {
                tmp[digits] = b'a' + (v % 26) as u8;
                digits += 1;
                v /= 26;
                if v == 0 && digits >= 3 {
                    break;
                }
                if digits == 8 {
                    break;
                }
            }
            while digits > 0 {
                digits -= 1;
                name[k] = tmp[digits];
                k += 1;
            }
            name[k] = b'.';
            name[k + 1] = b'b';
            name[k + 2] = b'i';
            name[k + 3] = b'n';
            k += 4;
            let n = join(base, &name[..k], &mut p).unwrap();
            if exists(&p[..n]) {
                if expect_at(&p[..n], 0, &buf[..16]).is_err() {
                    return Err(fail(b"fill-read-back", i as isize));
                }
                break;
            }
        }
    }
    // Remove everything this run created so the image does not stay full.
    tick(43);
    for i in 0..512usize {
        let mut name = [0u8; 40];
        name[0] = b'/';
        name[1] = b'f';
        let mut k = 2usize;
        let mut tmp = [0u8; 8];
        let mut digits = 0usize;
        let mut v = i;
        loop {
            tmp[digits] = b'a' + (v % 26) as u8;
            digits += 1;
            v /= 26;
            if v == 0 && digits >= 3 {
                break;
            }
            if digits == 8 {
                break;
            }
        }
        while digits > 0 {
            digits -= 1;
            name[k] = tmp[digits];
            k += 1;
        }
        name[k] = b'.';
        name[k + 1] = b'b';
        name[k + 2] = b'i';
        name[k + 3] = b'n';
        k += 4;
        let n = join(base, &name[..k], &mut p).unwrap();
        if exists(&p[..n]) {
            if unlink(&p[..n]) < 0 {
                return Err(fail(b"fill-unlink", i as isize));
            }
        }
    }
    println!("EXT4RW-OK enospc-clean");
    Ok(())
}

/// verify: the bytes a previous boot wrote must still be there.
fn run_verify(base: &[u8]) -> Result<(), isize> {
    let mut p = [0u8; 220];
    tick(51);
    let n = join(base, b"/persist.txt", &mut p).unwrap();
    if expect_at(&p[..n], 0, b"persisted across remount\n").is_err() {
        return Err(fail(b"persist-bytes", -1));
    }
    let n = join(base, b"/big-persist.bin", &mut p).unwrap();
    let bs = 4096usize;
    let blocks = 12usize;
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    for blk in 0..blocks {
        read_full(&p[..n], (blk * bs) as u64, &mut buf[..bs])?;
        for (i, &b) in buf[..bs].iter().enumerate() {
            if b != ((blk + i) & 0xff) as u8 {
                return Err(fail(b"persist-big", blk as isize));
            }
        }
    }
    println!("EXT4RW-OK persist");
    Ok(())
}

fn run_persist(base: &[u8]) -> Result<(), isize> {
    let mut p = [0u8; 220];
    tick(61);
    let n = join(base, b"/persist.txt", &mut p).unwrap();
    let r = create_write(&p[..n], b"persisted across remount\n");
    if r != 25 {
        return Err(fail(b"persist-write", r));
    }
    let n = join(base, b"/big-persist.bin", &mut p).unwrap();
    let bs = 4096usize;
    let blocks = 12usize;
    let fd = open(&p[..n], O_WRONLY | O_CREAT | O_TRUNC);
    if fd < 0 {
        return Err(fail(b"persist-open", fd));
    }
    let fd = fd as usize;
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    for blk in 0..blocks {
        for (i, b) in buf[..bs].iter_mut().enumerate() {
            *b = ((blk + i) & 0xff) as u8;
        }
        let mut done = 0usize;
        while done < bs {
            let r = write(fd, &buf[done..bs]);
            if r <= 0 {
                let _ = close(fd);
                return Err(fail(b"persist-big-write", r));
            }
            done += r as usize;
        }
    }
    let _ = close(fd);
    println!("EXT4RW-OK persist-write");
    Ok(())
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let base = unsafe { argv_get(argc, argv, 1) }.unwrap_or(b"");
    let mode = unsafe { argv_get(argc, argv, 2) }.unwrap_or(b"basic");
    if base.is_empty() {
        println!("usage: ext4_rw_probe <mountpoint> [basic|big|split|fill|persist|verify]");
        return 2;
    }
    let r = match mode {
        b"basic" => run_basic(base),
        b"big" => run_big(base),
        b"split" => run_split(base),
        b"fill" => run_fill(base),
        b"persist" => run_persist(base),
        b"verify" => run_verify(base),
        _ => Err(fail(b"mode", -1)),
    };
    match r {
        Ok(()) => {
            println!("EXT4RW-RESULT PASS mode={}", core::str::from_utf8(mode).unwrap_or("?"));
            0
        }
        Err(e) => {
            print!("EXT4RW-RESULT FAIL mode=");
            write_all(1, mode);
            print!(" ({}) step={}", Dec(e as i64), Dec(unsafe { LAST_STEP } as i64));
            println!();
            1
        }
    }
}
