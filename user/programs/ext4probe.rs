// ext4probe: exercise the read-only ext2/ext3/ext4 mount through the native ABI.
//
// Usage:
//   ext4probe <mountpoint>          standard fixture (see tests/ext4)
//   ext4probe <mountpoint> deep     depth-1/depth-2 extent-tree fixture
//
// Every image is built with host `mke2fs`/`debugfs`, so the expected values
// below are the host tool's values, not the kernel's own idea of them.  The
// probe checks reads at nonzero offsets (including multi-MiB sparse holes),
// directory listing counts, fast/slow symlink targets, stat metadata, the
// mount table view and that every mutator returns the `EROFS` errno (-30)
// rather than being silently accepted or reported as a generic "unsupported".
//
// Ordering note: the fixture keeps its hard-link pair in `/links`, which the
// probe lists and stats exactly once.  `vfs::create_fs_node` only reuses a
// cached node for the same parent+name pair (that is how two hard links stay
// distinct VFS nodes), but its reuse check compares the cached node's own
// name while `link_child` prepends a new node, so a second lookup of an
// alternate hard-link name adds another sibling and a later listing repeats
// it.  That reproduces on FerrumFS2 as well, so it is a VFS node-cache
// property and not part of the ext4 driver; this probe never repeats a
// hard-link lookup.
#![no_std]
#![no_main]

include!("../userlib.rs");

const MAX_ENTS: usize = 512;
static mut IO: [u8; 64 * 1024] = [0; 64 * 1024];
static mut ENTS: [Dirent; MAX_ENTS] = [Dirent::zeroed(); MAX_ENTS];
static mut LAST_STEP: u32 = 0;

fn tick(n: u32) {
    unsafe {
        LAST_STEP = n;
    }
}

fn join(base: &[u8], suffix: &[u8], out: &mut [u8; 200]) -> Option<usize> {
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

/// Read exactly `want.len()` bytes at `off` and compare.
fn expect_at(path: &[u8], off: u64, want: &[u8]) -> Result<(), isize> {
    let fd = open_read(path)?;
    let r = lseek(fd, off as i64, SEEK_SET);
    if r < 0 {
        let _ = close(fd);
        return Err(r);
    }
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    let mut done = 0usize;
    while done < want.len() {
        let n = read(fd, &mut buf[done..want.len()]);
        if n <= 0 {
            let _ = close(fd);
            return Err(n);
        }
        done += n as usize;
    }
    let _ = close(fd);
    if &buf[..want.len()] != want {
        return Err(-1);
    }
    Ok(())
}

/// Read `len` bytes at `off` and require every byte to be zero.
fn expect_zero_at(path: &[u8], off: u64, len: usize) -> Result<(), isize> {
    let fd = open_read(path)?;
    let r = lseek(fd, off as i64, SEEK_SET);
    if r < 0 {
        let _ = close(fd);
        return Err(r);
    }
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    let mut done = 0usize;
    while done < len {
        let take = (len - done).min(buf.len());
        let n = read(fd, &mut buf[..take]);
        if n <= 0 {
            let _ = close(fd);
            return Err(n);
        }
        for &b in &buf[..n as usize] {
            if b != 0 {
                let _ = close(fd);
                return Err(-1);
            }
        }
        done += n as usize;
    }
    let _ = close(fd);
    Ok(())
}

/// Read `len` bytes at `off` and require the documented "B%04d"/"D%04d"
/// block pattern: block `n` starts with `letter + 4 digits` followed by dots.
fn expect_pattern_at(
    path: &[u8],
    block: u64,
    letter: u8,
    block_size: u64,
    len: usize,
) -> Result<(), isize> {
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    let off = block * block_size;
    let fd = open_read(path)?;
    let r = lseek(fd, off as i64, SEEK_SET);
    if r < 0 {
        let _ = close(fd);
        return Err(r);
    }
    let mut done = 0usize;
    while done < len {
        let n = read(fd, &mut buf[done..len]);
        if n <= 0 {
            let _ = close(fd);
            return Err(n);
        }
        done += n as usize;
    }
    let _ = close(fd);
    let n = block as u32;
    let want = [
        letter,
        b'0' + ((n / 1000) % 10) as u8,
        b'0' + ((n / 100) % 10) as u8,
        b'0' + ((n / 10) % 10) as u8,
        b'0' + (n % 10) as u8,
    ];
    if &buf[..5] != &want {
        return Err(-1);
    }
    for &b in &buf[5..len] {
        if b != b'.' {
            return Err(-2);
        }
    }
    Ok(())
}

fn expect_meta(
    path: &[u8],
    mode: u32,
    uid: u32,
    gid: u32,
    nlink: u32,
    size: u64,
) -> Result<(), isize> {
    let mut m = FsMeta::zeroed();
    let r = stat_meta(path, &mut m);
    if r < 0 {
        return Err(r);
    }
    if m.mode != mode || m.uid != uid || m.gid != gid || m.nlink != nlink || m.size != size {
        print!("EXT4PROBE-META-MISMATCH ");
        write_all(1, path);
        print!(
            " got mode=0o{:o} uid={} gid={} nlink={} size={}",
            m.mode,
            Dec(m.uid as i64),
            Dec(m.gid as i64),
            Dec(m.nlink as i64),
            Dec(m.size as i64)
        );
        print!(
            " want mode=0o{:o} uid={} gid={} nlink={} size={}",
            mode,
            Dec(uid as i64),
            Dec(gid as i64),
            Dec(nlink as i64),
            Dec(size as i64)
        );
        println!();
        return Err(-1);
    }
    Ok(())
}

fn expect_count(path: &[u8], want: isize) -> Result<(), isize> {
    let ents = unsafe { &mut *core::ptr::addr_of_mut!(ENTS) };
    let n = readdir(path, &mut ents[..]);
    if n != want {
        print!("EXT4PROBE-COUNT-MISMATCH ");
        write_all(1, path);
        print!(" got={} want={}", Dec(n as i64), Dec(want as i64));
        println!();
        return Err(n);
    }
    Ok(())
}

/// Count entries whose name starts with `prefix`.
fn count_where(path: &[u8], prefix: &[u8], want: isize) -> Result<(), isize> {
    let ents = unsafe { &mut *core::ptr::addr_of_mut!(ENTS) };
    let n = readdir(path, &mut ents[..]);
    if n < 0 {
        return Err(n);
    }
    let mut hit = 0isize;
    for e in ents[..(n as usize).min(MAX_ENTS)].iter() {
        let name = e.name_bytes();
        if name.len() >= prefix.len() && &name[..prefix.len()] == prefix {
            hit += 1;
        }
    }
    if hit != want {
        print!("EXT4PROBE-PREFIX-COUNT ");
        print!("got={} want={}", Dec(hit as i64), Dec(want as i64));
        println!();
        return Err(hit);
    }
    Ok(())
}

/// Every mutator must report EROFS (-30), not "unsupported" or success.
fn expect_erofs(what: &[u8], r: isize) -> Result<(), isize> {
    if r == EROFS {
        return Ok(());
    }
    print!("EXT4PROBE-NOT-EROFS ");
    write_all(1, what);
    print!(" ({})", Dec(r as i64));
    println!();
    Err(-1)
}

/// Mount-table view for `base`: kind 5 (the MountInfo ABI number), read-only,
/// with the driver's real block totals.  The test compares these bytes with
/// host `dumpe2fs`.
fn check_mount_table(base: &[u8]) -> Result<(), isize> {
    let zero = MountInfo {
        point: [0; 64],
        source: [0; 24],
        kind: 0,
        rw: 0,
        _pad: [0; 2],
        refs: 0,
        free_bytes: 0,
        total_bytes: 0,
    };
    let mut out = [zero; 16];
    let n = mounts(&mut out);
    if n < 0 {
        return Err(n);
    }
    for m in out[..(n as usize).min(out.len())].iter() {
        let point = m.point_str();
        if point != base {
            continue;
        }
        if m.kind != 5 || m.rw != 0 || m.total_bytes == 0 || m.free_bytes > m.total_bytes {
            return Err(-1);
        }
        print!(
            "EXT4PROBE-STATFS point={} kind={} rw={} free={} total={}",
            core::str::from_utf8(point).unwrap_or("?"),
            Dec(m.kind as i64),
            Dec(m.rw as i64),
            Dec(m.free_bytes as i64),
            Dec(m.total_bytes as i64)
        );
        println!();
        return Ok(());
    }
    Err(-2)
}

/// Standard fixture.  `tests/ext4/ext4_ro_test.py` builds it with
/// `mke2fs` + `debugfs` and derives the same numbers from `debugfs -R`.
fn run_standard(base: &[u8]) -> Result<(), isize> {
    let mut p = [0u8; 200];

    tick(1);
    // -- directory contents -------------------------------------------------
    // root: dir, fastlink, hello.txt, links, lost+found, many, slowlink,
    // slowtarget.txt
    let n = join(base, b"", &mut p).unwrap();
    expect_count(&p[..n], 8)?;
    // /dir: blockdev, chardev, fifo, sparse70.bin, unwritten.bin
    let n = join(base, b"/dir", &mut p).unwrap();
    expect_count(&p[..n], 5)?;
    // /many holds 320 ext4_dir_entry_2 records plus . and ..; the driver never
    // uses the htree index, so this proves the linear record walk.
    let n = join(base, b"/many", &mut p).unwrap();
    count_where(&p[..n], b"f", 320)?;

    tick(2);
    // -- small file reads at nonzero offsets, stat metadata -----------------
    let n = join(base, b"/hello.txt", &mut p).unwrap();
    let hello = &p[..n];
    expect_at(hello, 0, b"hello from ext4\n")?;
    expect_at(hello, 6, b"from ext4\n")?;
    expect_meta(hello, 0o100664, 1234, 5678, 1, 16)?;

    tick(3);
    // -- fast symlink (target in i_block, i_blocks == 0) --------------------
    let mut lp = [0u8; 200];
    let ln = join(base, b"/fastlink", &mut lp).unwrap();
    let mut target = [0u8; 128];
    let mut link_meta = FsMeta::zeroed();
    if lstat_meta(&lp[..ln], &mut link_meta) < 0 {
        return Err(-1);
    }
    if link_meta.kind != 2 || link_meta.mode & 0o170000 != 0o120000 {
        return Err(-2);
    }
    let r = readlink(&lp[..ln], &mut target);
    if r != 9 || &target[..9] != b"hello.txt" {
        return Err(r);
    }
    // Following it reads the target file's bytes.
    expect_at(&lp[..ln], 0, b"hello from ext4\n")?;

    tick(4);
    // -- slow symlink (target in a data block, i_blocks != 0) ---------------
    let mut sp = [0u8; 200];
    let sn = join(base, b"/slowlink", &mut sp).unwrap();
    let mut slow = [0u8; 200];
    let r = readlink(&sp[..sn], &mut slow);
    let want_slow: &[u8] =
        b"/dir/sparse70.bin.slow.target.that.is.long.enough.to.need.a.data.block.ok.target.more";
    if r != want_slow.len() as isize || &slow[..want_slow.len()] != want_slow {
        return Err(r);
    }

    tick(5);
    // -- 70 MiB sparse file: markers at 0, 8 MiB and 50 MiB ------------------
    let mut bigp = [0u8; 200];
    let bn = join(base, b"/dir/sparse70.bin", &mut bigp).unwrap();
    let big = &bigp[..bn];
    expect_meta(big, 0o100664, 0, 0, 1, 70 * 1024 * 1024)?;
    expect_at(big, 0, b"MARK-0\n")?;
    expect_at(big, 8 * 1024 * 1024, b"MARK-8M\n")?;
    expect_at(big, 50 * 1024 * 1024, b"MARK-50M\n")?;
    // A hole between the markers must read as zeros.
    expect_zero_at(big, 16 * 1024 * 1024, 8192)?;
    // Offset read straddling a hole boundary.
    expect_at(big, 8 * 1024 * 1024 - 4, b"\0\0\0\0MARK-8M\n")?;
    // Reading at EOF returns 0.
    let fd = open_read(big)?;
    let r = lseek(fd, (70 * 1024 * 1024) as i64, SEEK_SET);
    if r != 70 * 1024 * 1024 {
        let _ = close(fd);
        return Err(r);
    }
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    let r = read(fd, &mut buf[..16]);
    let _ = close(fd);
    if r != 0 {
        return Err(r);
    }

    // -- unwritten extent (ee_len > 0x8000) reads as zeros -------------------
    let mut up = [0u8; 200];
    let un = join(base, b"/dir/unwritten.bin", &mut up).unwrap();
    let uw = &up[..un];
    expect_meta(uw, 0o100664, 0, 0, 1, 421888)?;
    expect_at(uw, 0, b"U")?;
    expect_zero_at(uw, 100 * 4096, 8192)?;

    tick(6);
    // -- hard links: same inode, nlink from i_links_count, distinct names ---
    let mut lp2 = [0u8; 200];
    let ln2 = join(base, b"/links", &mut lp2).unwrap();
    expect_count(&lp2[..ln2], 2)?;
    let mut ap = [0u8; 200];
    let an = join(base, b"/links/a.txt", &mut ap).unwrap();
    let mut bp = [0u8; 200];
    let bn2 = join(base, b"/links/b.txt", &mut bp).unwrap();
    expect_meta(&ap[..an], 0o100644, 0, 0, 2, 20)?;
    expect_at(&ap[..an], 0, b"two names, one inode")?;
    // b.txt is looked up exactly once in this run (see the module note).
    expect_meta(&bp[..bn2], 0o100644, 0, 0, 2, 20)?;
    expect_at(&bp[..bn2], 0, b"two names, one inode")?;

    // -- block/char/fifo inodes are listed as "other" ----------------------
    for (name, want_mode) in [
        (b"/dir/blockdev".as_slice(), 0o060000u32),
        (b"/dir/chardev".as_slice(), 0o020000u32),
        (b"/dir/fifo".as_slice(), 0o010000u32),
    ] {
        let mut ep = [0u8; 200];
        let en = join(base, name, &mut ep).unwrap();
        let mut m = FsMeta::zeroed();
        if lstat_meta(&ep[..en], &mut m) < 0 {
            return Err(-1);
        }
        if m.kind != 3 || m.mode & 0o170000 != want_mode {
            return Err(-2);
        }
    }

    tick(7);
    // -- every mutator is refused with EROFS --------------------------------
    // The exact errno is checked, so a generic EOPNOTSUPP or a silent success
    // cannot pass as a read-only refusal.
    let mut mp = [0u8; 200];
    let mn = join(base, b"/hello.txt", &mut mp).unwrap();
    expect_erofs(b"unlink", unlink(&mp[..mn]))?;
    let mn = join(base, b"/dir", &mut mp).unwrap();
    expect_erofs(b"rmdir", rmdir(&mp[..mn]))?;
    let mn = join(base, b"/newdir", &mut mp).unwrap();
    expect_erofs(b"mkdir", mkdir(&mp[..mn]))?;
    let mut np = [0u8; 200];
    let nn = join(base, b"/renamed.txt", &mut np).unwrap();
    let mn = join(base, b"/hello.txt", &mut mp).unwrap();
    expect_erofs(b"rename", rename(&mp[..mn], &np[..nn]))?;
    expect_erofs(b"link", link(&mp[..mn], &np[..nn]))?;
    expect_erofs(b"symlink", symlink(b"hello.txt", &np[..nn]))?;
    expect_erofs(b"chmod", chmod(&mp[..mn], 0o600))?;
    expect_erofs(b"chown", chown(&mp[..mn], 0, 0))?;
    // open for write must fail before a descriptor exists.
    expect_erofs(b"open O_WRONLY", open(&mp[..mn], O_WRONLY))?;
    expect_erofs(b"open O_RDWR", open(&mp[..mn], O_RDWR))?;

    tick(8);
    // Nothing above may have changed the directory.
    let n = join(base, b"", &mut p).unwrap();
    expect_count(&p[..n], 8)?;
    let n = join(base, b"/dir", &mut p).unwrap();
    expect_count(&p[..n], 5)?;

    // O_CREAT of a brand-new name creates nothing and reports EROFS.
    let mn = join(base, b"/created.txt", &mut mp).unwrap();
    expect_erofs(b"open O_CREAT", open(&mp[..mn], O_WRONLY | O_CREAT))?;
    // SYS_WRITE_FILE creates/replaces content; it must be refused too.
    expect_erofs(b"write_file", write_file(&mp[..mn], b"x"))?;
    let n = join(base, b"", &mut p).unwrap();
    expect_count(&p[..n], 8)?;

    tick(9);
    check_mount_table(base)?;
    Ok(())
}

/// Deep extent-tree fixture: `/deep.bin` uses a depth-2 tree and
/// `/depth1.bin` a depth-1 tree.  Both are 1 KiB-block files with 1024-byte
/// blocks; `punch`ed blocks are holes and must read as zeros.
fn run_deep(base: &[u8]) -> Result<(), isize> {
    let mut p = [0u8; 200];
    tick(11);
    let n = join(base, b"", &mut p).unwrap();
    expect_count(&p[..n], 4)?; // deep.bin, depth1.bin, hello.txt, lost+found

    tick(12);
    // depth-2 tree: 2048 blocks, odd blocks punched out.
    let mut dp = [0u8; 200];
    let dn = join(base, b"/deep.bin", &mut dp).unwrap();
    let deep = &dp[..dn];
    expect_meta(deep, 0o100664, 0, 0, 1, 2048 * 1024)?;
    for block in [0u64, 2, 510, 512, 1022, 1024, 1534, 2046] {
        expect_pattern_at(deep, block, b'B', 1024, 64)?;
    }
    for block in [1u64, 3, 511, 513, 1023, 1025, 1535, 2047] {
        expect_zero_at(deep, block * 1024, 1024)?;
    }

    tick(13);
    // depth-1 tree: 600 blocks, every third block punched out.
    let mut d1p = [0u8; 200];
    let d1n = join(base, b"/depth1.bin", &mut d1p).unwrap();
    let d1 = &d1p[..d1n];
    expect_meta(d1, 0o100664, 0, 0, 1, 600 * 1024)?;
    for block in [0u64, 1, 2, 300, 301, 597, 598, 599] {
        if block % 3 == 1 {
            expect_zero_at(d1, block * 1024, 1024)?;
        } else {
            expect_pattern_at(d1, block, b'D', 1024, 64)?;
        }
    }

    tick(14);
    let n = join(base, b"/hello.txt", &mut p).unwrap();
    expect_at(&p[..n], 0, b"hello from ext4\n")?;
    check_mount_table(base)?;
    Ok(())
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let base = unsafe { argv_get(argc, argv, 1) }.unwrap_or(b"");
    if base.is_empty() {
        println!("usage: ext4probe <mountpoint> [deep]");
        return 2;
    }
    let deep = argc > 2 && unsafe { argv_get(argc, argv, 2) } == Some(b"deep".as_slice());
    let r = if deep { run_deep(base) } else { run_standard(base) };
    match r {
        Ok(()) => {
            if deep {
                println!("EXT4PROBE-DEEP-OK");
            } else {
                println!("EXT4PROBE-OK");
            }
            0
        }
        Err(e) => {
            print!("EXT4PROBE-ERR ");
            write_all(1, base);
            print!(" ({}) step={}", Dec(e as i64), Dec(unsafe { LAST_STEP } as i64));
            println!();
            1
        }
    }
}
