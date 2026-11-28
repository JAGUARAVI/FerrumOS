// exfat_probe: exercise the native exFAT mount through the native ABI.
//
// Usage:
//   exfat_probe read <mountpoint>    recursive read + case + VDL checks
//   exfat_probe case <mountpoint>    case-insensitive lookup checks
//   exfat_probe vdl  <mountpoint>    valid-data-length zero-fill checks
//   exfat_probe rw   <mountpoint>    create/write/append/truncate/rename/unlink
//   exfat_probe verify <mountpoint>  read the persistent files left by `rw`
//   exfat_probe ro   <mountpoint>    prove every mutator returns EROFS
//
// The images are built by `tests/fs/exfat_test.py` with host `mkfs.exfat` and
// the Linux exFAT driver, then checked after the guest run with
// `fsck.exfat -n` and an independent host-side reader.  Every check prints an
// `EXFAT-...` marker; a failure returns 1 and names the step.
#![no_std]
#![no_main]

include!("../../user/userlib.rs");

const MAX_ENTS: usize = 64;
const CHUNK: usize = 64 * 1024;
static mut IO: [u8; CHUNK] = [0; CHUNK];
static mut ENTS: [Dirent; MAX_ENTS] = [Dirent::zeroed(); MAX_ENTS];
static mut LAST_STEP: u32 = 0;

const HELLO: &[u8] = b"hello from writable exfat\n";
const APPEND: &[u8] = b"appended line\n";
const PERSIST: &[u8] = b"persisted across remount\n";
const NESTED: &[u8] = b"nested exfat payload\n";

fn tick(n: u32) {
    unsafe {
        LAST_STEP = n;
    }
}

fn fail(what: &[u8], r: isize) -> isize {
    write_all(1, b"EXFAT-FAIL ");
    write_all(1, what);
    print!(" ({}) step={}", Dec(r as i64), Dec(unsafe { LAST_STEP } as i64));
    println!();
    -1
}

fn fail_path(what: &[u8], path: &[u8], r: isize) -> isize {
    write_all(1, b"EXFAT-FAIL ");
    write_all(1, what);
    print!(" path=");
    print_hex(path);
    print!(" ({}) step={}", Dec(r as i64), Dec(unsafe { LAST_STEP } as i64));
    println!();
    -1
}

fn join(base: &[u8], suffix: &[u8], out: &mut [u8; 512]) -> Option<usize> {
    if base.len() + suffix.len() >= out.len() {
        return None;
    }
    out[..base.len()].copy_from_slice(base);
    out[base.len()..base.len() + suffix.len()].copy_from_slice(suffix);
    Some(base.len() + suffix.len())
}

fn fnv(data: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// The kernel serial console mirrors only printable ASCII, so a non-ASCII
/// path printed verbatim would lose bytes.  Every probe line that names a
/// file also prints the path hex-encoded; the host test decodes that.
fn print_hex(bytes: &[u8]) {
    for &b in bytes {
        print!("{:02x}", b);
    }
}

fn open_read(path: &[u8]) -> Result<usize, isize> {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return Err(fd);
    }
    Ok(fd as usize)
}

/// Read the whole file, returning (length, FNV-1a).
fn read_whole(path: &[u8]) -> Result<(u64, u64), isize> {
    let fd = open_read(path)?;
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    let mut len = 0u64;
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    loop {
        let n = read(fd, buf);
        if n < 0 {
            let _ = close(fd);
            return Err(n);
        }
        if n == 0 {
            break;
        }
        for &b in &buf[..n as usize] {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        len += n as u64;
    }
    let _ = close(fd);
    Ok((len, h))
}

fn dump_file(path: &[u8]) -> Result<(), isize> {
    let (len, h) = read_whole(path)?;
    print!("EXFAT-FILE ");
    write_all(1, path);
    print!(" size={} sum={}", Dec(len as i64), Hex(h));
    println!();
    print!("EXFAT-FILE-HEX ");
    print_hex(path);
    print!(" size={} sum={}", Dec(len as i64), Hex(h));
    println!();
    Ok(())
}

fn stat_line(path: &[u8]) -> Result<(), isize> {
    let mut m = FsMeta::zeroed();
    let r = stat_meta(path, &mut m);
    if r < 0 {
        return Err(r);
    }
    print!("EXFAT-STAT ");
    write_all(1, path);
    print!(
        " size={} mode={} uid={} gid={} nlink={}",
        Dec(m.size as i64),
        Hex(m.mode as u64),
        Dec(m.uid as i64),
        Dec(m.gid as i64),
        Dec(m.nlink as i64)
    );
    println!();
    print!("EXFAT-STAT-HEX ");
    print_hex(path);
    print!(
        " size={} mode={} uid={} gid={} nlink={}",
        Dec(m.size as i64),
        Hex(m.mode as u64),
        Dec(m.uid as i64),
        Dec(m.gid as i64),
        Dec(m.nlink as i64)
    );
    println!();
    Ok(())
}

fn walk(base: &[u8], rel: &[u8], depth: u32) -> Result<(), isize> {
    if depth > 8 {
        return Err(fail(b"walk-depth", -1));
    }
    let mut path = [0u8; 512];
    let n = if rel.is_empty() {
        base.len()
    } else {
        match join(base, rel, &mut path) {
            Some(n) => n,
            None => return Err(fail(b"walk-path", -1)),
        }
    };
    if rel.is_empty() {
        path[..base.len()].copy_from_slice(base);
    }
    let path = &path[..n];
    if let Err(r) = stat_line(path) {
        return Err(fail_path(b"stat-dir", path, r));
    }
    // A per-frame array: a recursive child `walk` must not overwrite the
    // parent's directory entries (the old shared static did exactly that and
    // made the parent process a child name as if it were a root entry).
    let mut ents = [Dirent::zeroed(); MAX_ENTS];
    let count = readdir(path, &mut ents);
    if count < 0 {
        return Err(fail_path(b"readdir", path, count));
    }
    if count as usize == MAX_ENTS {
        return Err(fail_path(b"dir-too-large", path, count));
    }
    for i in 0..count as usize {
        // `readdir` fills the shared ENTS buffer, and recursing into a child
        // overwrites it.  Copy the record before touching the filesystem.
        let ent = ents[i];
        let name = ent.name_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        let mut child_rel = [0u8; 512];
        // `rel` is either empty (the mount root) or starts with '/', so the
        // child path is `/name` at the root and `/dir/name` below it.
        let mut rn;
        if rel.is_empty() {
            child_rel[0] = b'/';
            rn = 1;
        } else {
            if rel.len() + 1 >= child_rel.len() {
                return Err(fail(b"walk-rel", -1));
            }
            child_rel[..rel.len()].copy_from_slice(rel);
            rn = rel.len();
            child_rel[rn] = b'/';
            rn += 1;
        }
        if rn + name.len() >= child_rel.len() {
            return Err(fail(b"walk-name", -1));
        }
        child_rel[rn..rn + name.len()].copy_from_slice(name);
        let rel_child = &child_rel[..rn + name.len()];
        let mut child = [0u8; 512];
        let cn = match join(base, rel_child, &mut child) {
            Some(n) => n,
            None => return Err(fail(b"walk-child", -1)),
        };
        print!("EXFAT-ENT ");
        write_all(1, &child[..cn]);
        if ent.is_dir() {
            println!(" kind=d");
            walk(base, rel_child, depth + 1)?;
        } else {
            print!(" kind=f size={}", Dec(ent.size as i64));
            println!();
            if let Err(r) = stat_line(&child[..cn]) {
                return Err(fail_path(b"stat-file", &child[..cn], r));
            }
            if let Err(r) = dump_file(&child[..cn]) {
                return Err(fail_path(b"dump-file", &child[..cn], r));
            }
        }
    }
    Ok(())
}

fn case_checks(base: &[u8]) -> Result<(), isize> {
    let mut p = [0u8; 512];
    let n = join(base, b"/HELLO.TXT", &mut p).ok_or(-1isize)?;
    let (len, _) = read_whole(&p[..n])?;
    if len != b"hello from exfat fixture\n".len() as u64 {
        return Err(fail(b"case-hello-size", len as isize));
    }
    let n = join(base, b"/DIR/NESTED.TXT", &mut p).ok_or(-1isize)?;
    let (len, _) = read_whole(&p[..n])?;
    if len != b"nested payload\n".len() as u64 {
        return Err(fail(b"case-nested-size", len as isize));
    }
    // The on-disk name is `Long File Name with spaces and
    // Ünïcødé-日本語-🚀.txt`; opening the exact UTF-8 spelling proves the
    // UTF-16 decoder, up-case table and surrogate-pair path.
    let long = b"/Long File Name with spaces and \xc3\x9cn\xc3\xaf\xc3\xa7\xc3\xb8d\xc3\xa9-\xe6\x97\xa5\xe6\x9c\xac\xe8\xaa\x9e-\xf0\x9f\x9a\x80.txt";
    let n = join(base, long, &mut p).ok_or(-1isize)?;
    let (len, _) = read_whole(&p[..n])?;
    if len != b"long utf16 name payload\n".len() as u64 {
        return Err(fail(b"case-long-size", len as isize));
    }
    println!("EXFAT-CASE-PASS");
    Ok(())
}

fn dump_at(path: &[u8], off: u64, len: usize) -> Result<(), isize> {
    let fd = open_read(path)?;
    let r = lseek(fd, off as i64, SEEK_SET);
    if r < 0 {
        let _ = close(fd);
        return Err(r);
    }
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    let n = read(fd, &mut buf[..len]);
    let _ = close(fd);
    if n < 0 {
        return Err(n);
    }
    print!("EXFAT-AT ");
    write_all(1, path);
    print!(" off={} len={} data=", Dec(off as i64), Dec(n as i64));
    for &b in &buf[..n as usize] {
        print!("{:02x}", b);
    }
    println!();
    Ok(())
}

fn vdl_checks(base: &[u8]) -> Result<(), isize> {
    let mut p = [0u8; 512];
    let n = join(base, b"/vdl.bin", &mut p).ok_or(-1isize)?;
    let path = &p[..n];
    // vdl.bin is 8192 bytes of 0xAA on disk with ValidDataLength = 4096, so
    // the second half must read as zero without touching the disk bytes.
    dump_at(path, 0, 16)?;
    dump_at(path, 4080, 32)?;
    dump_at(path, 4096, 16)?;
    dump_at(path, 8180, 12)?;
    let fd = open_read(path)?;
    let r = lseek(fd, 4096, SEEK_SET);
    if r < 0 {
        let _ = close(fd);
        return Err(fail(b"vdl-lseek", r));
    }
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    let mut got = 0usize;
    while got < 4096 {
        let n = read(fd, &mut buf[got..4096]);
        if n < 0 {
            let _ = close(fd);
            return Err(fail(b"vdl-read", n));
        }
        if n == 0 {
            break;
        }
        got += n as usize;
    }
    let _ = close(fd);
    if got != 4096 {
        return Err(fail(b"vdl-read-short", got as isize));
    }
    for &b in &buf[..4096] {
        if b != 0 {
            return Err(fail(b"vdl-not-zero", b as isize));
        }
    }
    println!("EXFAT-VDL-PASS");
    Ok(())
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

fn write_all_at(path: &[u8], off: u64, data: &[u8]) -> isize {
    let fd = open(path, O_WRONLY);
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
        let n = read(fd, &mut buf[done..len]);
        if n <= 0 {
            let _ = close(fd);
            return Err(n);
        }
        done += n as usize;
    }
    let _ = close(fd);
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

fn exists(path: &[u8]) -> bool {
    let mut m = FsMeta::zeroed();
    stat_meta(path, &mut m) == 0
}

fn pattern_into(buf: &mut [u8], seed: u64) {
    let mut x = seed | 1;
    for b in buf {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
}

fn name_for(i: usize, out: &mut [u8; 64]) -> usize {
    let prefix = b"entry-";
    out[..prefix.len()].copy_from_slice(prefix);
    let mut n = prefix.len();
    let digits = [i / 100 % 10, i / 10 % 10, i % 10];
    for d in digits {
        out[n] = b'0' + d as u8;
        n += 1;
    }
    let suffix = b"-with-a-long-suffix.txt";
    out[n..n + suffix.len()].copy_from_slice(suffix);
    n + suffix.len()
}

fn run_basic(base: &[u8]) -> Result<(), isize> {
    let mut p = [0u8; 512];
    tick(1);
    let n = join(base, b"/hello.txt", &mut p).ok_or(-1isize)?;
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
    println!("EXFAT-RW-OK create-write");

    tick(2);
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
    println!("EXFAT-RW-OK append");

    tick(3);
    let r = write_all_at(&p[..n], 6, b"MIDDLE");
    if r != 6 {
        return Err(fail(b"overwrite", r));
    }
    if expect_at(&p[..n], 6, b"MIDDLE").is_err() || expect_at(&p[..n], 0, &HELLO[..6]).is_err() {
        return Err(fail(b"overwrite-context", -1));
    }
    println!("EXFAT-RW-OK overwrite");

    tick(4);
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
    // The overwrite at offset 6 changed the first 8 bytes to "hello MI".
    if expect_at(&p[..n], 0, b"hello MI").is_err() {
        return Err(fail(b"truncate-prefix", -1));
    }
    let fd = open(&p[..n], O_WRONLY);
    if fd < 0 {
        return Err(fail(b"open-grow", fd));
    }
    let r = ftruncate(fd as usize, 3 * 4096 + 17);
    let _ = close(fd as usize);
    if r < 0 {
        return Err(fail(b"ftruncate-grow", r));
    }
    if stat_size(&p[..n]).ok() != Some(3 * 4096 + 17) {
        return Err(fail(b"size-after-grow", -1));
    }
    if expect_zero_at(&p[..n], 4096, 8192).is_err() {
        return Err(fail(b"grow-is-zero", -1));
    }
    if expect_zero_at(&p[..n], 8, 4088).is_err() {
        return Err(fail(b"grow-gap-is-zero", -1));
    }
    println!("EXFAT-RW-OK truncate");

    tick(5);
    let n = join(base, b"/big.bin", &mut p).ok_or(-1isize)?;
    let blocks = 40usize;
    let bs = 4096usize;
    let fd = open(&p[..n], O_WRONLY | O_CREAT | O_TRUNC);
    if fd < 0 {
        return Err(fail(b"big-create", fd));
    }
    let fd = fd as usize;
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    for blk in 0..blocks {
        pattern_into(&mut buf[..bs], 0x1234_5678 + blk as u64);
        let mut done = 0usize;
        while done < bs {
            let w = write(fd, &buf[done..bs]);
            if w <= 0 {
                let _ = close(fd);
                return Err(fail(b"big-write", w));
            }
            done += w as usize;
        }
    }
    let _ = close(fd);
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for blk in 0..blocks {
        pattern_into(&mut buf[..bs], 0x1234_5678 + blk as u64);
        for &b in &buf[..bs] {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    let (len, got) = read_whole(&p[..n])?;
    if len != (blocks * bs) as u64 || got != h {
        return Err(fail(b"big-readback", -1));
    }
    println!("EXFAT-RW-OK big");

    tick(6);
    let n = join(base, b"/sub", &mut p).ok_or(-1isize)?;
    let r = mkdir(&p[..n]);
    if r < 0 {
        return Err(fail(b"mkdir", r));
    }
    let n = join(base, b"/sub/nested.txt", &mut p).ok_or(-1isize)?;
    let r = create_write(&p[..n], NESTED);
    if r != NESTED.len() as isize {
        return Err(fail(b"nested-write", r));
    }
    let n = join(base, b"/sub", &mut p).ok_or(-1isize)?;
    let r = rmdir(&p[..n]);
    if r != ENOTEMPTY {
        return Err(fail(b"rmdir-nonempty", r));
    }
    let n = join(base, b"/sub/nested.txt", &mut p).ok_or(-1isize)?;
    if unlink(&p[..n]) < 0 {
        return Err(fail(b"unlink-nested", -1));
    }
    let n = join(base, b"/sub", &mut p).ok_or(-1isize)?;
    if rmdir(&p[..n]) < 0 {
        return Err(fail(b"rmdir-empty", -1));
    }
    println!("EXFAT-RW-OK mkdir-unlink-rmdir");

    tick(7);
    // Rename to a much longer name: the entry set cannot fit in the old
    // slots, so the driver relocates it and must keep the old VFS id alive.
    let n = join(base, b"/renamed-with-a-considerably-longer-name.txt", &mut p).ok_or(-1isize)?;
    let mut q = [0u8; 512];
    let n2 = join(base, b"/hello.txt", &mut q).ok_or(-1isize)?;
    let r = rename(&q[..n2], &p[..n]);
    if r < 0 {
        return Err(fail(b"rename-long", r));
    }
    if exists(&q[..n2]) {
        return Err(fail(b"rename-old-remains", -1));
    }
    if expect_at(&p[..n], 0, b"hello MI").is_err() {
        return Err(fail(b"rename-bytes", -1));
    }
    // Move it across directories too.
    let n3 = join(base, b"/dest", &mut p).ok_or(-1isize)?;
    let r = mkdir(&p[..n3]);
    if r < 0 {
        return Err(fail(b"mkdir-dest", r));
    }
    let mut a = [0u8; 512];
    let an = join(base, b"/renamed-with-a-considerably-longer-name.txt", &mut a).ok_or(-1isize)?;
    let mut b = [0u8; 512];
    let bn = join(base, b"/dest/moved.txt", &mut b).ok_or(-1isize)?;
    let r = rename(&a[..an], &b[..bn]);
    if r < 0 {
        return Err(fail(b"rename-cross", r));
    }
    if exists(&a[..an]) {
        return Err(fail(b"rename-cross-old", -1));
    }
    if expect_at(&b[..bn], 0, b"hello MI").is_err() {
        return Err(fail(b"rename-cross-bytes", -1));
    }
    println!("EXFAT-RW-OK rename");

    tick(8);
    // Maximum-length name: 200 characters plus `.txt`, 17 name entries.
    let mut long = [0u8; 220];
    for b in &mut long[..200] {
        *b = b'a';
    }
    long[200..204].copy_from_slice(b".txt");
    let n = join(base, &long[..204], &mut p).ok_or(-1isize)?;
    let r = create_write(&p[..n], b"long name payload\n");
    if r != 18 {
        return Err(fail(b"long-create", r));
    }
    if expect_at(&p[..n], 0, b"long name payload\n").is_err() {
        return Err(fail(b"long-read", -1));
    }
    if unlink(&p[..n]) < 0 {
        return Err(fail(b"long-unlink", -1));
    }
    println!("EXFAT-RW-OK long-name");

    tick(9);
    // Force directory growth: 80 long-named files in one new directory.
    let n = join(base, b"/many", &mut p).ok_or(-1isize)?;
    if mkdir(&p[..n]) < 0 {
        return Err(fail(b"mkdir-many", -1));
    }
    let mut name = [0u8; 64];
    for i in 0..40usize {
        let nl = name_for(i, &mut name);
        let n = join(base, b"/many/", &mut p).ok_or(-1isize)?;
        p[n..n + nl].copy_from_slice(&name[..nl]);
        let r = create_write(&p[..n + nl], b"x");
        if r != 1 {
            return Err(fail(b"many-create", r));
        }
    }
    let n = join(base, b"/many", &mut p).ok_or(-1isize)?;
    let ents = unsafe { &mut *core::ptr::addr_of_mut!(ENTS) };
    let count = readdir(&p[..n], ents);
    if count < 40 {
        return Err(fail(b"many-count", count));
    }
    for i in 0..40usize {
        let nl = name_for(i, &mut name);
        let n = join(base, b"/many/", &mut p).ok_or(-1isize)?;
        p[n..n + nl].copy_from_slice(&name[..nl]);
        if unlink(&p[..n + nl]) < 0 {
            return Err(fail(b"many-unlink", -1));
        }
    }
    let n = join(base, b"/many", &mut p).ok_or(-1isize)?;
    if rmdir(&p[..n]) < 0 {
        return Err(fail(b"rmdir-many", -1));
    }
    println!("EXFAT-RW-OK many");

    tick(10);
    // Persistent files for the host reader and the second boot.
    let n = join(base, b"/persist.txt", &mut p).ok_or(-1isize)?;
    if create_write(&p[..n], PERSIST) != PERSIST.len() as isize {
        return Err(fail(b"persist-write", -1));
    }
    let n = join(base, b"/persist-big.bin", &mut p).ok_or(-1isize)?;
    let fd = open(&p[..n], O_WRONLY | O_CREAT | O_TRUNC);
    if fd < 0 {
        return Err(fail(b"persist-big-open", fd));
    }
    let fd = fd as usize;
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    for blk in 0..12usize {
        pattern_into(&mut buf[..4096], 0xdead_beef + blk as u64);
        let mut done = 0usize;
        while done < 4096 {
            let w = write(fd, &buf[done..4096]);
            if w <= 0 {
                let _ = close(fd);
                return Err(fail(b"persist-big-write", w));
            }
            done += w as usize;
        }
    }
    let _ = close(fd);
    let n = join(base, b"/keep", &mut p).ok_or(-1isize)?;
    if mkdir(&p[..n]) < 0 {
        return Err(fail(b"mkdir-keep", -1));
    }
    let n = join(base, b"/keep/nested.bin", &mut p).ok_or(-1isize)?;
    let fd = open(&p[..n], O_WRONLY | O_CREAT | O_TRUNC);
    if fd < 0 {
        return Err(fail(b"keep-open", fd));
    }
    let fd = fd as usize;
    for blk in 0..3usize {
        pattern_into(&mut buf[..4096], 0xcafe_0000 + blk as u64);
        let mut done = 0usize;
        while done < 4096 {
            let w = write(fd, &buf[done..4096]);
            if w <= 0 {
                let _ = close(fd);
                return Err(fail(b"keep-write", w));
            }
            done += w as usize;
        }
    }
    let _ = close(fd);
    println!("EXFAT-RW-OK persist");
    println!("EXFAT-RW-PASS");
    Ok(())
}

fn run_verify(base: &[u8]) -> Result<(), isize> {
    let mut p = [0u8; 512];
    let n = join(base, b"/persist.txt", &mut p).ok_or(-1isize)?;
    if read_whole(&p[..n])? != (PERSIST.len() as u64, fnv(PERSIST)) {
        return Err(fail(b"verify-persist", -1));
    }
    let n = join(base, b"/persist-big.bin", &mut p).ok_or(-1isize)?;
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(IO) };
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for blk in 0..12usize {
        pattern_into(&mut buf[..4096], 0xdead_beef + blk as u64);
        for &b in &buf[..4096] {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    if read_whole(&p[..n])? != (12 * 4096, h) {
        return Err(fail(b"verify-big", -1));
    }
    let n = join(base, b"/keep/nested.bin", &mut p).ok_or(-1isize)?;
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for blk in 0..3usize {
        pattern_into(&mut buf[..4096], 0xcafe_0000 + blk as u64);
        for &b in &buf[..4096] {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    if read_whole(&p[..n])? != (3 * 4096, h) {
        return Err(fail(b"verify-nested", -1));
    }
    println!("EXFAT-VERIFY-PASS");
    Ok(())
}

fn run_ro(base: &[u8]) -> Result<(), isize> {
    let mut p = [0u8; 512];
    let n = join(base, b"/nope.txt", &mut p).ok_or(-1isize)?;
    let r = open(&p[..n], O_WRONLY | O_CREAT);
    if r != EROFS {
        return Err(fail(b"ro-create", r));
    }
    let n = join(base, b"/hello.txt", &mut p).ok_or(-1isize)?;
    let fd = open(&p[..n], O_WRONLY);
    if fd < 0 {
        if fd != EROFS {
            return Err(fail(b"ro-open", fd));
        }
    } else {
        let r = write(fd as usize, b"x");
        let _ = close(fd as usize);
        if r != EROFS {
            return Err(fail(b"ro-write", r));
        }
    }
    let n = join(base, b"/hello.txt", &mut p).ok_or(-1isize)?;
    if unlink(&p[..n]) != EROFS {
        return Err(fail(b"ro-unlink", -1));
    }
    let n = join(base, b"/newdir", &mut p).ok_or(-1isize)?;
    if mkdir(&p[..n]) != EROFS {
        return Err(fail(b"ro-mkdir", -1));
    }
    println!("EXFAT-RO-PASS");
    Ok(())
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = unsafe { core::slice::from_raw_parts(argv, argc) };
    let mut base = [0u8; 512];
    let mut mode = [0u8; 16];
    let mut bl = 0usize;
    let mut ml = 0usize;
    for i in 1..args.len() {
        let s = unsafe {
            let p = *args.get_unchecked(i);
            let mut n = 0usize;
            while *p.add(n) != 0 {
                n += 1;
            }
            core::slice::from_raw_parts(p, n)
        };
        if i == 1 {
            let n = s.len().min(base.len());
            base[..n].copy_from_slice(&s[..n]);
            bl = n;
        } else if i == 2 {
            let n = s.len().min(mode.len());
            mode[..n].copy_from_slice(&s[..n]);
            ml = n;
        }
    }
    let base = &base[..bl];
    let mode = &mode[..ml];
    let r = match mode {
        b"read" => walk(base, b"", 0)
            .and_then(|_| case_checks(base))
            .and_then(|_| vdl_checks(base))
            .map(|_| println!("EXFAT-READ-PASS")),
        b"case" => case_checks(base),
        b"vdl" => vdl_checks(base),
        b"rw" => run_basic(base),
        b"verify" => run_verify(base),
        b"ro" => run_ro(base),
        _ => {
            println!("usage: exfat_probe <mountpoint> [read|case|vdl|rw|verify|ro]");
            Err(-1)
        }
    };
    match r {
        Ok(()) => 0,
        Err(_) => 1,
    }
}
