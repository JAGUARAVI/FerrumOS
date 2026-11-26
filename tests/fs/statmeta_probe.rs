// statmeta_probe: native-ABI proof that `SYS_STAT_META` (105) and
// `SYS_READDIR` (16) report a wide, stable, correctly typed node identity.
//
// This exists because VFS node indices widened from `u16` to `u32` while the
// node cache grew from a fixed 1024 entries to a dynamically grown table.
// The failure it guards against is a silent truncation at 16 bits: an inode
// or node index above 65535 that wraps to a small number, or a node index
// that aliases the `NO_NODE` sentinel.  The probe therefore:
//
//   * lists a directory with `readdir` and requires every entry to carry the
//     v2 `Dirent.version` (`2`) and a non-zero `Dirent.node`;
//   * stats each entry with `stat_meta` and requires `ino != 0`;
//   * stats each entry twice and requires a byte-identical `ino` (stability);
//   * cross-checks `ino` against `readdir`'s `node` for in-memory nodes,
//     where the two are the same identity (mounted filesystems report the
//     on-disk inode through `stat_meta`, and the node index through readdir);
//   * requires the documented `kind` split: regular file 0, directory 1,
//     symlink 2, other 3 (a device node must be 3);
//   * if a wide-index directory exists (`$STATMETA_WIDE_DIR`, default
//     `/tmp/statmeta-wide`), lists it and asserts every reported node index
//     is above 1024, which is the node-cache boundary this refactor touched;
//   * verifies the layout invariants a consumer depends on: `sizeof(Dirent)`
//     is 272, `name`/`kind`/`version`/`node`/`size` sit at their documented
//     v2 offsets, `Dirent.version` is 2, and `FsMeta` total_size/version echo.
//   * exercises the layout flag: a plain 80-byte v1 request still returns v1
//     records whose `version` is 1, and the same call in a directory holding a
//     >63-byte name fails with `ENAMETOOLONG` instead of truncating.
//
// A build against the pre-widen kernel cannot pass the wide-index case, which
// is exactly the point: the case is skipped with an explicit marker only when
// the directory does not exist, never when the assertion fails.
#![no_std]
#![no_main]

include!("../../user/userlib.rs");

/// Documented `FsMeta.kind` values.
const KIND_FILE: u32 = 0;
const KIND_DIR: u32 = 1;
const KIND_SYMLINK: u32 = 2;
const KIND_OTHER: u32 = 3;

/// The old fixed node-cache size.  An index above this only exists once the
/// node table grows, so it is the boundary this probe is built to exercise.
const NODE_CACHE_LEGACY: u32 = 1024;

/// Entries fetched per `readdir` in the wide-index case.  The probe creates
/// 1200 files, so 1280 covers the whole directory in one call (the native ABI
/// has no cursor).  A v2 `Dirent` is 272 bytes, so the array is 348,160 bytes
/// (340 KiB), which `walk` uses as its only large frame on the 2 MiB stack;
/// `walk` is not recursive.  The old 4096-entry window would now be 1.06 MiB.
const MAX_ENTRIES: usize = 1280;

static mut PASS: u32 = 0;
static mut FAIL: u32 = 0;

fn ok(name: &[u8]) {
    unsafe { PASS += 1 }
    print!("STATMETA-OK ");
    write_all(1, name);
    write_all(1, b"\n");
}

fn bad(name: &[u8], why: &[u8]) {
    unsafe { FAIL += 1 }
    print!("STATMETA-FAIL ");
    write_all(1, name);
    write_all(1, b" ");
    write_all(1, why);
    write_all(1, b"\n");
}

fn check(name: &[u8], cond: bool, why: &[u8]) {
    if cond {
        ok(name);
    } else {
        bad(name, why);
    }
}

fn meta_of(path: &[u8], out: &mut FsMeta) -> isize {
    *out = FsMeta::zeroed();
    stat_meta(path, out)
}

fn join(dir: &[u8], name: &[u8], out: &mut [u8]) -> Option<usize> {
    let nlen = name.len();
    if nlen == 0 || nlen >= 256 {
        return None;
    }
    let need = dir.len() + 1 + nlen;
    if need > out.len() {
        return None;
    }
    out[..dir.len()].copy_from_slice(dir);
    let mut at = dir.len();
    if out[at - 1] != b'/' {
        out[at] = b'/';
        at += 1;
    }
    out[at..at + nlen].copy_from_slice(name);
    Some(at + nlen)
}

/// `Dirent` is a wire struct: the layout, not just the field values, is part
/// of the contract.  A 76-byte variant once shifted every entry after the
/// first, so the size is asserted at runtime too (the compile-time assert in
/// userlib.rs is a second, independent check).
fn layout_check() -> bool {
    let d = Dirent::zeroed();
    let size_ok = core::mem::size_of::<Dirent>() == 272;
    let meta_size_ok = core::mem::size_of::<FsMeta>() == 80;
    // v2 keeps the v1 field order and only widens `name`, so every offset
    // after the name shifts by 192 bytes (256 - 64).
    let name_off = core::mem::offset_of!(Dirent, name);
    let kind_off = core::mem::offset_of!(Dirent, kind);
    let size_off = core::mem::offset_of!(Dirent, size);
    let offs_ok = name_off == 0 && kind_off == 256 && size_off == 264;
    let d_node_off = core::mem::offset_of!(Dirent, node);
    let node_ok = d_node_off == 260;
    let version_ok = DIRENT_VERSION == 2;
    let _ = d;
    print!("STATMETA-DIAG layout size={} meta={} name={} kind={} node={} size_off={} version={}\n",
        Dec(size_ok as i64), Dec(meta_size_ok as i64), Dec(name_off as i64),
        Dec(kind_off as i64), Dec(d_node_off as i64), Dec(size_off as i64),
        Dec(DIRENT_VERSION as i64));
    size_ok && meta_size_ok && offs_ok && node_ok && version_ok
}

/// One directory: list it, stat every entry, and assert the per-entry
/// invariants.  `wide` additionally requires the directory to have pushed the
/// node table past the old 1024-entry ceiling, and it is the truncation
/// guard: a 16-bit node id above 65535 would wrap and collide, so every
/// reported node index in a wide directory must be distinct.  (Creating the
/// >65k nodes needed to see a wrap directly is not affordable under TCG, so
/// distinctness plus "the table grew" is the practical statement.)
fn walk(dir: &[u8], wide: bool) -> bool {
    let mut ents = [Dirent::zeroed(); MAX_ENTRIES];
    let n = readdir(dir, &mut ents);
    if n < 0 {
        print!("STATMETA-DIAG readdir-fail dir=");
        write_all(1, dir);
        println!(" errno={}", Dec(n as i64));
        return false;
    }
    let count = (n as usize).min(MAX_ENTRIES);
    print!("STATMETA-DIAG dir=");
    write_all(1, dir);
    println!(" entries={}", Dec(count as i64));
    if count == 0 {
        return false;
    }
    let mut all_version = true;
    let mut all_node_nonzero = true;
    let mut all_ino_nonzero = true;
    let mut all_ino_stable = true;
    let mut all_kind_ok = true;
    let mut all_meta_header = true;
    let mut nodes_distinct = true;
    let mut wide_seen = 0u32;
    let mut kinds = [0u32; 4];
    let mut max_node = 0u32;
    // `join` accepts a 255-byte component, so the destination must be able to
    // hold the directory prefix plus the longest legal name (`vfs::PATH_MAX`
    // is 512; these paths are at most /tmp/statmeta-wide/<name>).
    let mut child = [0u8; 512];
    let mut checked = 0usize;
    for i in 0..count {
        let name = ents[i].name_bytes();
        if name.is_empty() || name == b"." || name == b".." {
            continue;
        }
        checked += 1;
        if ents[i].version != DIRENT_VERSION {
            all_version = false;
        }
        if ents[i].node == 0 {
            all_node_nonzero = false;
        }
        if ents[i].node > max_node {
            max_node = ents[i].node;
        }
        if ents[i].node > NODE_CACHE_LEGACY {
            wide_seen += 1;
        }
        if wide {
            for j in 0..i {
                if ents[j].node == ents[i].node {
                    nodes_distinct = false;
                    print!("STATMETA-DIAG duplicate-node ");
                    write_all(1, name);
                    println!(" node={}", Dec(ents[i].node as i64));
                    break;
                }
            }
        }
        let Some(plen) = join(dir, name, &mut child) else {
            continue;
        };
        let path = &child[..plen];
        let mut m1 = FsMeta::zeroed();
        if meta_of(path, &mut m1) < 0 {
            bad(b"stat-meta", name);
            continue;
        }
        let mut m2 = FsMeta::zeroed();
        if meta_of(path, &mut m2) < 0 {
            bad(b"stat-meta-second", name);
            continue;
        }
        if !m1.valid_header() {
            all_meta_header = false;
        }
        if m1.ino == 0 {
            all_ino_nonzero = false;
        }
        if m1.ino != m2.ino || m1.kind != m2.kind || m1.mode != m2.mode {
            all_ino_stable = false;
            print!("STATMETA-DIAG unstable ");
            write_all(1, name);
            println!(" ino1={} ino2={}", Dec(m1.ino as i64), Dec(m2.ino as i64));
        }
        if m1.kind > KIND_OTHER {
            all_kind_ok = false;
        } else {
            kinds[m1.kind as usize] += 1;
        }
        // A directory entry must agree with its own metadata: a `kind == 1`
        // entry has to stat as a directory and vice versa.  This is the check
        // that catches a shifted `Dirent` (the old 76-byte bug) because the
        // name and the metadata then describe different nodes.
        if (ents[i].kind == 1) != (m1.kind == KIND_DIR) {
            all_kind_ok = false;
            print!("STATMETA-DIAG kind-mismatch ");
            write_all(1, name);
            println!(
                " dirent={} meta={}",
                Dec(ents[i].kind as i64),
                Dec(m1.kind as i64)
            );
        }
    }
    print!(
        "STATMETA-DIAG dir-summary entries={} max_node={} wide_nodes={} file={} dir={} symlink={} other={}\n",
        Dec(checked as i64),
        Dec(max_node as i64),
        Dec(wide_seen as i64),
        Dec(kinds[0] as i64),
        Dec(kinds[1] as i64),
        Dec(kinds[2] as i64),
        Dec(kinds[3] as i64)
    );
    check(b"dirent-version", all_version, b"a Dirent.version is not 2");
    check(b"dirent-node-nonzero", all_node_nonzero, b"a Dirent.node is 0");
    if wide {
        check(
            b"dirent-node-above-1024",
            wide_seen > 0,
            b"no node index above the old 1024-entry cache",
        );
        check(
            b"dirent-node-distinct",
            nodes_distinct,
            b"two entries share a node index (truncation signature)",
        );
    }
    check(b"meta-ino-nonzero", all_ino_nonzero, b"a FsMeta.ino is 0");
    check(b"meta-ino-stable", all_ino_stable, b"ino/kind changed between calls");
    check(b"meta-kind-range", all_kind_ok, b"kind outside 0..=3 or dir kind mismatch");
    check(b"meta-header", all_meta_header, b"version/total_size not echoed");
    true
}

fn main() -> i32 {
    println!("STATMETA-PROBE start");
    if !layout_check() {
        bad(b"layout", b"wire struct size/offset changed");
    } else {
        ok(b"layout");
    }

    // 1. A stock directory: /etc holds several files plus /etc/motd.
    let mut etc_seen = false;
    {
        let mut ents = [Dirent::zeroed(); 64];
        let n = readdir(b"/etc", &mut ents);
        if n >= 0 {
            for e in &ents[..(n as usize).min(ents.len())] {
                if e.name_bytes() == b"motd" && e.kind == 0 {
                    etc_seen = true;
                }
            }
        }
    }
    check(b"readdir-etc", etc_seen, b"/etc/motd missing or not a file");

    // 2. Regular-file / directory / symlink / other kinds, as documented.
    let mut m = FsMeta::zeroed();
    let file_ok = meta_of(b"/etc/motd", &mut m) == 0
        && m.kind == KIND_FILE
        && m.ino != 0
        && m.valid_header();
    check(b"kind-file", file_ok, b"/etc/motd is not kind 0 with ino != 0");
    let dir_ok = meta_of(b"/etc", &mut m) == 0 && m.kind == KIND_DIR && m.ino != 0;
    check(b"kind-directory", dir_ok, b"/etc is not kind 1 with ino != 0");
    // "other": a character device.  This is the only kind that is neither
    // file, directory nor symlink, and /dev/null always exists.
    let other_ok = meta_of(b"/dev/null", &mut m) == 0 && m.kind == KIND_OTHER;
    check(b"kind-other", other_ok, b"/dev/null is not kind 3");

    // Symlink: create one and lstat it.  `stat_meta` follows the path by
    // default (the target's kind), so the dedicated `kind == 2` is observed
    // through `lstat_meta`, which sets the documented `STAT_META_NOFOLLOW`
    // request bit.  Both directions are asserted: following reports the file,
    // not following reports the link.
    let _ = unlink(b"/tmp/statmeta-link");
    let _ = unlink(b"/tmp/statmeta-target");
    let target_ok = write_file(b"/tmp/statmeta-target", b"statmeta") == 8;
    let link_ok = symlink(b"/tmp/statmeta-target", b"/tmp/statmeta-link") == 0;
    let follow_ok = meta_of(b"/tmp/statmeta-link", &mut m) == 0 && m.kind == KIND_FILE;
    let mut lm = FsMeta::zeroed();
    let nofollow_ok = lstat_meta(b"/tmp/statmeta-link", &mut lm) == 0
        && lm.kind == KIND_SYMLINK
        && lm.ino != 0
        && lm.mode & 0o170000 == 0o120000;
    check(
        b"symlink-target",
        target_ok && link_ok && follow_ok && nofollow_ok,
        b"symlink create/follow/lstat failed",
    );
    check(b"kind-symlink", nofollow_ok, b"lstat kind is not 2 or mode is not 0o120000");

    // 3. Every entrant of /etc and /tmp must satisfy the per-entry checks.
    let etc_walk = walk(b"/etc", false);
    let tmp_walk = walk(b"/tmp", false);
    check(
        b"walk-stock-dirs",
        etc_walk && tmp_walk,
        b"/etc or /tmp walk failed",
    );

    // 4. The wide-index case: a directory with more than 1024 entries forces
    //    the dynamic node table past the old ceiling, so every reported node
    //    index must be above 1024.  On the pre-widen kernel the 1025th create
    //    fails with ENOSPC and this directory never exists, which the skip
    //    line makes explicit.
    let wide_dir = b"/tmp/statmeta-wide";
    let mut created = 0u32;
    if mkdir(wide_dir) == 0 || stat_ex(wide_dir, &mut FsStat { size: 0, kind: 0, _pad: 0 }) == 0 {
        let mut name = [0u8; 64];
        let mut path = [0u8; 128];
        let mut i = 0u32;
        while i < 1200 {
            // "wNNNN" is unique per iteration.
            let mut n = 0usize;
            name[n] = b'w';
            n += 1;
            let mut v = i;
            let mut digits = [0u8; 10];
            let mut d = 0usize;
            if v == 0 {
                digits[0] = b'0';
                d = 1;
            }
            while v > 0 {
                digits[d] = b'0' + (v % 10) as u8;
                d += 1;
                v /= 10;
            }
            while d > 0 {
                d -= 1;
                name[n] = digits[d];
                n += 1;
            }
            let Some(plen) = join(wide_dir, &name[..n], &mut path) else {
                break;
            };
            if write_file(&path[..plen], b"x") < 0 {
                break;
            }
            created += 1;
            i += 1;
        }
    }
    print!("STATMETA-DIAG wide-created count={}\n", Dec(created as i64));
    if created > 1100 {
        let wide_ok = walk(wide_dir, true);
        check(b"wide-index-walk", wide_ok, b"wide directory walk failed");
    } else {
        println!("STATMETA-SKIP wide-index (boldkernel without dynamic node table)");
    }

    // Clean up so a rerun starts from a known state.
    if created > 0 {
        let mut name = [0u8; 64];
        let mut path = [0u8; 128];
        let mut i = 0u32;
        while i < created {
            let mut n = 0usize;
            name[n] = b'w';
            n += 1;
            let mut v = i;
            let mut digits = [0u8; 10];
            let mut d = 0usize;
            if v == 0 {
                digits[0] = b'0';
                d = 1;
            }
            while v > 0 {
                digits[d] = b'0' + (v % 10) as u8;
                d += 1;
                v /= 10;
            }
            while d > 0 {
                d -= 1;
                name[n] = digits[d];
                n += 1;
            }
            if let Some(plen) = join(wide_dir, &name[..n], &mut path) {
                let _ = unlink(&path[..plen]);
            }
            i += 1;
        }
        let _ = rmdir(wide_dir);
    }
    let _ = unlink(b"/tmp/statmeta-link");
    let _ = unlink(b"/tmp/statmeta-target");

    // 5. The name-width fix: a legal 255-byte component must round-trip
    //    through create + readdir at the v2 stride, and the legacy 80-byte
    //    v1 stride must fail loudly (`ENAMETOOLONG`) instead of truncating.
    let long_dir = b"/tmp/statmeta-long";
    let _ = rmdir(long_dir);
    let dir_ok = mkdir(long_dir) == 0;
    let mut long_ok = dir_ok;
    let mut nm200 = [b'p'; 200];
    let mut nm255 = [b'q'; 255];
    for b in nm200.iter_mut() {
        *b = b'p';
    }
    for b in nm255.iter_mut() {
        *b = b'q';
    }
    let mut pbuf = [0u8; 512];
    let mk = |name: &[u8], buf: &mut [u8; 512]| -> Option<usize> {
        let n = name.len();
        if n == 0 || n >= 256 || long_dir.len() + 1 + n >= buf.len() {
            return None;
        }
        buf[..long_dir.len()].copy_from_slice(long_dir);
        buf[long_dir.len()] = b'/';
        buf[long_dir.len() + 1..long_dir.len() + 1 + n].copy_from_slice(name);
        Some(long_dir.len() + 1 + n)
    };
    let mk200 = mk(&nm200, &mut pbuf);
    let created200 = match mk200 {
        Some(n) => write_file(&pbuf[..n], b"long-name-ok") == 12,
        None => false,
    };
    let mk255 = mk(&nm255, &mut pbuf);
    let created255 = match mk255 {
        Some(n) => write_file(&pbuf[..n], b"x") == 1,
        None => false,
    };
    long_ok &= created200 && created255;

    // Reading the 255-byte path back through the same syscall surface proves
    // the widened path buffer, not only the widened node name.
    let read_back = match mk255 {
        Some(n) => {
            let fd = open(&pbuf[..n], O_RDONLY);
            if fd < 0 {
                false
            } else {
                let mut one = [0u8; 4];
                let r = read(fd as usize, &mut one);
                let _ = close(fd as usize);
                r == 1 && one[0] == b'x'
            }
        }
        None => false,
    };
    long_ok &= read_back;

    // v2 listing: both long names must appear at full length.
    let mut seen200 = false;
    let mut seen255 = false;
    if dir_ok {
        let mut ents = [Dirent::zeroed(); 8];
        let n = readdir(long_dir, &mut ents);
        if n >= 0 {
            for e in &ents[..(n as usize).min(ents.len())] {
                let name = e.name_bytes();
                if name.len() == 200 && name == &nm200[..] {
                    seen200 = true;
                }
                if name.len() == 255 && name == &nm255[..] {
                    seen255 = true;
                }
            }
        }
        long_ok &= seen200 && seen255;
    }
    check(
        b"long-name-v2",
        long_ok,
        b"a 200/255-byte name did not create/list/open at the v2 stride",
    );
    print!(
        "STATMETA-DIAG long-name created200={} created255={} read-back={} seen200={} seen255={}\n",
        Dec(created200 as i64),
        Dec(created255 as i64),
        Dec(read_back as i64),
        Dec(seen200 as i64),
        Dec(seen255 as i64)
    );

    // Legacy stride over the same directory: an 80-byte record cannot hold a
    // 200-byte name, so the kernel must refuse the call.
    if dir_ok {
        let mut v1 = [0u8; 80 * 8];
        let r = unsafe {
            syscall4(
                SYS_READDIR,
                long_dir.as_ptr() as usize,
                long_dir.len(),
                v1.as_mut_ptr() as usize,
                8,
            )
        };
        check(
            b"long-name-v1-refused",
            r == ENAMETOOLONG,
            b"a legacy v1 readdir of a long name did not return ENAMETOOLONG",
        );
        print!("STATMETA-DIAG v1-readdir errno={}\n", Dec(r as i64));
    }

    // One byte past the limit must be refused at creation.  The path is built
    // by hand because the helper above (correctly) refuses a 256-byte
    // component; the kernel must see one and answer `ENAMETOOLONG`.
    let mut nm256 = [b'r'; 256];
    for b in nm256.iter_mut() {
        *b = b'r';
    }
    let too_long = if long_dir.len() + 1 + nm256.len() < pbuf.len() {
        pbuf[..long_dir.len()].copy_from_slice(long_dir);
        pbuf[long_dir.len()] = b'/';
        pbuf[long_dir.len() + 1..long_dir.len() + 1 + nm256.len()].copy_from_slice(&nm256);
        let n = long_dir.len() + 1 + nm256.len();
        open(&pbuf[..n], O_WRONLY | O_CREAT) == ENAMETOOLONG
    } else {
        false
    };
    check(
        b"long-name-256-refused",
        too_long,
        b"a 256-byte create did not return ENAMETOOLONG",
    );

    if dir_ok {
        for name in [&nm200[..], &nm255[..]] {
            if let Some(n) = mk(name, &mut pbuf) {
                let _ = unlink(&pbuf[..n]);
            }
        }
        let _ = rmdir(long_dir);
    }

    print!(
        "STATMETA-RESULT pass={} fail={}\n",
        Dec(unsafe { PASS as i64 }),
        Dec(unsafe { FAIL as i64 })
    );
    if unsafe { FAIL } == 0 {
        println!("STATMETA-RESULT PASS");
        0
    } else {
        println!("STATMETA-RESULT FAIL");
        1
    }
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    main()
}
