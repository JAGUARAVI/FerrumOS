// ntfs_probe: exercise the read-only NTFS mount through the native ABI.
//
// Usage:
//   ntfs_probe <mountpoint> main    4 KiB-cluster fixture, index allocation,
//                                   sparse file, hard links, Unicode names
//   ntfs_probe <mountpoint> frag    300-run $DATA split across extension
//                                   records by $ATTRIBUTE_LIST
//   ntfs_probe <mountpoint> small   512-byte clusters, 8-cluster INDX blocks
//   ntfs_probe <mountpoint> dirty   a $Volume dirty-flag fixture (still ro)
//
// The fixtures are built by tests/ntfs/ntfs_test.py with host `mkfs.ntfs`
// and `ntfs-3g`; every expected byte/hash/size/name/time is compared by that
// script against `ntfscat`, `ntfsls`, `ntfsinfo` and the raw boot sector, not
// against this probe's own idea of the image.  This probe prints observations
// (`NTFSPROBE-...`) and checks the driver-defined invariants: mode/uid/gid,
// the mount-table kind, and that every mutator returns EROFS (-30).
#![no_std]
#![no_main]

include!("../../user/userlib.rs");

const MAX_ENTS: usize = 2048;
static mut IO: [u8; 64 * 1024] = [0; 64 * 1024];
static mut ENTS: [Dirent; MAX_ENTS] = [Dirent::zeroed(); MAX_ENTS];
static mut LAST_STEP: u32 = 0;

/// `mount::FsKind::Ntfs` as the `MountInfo.kind` value the kernel reports
/// (the enum ordinal plus one): Mem=1, Fat32=2, FerrumFs2=3, Devtmpfs=4,
/// Ext4=5, Exfat=6, Ntfs=7.  The exFAT merge inserted `Exfat` before `Ntfs`,
/// so this moved from 6 to 7; the host test's `check_mount` checks the same
/// value.  Keeping it in one named constant means a future insertion is one
/// edit, not five.
const NTFS_MOUNT_KIND: u8 = 7;

const HELLO: &[u8] = b"hello from ntfs\n";
const README: &[u8] = b"eight point three\n";
const NESTED: &[u8] = b"nested file in dir\n";
const DEEPER: &[u8] = b"deeply nested\n";
const LINKME: &[u8] = b"two names, one inode";
const CAFE_CONTENT: &[u8] = b"unicode name\n";
const ROCKET_CONTENT: &[u8] = b"rocket\n";
const ROCKET_NAME: &[u8] = "/🚀.txt".as_bytes();
const BIG_SIZE: u64 = 20000;
const LONG_SIZE: u64 = 4040;
const SPARSE_SIZE: u64 = 1024 * 1024;

fn tick(n: u32) {
    unsafe {
        LAST_STEP = n;
    }
}

fn join(base: &[u8], suffix: &[u8], out: &mut [u8; 240]) -> Option<usize> {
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

fn expect_eof(path: &[u8], size: u64) -> Result<(), isize> {
    let fd = open_read(path)?;
    let r = lseek(fd, size as i64, SEEK_SET);
    if r != size as isize {
        let _ = close(fd);
        return Err(r);
    }
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    let n = read(fd, &mut buf[..16]);
    let _ = close(fd);
    if n != 0 {
        return Err(n);
    }
    Ok(())
}

fn fnv1a(h: u64, data: &[u8]) -> u64 {
    let mut h = h;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Stat, print the observation, and check the driver-defined mode/uid/gid.
fn stat_line(path: &[u8]) -> Result<FsMeta, isize> {
    let mut m = FsMeta::zeroed();
    let r = stat_meta(path, &mut m);
    if r < 0 {
        return Err(r);
    }
    print!(
        "NTFSPROBE-STAT ino={} size={} mode=0o{:o} uid={} gid={} nlink={} atime={} mtime={} ctime={} kind={} path=",
        m.ino,
        Dec(m.size as i64),
        m.mode,
        Dec(m.uid as i64),
        Dec(m.gid as i64),
        Dec(m.nlink as i64),
        Dec(m.atime as i64),
        Dec(m.mtime as i64),
        Dec(m.ctime as i64),
        Dec(m.kind as i64)
    );
    write_all(1, path);
    println!();
    let want_mode = if m.kind == 1 { 0o040755 } else { 0o100644 };
    if m.mode != want_mode || m.uid != 0 || m.gid != 0 {
        print!("NTFSPROBE-META-BAD mode=0o{:o} uid={} gid={} path=", m.mode, Dec(m.uid as i64), Dec(m.gid as i64));
        write_all(1, path);
        println!();
        return Err(-1);
    }
    Ok(m)
}

/// Read the whole file, print its size and FNV-1a hash, and check that the
/// number of bytes read equals the stat size.
fn hash_file(path: &[u8]) -> Result<u64, isize> {
    let m = stat_line(path)?;
    let fd = open_read(path)?;
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut total = 0u64;
    loop {
        let n = read(fd, buf);
        if n < 0 {
            let _ = close(fd);
            return Err(n);
        }
        if n == 0 {
            break;
        }
        h = fnv1a(h, &buf[..n as usize]);
        total += n as u64;
    }
    let _ = close(fd);
    if total != m.size {
        print!("NTFSPROBE-SIZE-MISMATCH read={} stat={} path=", Dec(total as i64), Dec(m.size as i64));
        write_all(1, path);
        println!();
        return Err(-1);
    }
    print!("NTFSPROBE-HASH size={} fnv=0x{:016x} path=", Dec(total as i64), h);
    write_all(1, path);
    println!();
    Ok(h)
}

fn list_dir(path: &[u8]) -> Result<isize, isize> {
    let ents = unsafe { &mut *core::ptr::addr_of_mut!(ENTS) };
    let n = readdir(path, &mut ents[..]);
    if n < 0 {
        return Err(n);
    }
    print!("NTFSPROBE-LIST count={} path=", Dec(n as i64));
    write_all(1, path);
    println!();
    for e in ents[..(n as usize).min(MAX_ENTS)].iter() {
        print!("NTFSPROBE-NAME name=");
        write_all(1, e.name_bytes());
        print!(" path=");
        write_all(1, path);
        println!();
    }
    Ok(n)
}

fn expect_count(path: &[u8], want: isize) -> Result<(), isize> {
    let n = list_dir(path)?;
    if n != want {
        print!("NTFSPROBE-COUNT-MISMATCH got={} want={} path=", Dec(n as i64), Dec(want as i64));
        write_all(1, path);
        println!();
        return Err(n);
    }
    Ok(())
}

fn expect_erofs(what: &[u8], r: isize) -> Result<(), isize> {
    print!("NTFSPROBE-EROFS op=");
    write_all(1, what);
    print!(" rc={}", Dec(r as i64));
    println!();
    if r == EROFS {
        Ok(())
    } else {
        Err(-1)
    }
}

fn case_ok(path: &[u8], want_size: u64) -> Result<(), isize> {
    let mut m = FsMeta::zeroed();
    let r = stat_meta(path, &mut m);
    if r < 0 || m.size != want_size {
        print!("NTFSPROBE-CASE-BAD rc={} size={} path=", Dec(r as i64), Dec(m.size as i64));
        write_all(1, path);
        println!();
        return Err(-1);
    }
    print!("NTFSPROBE-CASE ok=1 path=");
    write_all(1, path);
    println!();
    Ok(())
}

fn mount_line(base: &[u8], want_kind: u8) -> Result<(), isize> {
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
        if m.point_str() != base {
            continue;
        }
        print!(
            "NTFSPROBE-MOUNT kind={} rw={} free={} total={} path=",
            Dec(m.kind as i64),
            Dec(m.rw as i64),
            Dec(m.free_bytes as i64),
            Dec(m.total_bytes as i64)
        );
        write_all(1, base);
        println!();
        if m.kind != want_kind || m.rw != 0 || m.total_bytes == 0 || m.free_bytes > m.total_bytes {
            return Err(-1);
        }
        return Ok(());
    }
    Err(-2)
}

fn pattern_at(path: &[u8], block: u64, letter: u8, block_size: u64, len: usize) -> Result<(), isize> {
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    let fd = open_read(path)?;
    let r = lseek(fd, (block * block_size) as i64, SEEK_SET);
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
    let v = block as u32;
    let want = [
        letter,
        b'0' + ((v / 1000) % 10) as u8,
        b'0' + ((v / 100) % 10) as u8,
        b'0' + ((v / 10) % 10) as u8,
        b'0' + (v % 10) as u8,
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

fn check_main(base: &[u8]) -> Result<(), isize> {
    let mut p = [0u8; 240];

    tick(1);
    mount_line(base, NTFS_MOUNT_KIND)?;

    // Directory listings: the root (11 entries), dir/sub, the 300-entry
    // `many` directory that forces $INDEX_ALLOCATION, and the hard-link dir.
    expect_count(base, 11)?;
    let n = join(base, b"/dir", &mut p).unwrap();
    expect_count(&p[..n], 2)?;
    let n = join(base, b"/dir/sub", &mut p).unwrap();
    expect_count(&p[..n], 1)?;
    let n = join(base, b"/many", &mut p).unwrap();
    expect_count(&p[..n], 300)?;
    let n = join(base, b"/links", &mut p).unwrap();
    expect_count(&p[..n], 2)?;
    let n = join(base, b"/dir", &mut p).unwrap();
    stat_line(&p[..n])?;

    tick(2);
    let n = join(base, b"/hello.txt", &mut p).unwrap();
    let hello = &p[..n];
    expect_at(hello, 0, HELLO)?;
    expect_at(hello, 6, b"from ntfs\n")?;
    hash_file(hello)?;
    expect_eof(hello, HELLO.len() as u64)?;

    let n = join(base, b"/README.TXT", &mut p).unwrap();
    let readme = &p[..n];
    expect_at(readme, 0, README)?;
    hash_file(readme)?;

    tick(3);
    let n = join(base, b"/Long File Name With Spaces.txt", &mut p).unwrap();
    let long = &p[..n];
    hash_file(long)?;
    for block in [0u64, 1, 20, 39] {
        pattern_at(long, block, b'L', 101, 101)?;
    }

    let n = join(base, b"/caf\xc3\xa9.txt", &mut p).unwrap();
    let cafe = &p[..n];
    expect_at(cafe, 0, CAFE_CONTENT)?;
    hash_file(cafe)?;

    let mut rp = [0u8; 240];
    let n = join(base, ROCKET_NAME, &mut rp).unwrap();
    let rocket = &rp[..n];
    expect_at(rocket, 0, ROCKET_CONTENT)?;
    hash_file(rocket)?;

    tick(4);
    // big.bin: 20000 bytes, 512-byte pattern blocks, crosses cluster edges.
    let n = join(base, b"/big.bin", &mut p).unwrap();
    let big = &p[..n];
    let m = stat_line(big)?;
    if m.size != BIG_SIZE {
        return Err(-3);
    }
    for block in [0u64, 1, 7, 38] {
        pattern_at(big, block, b'B', 512, 512)?;
    }
    // The final partial block: "B0039" + 27 dots.
    pattern_at(big, 39, b'B', 512, 32)?;
    expect_at(big, 512 * 38, b"B0038")?;
    expect_eof(big, BIG_SIZE)?;
    hash_file(big)?;

    // empty.bin has no $DATA runs and reads 0 at offset 0.
    let n = join(base, b"/empty.bin", &mut p).unwrap();
    let empty = &p[..n];
    let m = stat_line(empty)?;
    if m.size != 0 {
        return Err(-4);
    }
    expect_eof(empty, 0)?;
    hash_file(empty)?;

    tick(5);
    // Sparse file: three data clusters, sparse runs in between, and a final
    // cluster whose last byte is past the initialized-size boundary.
    let n = join(base, b"/sparse.bin", &mut p).unwrap();
    let sparse = &p[..n];
    let m = stat_line(sparse)?;
    if m.size != SPARSE_SIZE {
        return Err(-5);
    }
    expect_at(sparse, 0, b"MARK-0\n")?;
    expect_zero_at(sparse, 4096, 65536)?;
    expect_at(sparse, 524288, b"MARK-512K\n")?;
    expect_zero_at(sparse, 524288 + 16, 65536)?;
    expect_at(sparse, 1048566, b"MARK-END\n")?;
    // Byte 1048575 is in the last cluster but past initialized_size (the
    // fixture's truncate leaves the last byte uninitialized): zero, not a
    // fabricated byte from the allocated cluster.
    expect_zero_at(sparse, 1048575, 1)?;
    expect_eof(sparse, SPARSE_SIZE)?;
    hash_file(sparse)?;

    tick(6);
    let n = join(base, b"/dir/nested.txt", &mut p).unwrap();
    expect_at(&p[..n], 0, NESTED)?;
    hash_file(&p[..n])?;
    let n = join(base, b"/dir/sub/deeper.txt", &mut p).unwrap();
    expect_at(&p[..n], 0, DEEPER)?;
    hash_file(&p[..n])?;

    // Hard links: two names, one MFT record, nlink 2, identical bytes.
    let mut ap = [0u8; 240];
    let an = join(base, b"/links/a.txt", &mut ap).unwrap();
    let a = &ap[..an];
    let ma = stat_line(a)?;
    let mut bp = [0u8; 240];
    let bn = join(base, b"/links/b.txt", &mut bp).unwrap();
    let b = &bp[..bn];
    let mb = stat_line(b)?;
    if ma.ino != mb.ino || ma.nlink != 2 || mb.nlink != 2 || ma.size != LINKME.len() as u64 {
        print!(
            "NTFSPROBE-LINK-BAD ino1={} ino2={} nlink1={} nlink2={} size={}",
            ma.ino,
            mb.ino,
            Dec(ma.nlink as i64),
            Dec(mb.nlink as i64),
            Dec(ma.size as i64)
        );
        println!();
        return Err(-6);
    }
    expect_at(a, 0, LINKME)?;
    expect_at(b, 0, LINKME)?;
    hash_file(a)?;
    hash_file(b)?;

    tick(7);
    // Case-insensitive lookup uses the $UpCase table (the É/é pair and the
    // mixed-case long name are non-ASCII/ASCII coverage).
    let mut cp = [0u8; 240];
    let n = join(base, b"/HELLO.TXT", &mut cp).unwrap();
    case_ok(&cp[..n], HELLO.len() as u64)?;
    let n = join(base, b"/ReadMe.TxT", &mut cp).unwrap();
    case_ok(&cp[..n], README.len() as u64)?;
    let n = join(base, b"/long file name with spaces.txt", &mut cp).unwrap();
    case_ok(&cp[..n], LONG_SIZE)?;
    let n = join(base, b"/DIR/NESTED.TXT", &mut cp).unwrap();
    case_ok(&cp[..n], NESTED.len() as u64)?;
    let n = join(base, b"/CAF\xc3\x89.TXT", &mut cp).unwrap();
    case_ok(&cp[..n], CAFE_CONTENT.len() as u64)?;

    tick(8);
    // Every mutator must report EROFS (-30), not EOPNOTSUPP or success.
    let mut mp = [0u8; 240];
    let mn = join(base, b"/hello.txt", &mut mp).unwrap();
    expect_erofs(b"unlink", unlink(&mp[..mn]))?;
    let mn = join(base, b"/dir", &mut mp).unwrap();
    expect_erofs(b"rmdir", rmdir(&mp[..mn]))?;
    let mn = join(base, b"/newdir", &mut mp).unwrap();
    expect_erofs(b"mkdir", mkdir(&mp[..mn]))?;
    let mut np = [0u8; 240];
    let nn = join(base, b"/renamed.txt", &mut np).unwrap();
    let mn = join(base, b"/hello.txt", &mut mp).unwrap();
    expect_erofs(b"rename", rename(&mp[..mn], &np[..nn]))?;
    expect_erofs(b"link", link(&mp[..mn], &np[..nn]))?;
    expect_erofs(b"symlink", symlink(b"hello.txt", &np[..nn]))?;
    expect_erofs(b"chmod", chmod(&mp[..mn], 0o600))?;
    expect_erofs(b"chown", chown(&mp[..mn], 0, 0))?;
    expect_erofs(b"open O_WRONLY", open(&mp[..mn], O_WRONLY))?;
    expect_erofs(b"open O_RDWR", open(&mp[..mn], O_RDWR))?;
    let mn = join(base, b"/created.txt", &mut mp).unwrap();
    expect_erofs(b"open O_CREAT", open(&mp[..mn], O_WRONLY | O_CREAT))?;
    expect_erofs(b"write_file", write_file(&mp[..mn], b"x"))?;

    tick(9);
    // Nothing above may have changed the directory.
    let n = list_dir(base)?;
    print!("NTFSPROBE-FINAL count={}", Dec(n as i64));
    println!();
    if n != 11 {
        return Err(-7);
    }
    mount_line(base, NTFS_MOUNT_KIND)?;
    Ok(())
}

fn check_frag(base: &[u8]) -> Result<(), isize> {
    let mut p = [0u8; 240];
    tick(21);
    mount_line(base, NTFS_MOUNT_KIND)?;
    expect_count(base, 2)?;
    let n = join(base, b"/frag2.bin", &mut p).unwrap();
    let frag = &p[..n];
    let m = stat_line(frag)?;
    if m.size != 300 * 4096 {
        return Err(-1);
    }
    for block in [0u64, 1, 2, 161, 162, 200, 299] {
        pattern_at(frag, block, b'F', 4096, 4096)?;
    }
    expect_at(frag, 4096 * 161, b"F0161")?;
    expect_at(frag, 4096 * 162, b"F0162")?;
    expect_eof(frag, 300 * 4096)?;
    hash_file(frag)?;
    let n = join(base, b"/hello.txt", &mut p).unwrap();
    expect_at(&p[..n], 0, HELLO)?;
    hash_file(&p[..n])?;
    tick(22);
    Ok(())
}

fn check_small(base: &[u8]) -> Result<(), isize> {
    let mut p = [0u8; 240];
    tick(31);
    mount_line(base, NTFS_MOUNT_KIND)?;
    expect_count(base, 3)?;
    let n = join(base, b"/hello.txt", &mut p).unwrap();
    expect_at(&p[..n], 0, HELLO)?;
    hash_file(&p[..n])?;
    let n = join(base, b"/big.bin", &mut p).unwrap();
    let big = &p[..n];
    let m = stat_line(big)?;
    if m.size != BIG_SIZE {
        return Err(-1);
    }
    pattern_at(big, 0, b'B', 512, 512)?;
    pattern_at(big, 38, b'B', 512, 512)?;
    pattern_at(big, 39, b'B', 512, 32)?;
    hash_file(big)?;
    let n = join(base, b"/dir/nested.txt", &mut p).unwrap();
    expect_at(&p[..n], 0, NESTED)?;
    hash_file(&p[..n])?;
    let n = join(base, b"/dir", &mut p).unwrap();
    expect_count(&p[..n], 1)?;
    tick(32);
    Ok(())
}

/// 4Kn NVMe volume: same root/nested/big layout as `check_small`, proving a
/// 4096-byte boot-sector NTFS volume mounts over the 4096-byte device path
/// (every LCN, MFT record and INDX block is addressed in bytes).
fn check_4kn(base: &[u8]) -> Result<(), isize> {
    let mut p = [0u8; 240];
    tick(51);
    mount_line(base, NTFS_MOUNT_KIND)?;
    expect_count(base, 3)?;
    let n = join(base, b"/hello.txt", &mut p).unwrap();
    expect_at(&p[..n], 0, HELLO)?;
    hash_file(&p[..n])?;
    let n = join(base, b"/big.bin", &mut p).unwrap();
    let big = &p[..n];
    let m = stat_line(big)?;
    if m.size != BIG_SIZE {
        return Err(-1);
    }
    pattern_at(big, 0, b'B', 512, 512)?;
    pattern_at(big, 39, b'B', 512, 32)?;
    hash_file(big)?;
    let n = join(base, b"/dir/nested.txt", &mut p).unwrap();
    expect_at(&p[..n], 0, NESTED)?;
    hash_file(&p[..n])?;
    let n = join(base, b"/dir", &mut p).unwrap();
    expect_count(&p[..n], 1)?;
    // The volume is read-only: a mutator must fail.
    let mut mp = [0u8; 240];
    let mn = join(base, b"/hello.txt", &mut mp).unwrap();
    expect_erofs(b"unlink", unlink(&mp[..mn]))?;
    tick(52);
    Ok(())
}

fn check_dirty(base: &[u8]) -> Result<(), isize> {
    let mut p = [0u8; 240];
    tick(41);
    mount_line(base, NTFS_MOUNT_KIND)?;
    expect_count(base, 3)?;
    let n = join(base, b"/hello.txt", &mut p).unwrap();
    expect_at(&p[..n], 0, HELLO)?;
    hash_file(&p[..n])?;
    let n = join(base, b"/big.bin", &mut p).unwrap();
    hash_file(&p[..n])?;
    // The dirty volume is still mounted read-only; a mutator must be EROFS.
    let mut mp = [0u8; 240];
    let mn = join(base, b"/hello.txt", &mut mp).unwrap();
    expect_erofs(b"unlink", unlink(&mp[..mn]))?;
    tick(42);
    Ok(())
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let base = unsafe { argv_get(argc, argv, 1) }.unwrap_or(b"");
    if base.is_empty() {
        println!("usage: ntfs_probe <mountpoint> main|frag|small|dirty|4kn");
        return 2;
    }
    let mode = unsafe { argv_get(argc, argv, 2) }.unwrap_or(b"main");
    let r = match mode {
        b"main" => check_main(base),
        b"frag" => check_frag(base),
        b"small" => check_small(base),
        b"dirty" => check_dirty(base),
        b"4kn" => check_4kn(base),
        _ => {
            println!("ntfs_probe: unknown mode");
            return 2;
        }
    };
    match r {
        Ok(()) => {
            println!("NTFSPROBE-OK");
            0
        }
        Err(e) => {
            print!("NTFSPROBE-ERR ({}) step={} path=", Dec(e as i64), Dec(unsafe { LAST_STEP } as i64));
            write_all(1, base);
            println!();
            1
        }
    }
}
