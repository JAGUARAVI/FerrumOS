// cp: copy files and (with -r) directory trees through the native VFS.
//
// Destinations are directories only when they are real directories; a
// symlink is never silently followed for the final path component.  Source
// files are opened with O_NOFOLLOW, so copying a symlink is refused instead
// of dereferencing an attacker-controlled target.  The native Stat surface
// has no inode/mode numbers, so permissions and timestamps are not copied.
#![no_std]
#![no_main]

include!("../userlib.rs");

/// `vfs::PATH_MAX`: one component may be 255 bytes, so the old 128-byte
/// buffer could not spell a legal long name path.
const PATH_BUF: usize = 512;
const MAX_ARGS: usize = 16;
/// Directory entries fetched per `readdir` during a recursive copy.  A v2
/// `Dirent` is 272 bytes, so 64 entries is 17 KiB per `copy_tree` frame;
/// recursion is capped at depth 8 (9 frames ≈ 156 KiB of the 2 MiB user
/// stack).  The old 32-entry window silently copied only a prefix of any
/// larger directory.
const MAX_DIRENTS: usize = 64;
const MAX_DEPTH: usize = 8;
const MAX_FILES: usize = 512;

const EINVAL_: isize = -22;
const ENOENT_: isize = -2;
const ENOENT_STAT_: isize = -3;
const EACCES_: isize = -13;
const EEXIST_: isize = -17;
const EISDIR_: isize = -21;
const ENOTDIR_: isize = -20;
const ELOOP_: isize = -40;
const ENOSPC_: isize = -28;
const EROFS_: isize = -30;
const ENAMETOOLONG_: isize = -36;
const ENOTEMPTY_: isize = -39;
const EXDEV_: isize = -18;

fn err_text(code: isize) -> &'static [u8] {
    if code == ENOENT_ || code == ENOENT_STAT_ {
        return b"no such file or directory";
    }
    match code {
        EACCES_ => b"permission denied",
        EISDIR_ => b"is a directory",
        ENOTDIR_ => b"not a directory",
        EEXIST_ => b"file exists",
        EROFS_ => b"read-only filesystem",
        ENOSPC_ => b"no space left on device",
        ENAMETOOLONG_ => b"name too long",
        ENOTEMPTY_ => b"directory not empty",
        ELOOP_ => b"too many symbolic links",
        EXDEV_ => b"cross-device operation",
        EINVAL_ => b"invalid argument",
        _ => b"input/output error",
    }
}

fn fail(msg: &[u8], path: &[u8], code: isize) {
    write_all(2, b"cp: ");
    write_all(2, msg);
    write_all(2, path);
    if code != 0 {
        write_all(2, b": ");
        write_all(2, err_text(code));
    }
    write_all(2, b"\n");
}

fn basename(path: &[u8]) -> &[u8] {
    let mut end = path.len();
    while end > 1 && path[end - 1] == b'/' {
        end -= 1;
    }
    let p = &path[..end];
    match p.iter().rposition(|&b| b == b'/') {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

fn join(dir: &[u8], name: &[u8]) -> Option<([u8; PATH_BUF], usize)> {
    let mut out = [0u8; PATH_BUF];
    let mut n = dir.len();
    if n == 0 || n + 1 + name.len() >= PATH_BUF {
        return None;
    }
    out[..n].copy_from_slice(dir);
    if out[n - 1] != b'/' {
        out[n] = b'/';
        n += 1;
    }
    if n + name.len() >= PATH_BUF {
        return None;
    }
    out[n..n + name.len()].copy_from_slice(name);
    n += name.len();
    Some((out, n))
}

fn same_path(a: &[u8], b: &[u8]) -> bool {
    a == b
}

/// True when `child` is `parent` or lives below it (lexical check; the VFS
/// has no inode identity exposed to userland).  Used to refuse copying a
/// directory into itself, which would otherwise recurse into the fresh target.
fn path_inside(child: &[u8], parent: &[u8]) -> bool {
    if child.len() < parent.len() || &child[..parent.len()] != parent {
        return false;
    }
    child.len() == parent.len() || child[parent.len()] == b'/'
}

fn real_dir(path: &[u8]) -> bool {
    let fd = open(path, O_RDONLY | O_DIRECTORY | O_NOFOLLOW);
    if fd < 0 {
        return false;
    }
    let mut st = FsStat { size: 0, kind: 0, _pad: 0 };
    let ok = fstat(fd as usize, &mut st) == 0 && st.kind == 1;
    let _ = close(fd as usize);
    ok
}

fn copy_file(src: &[u8], dst: &[u8], force: bool) -> isize {
    if same_path(src, dst) {
        fail(b"", src, EINVAL_);
        return EINVAL_;
    }
    let s = open(src, O_RDONLY | O_NOFOLLOW);
    if s < 0 {
        fail(b"", src, s);
        return s;
    }
    let s = s as usize;
    let mut st = FsStat { size: 0, kind: 0, _pad: 0 };
    if fstat(s, &mut st) < 0 || st.kind != 0 {
        let _ = close(s);
        let e = if st.kind != 0 { EISDIR_ } else { EINVAL_ };
        fail(b"", src, e);
        return e;
    }
    let mut d = open(dst, O_WRONLY | O_CREAT | O_TRUNC | O_NOFOLLOW);
    if d < 0 && force && d == EACCES_ {
        let _ = unlink(dst);
        d = open(dst, O_WRONLY | O_CREAT | O_TRUNC | O_NOFOLLOW);
    }
    if d < 0 {
        fail(b"cannot create ", dst, d);
        let _ = close(s);
        return d;
    }
    let d = d as usize;
    let mut buf = [0u8; 4096];
    let mut result = 0isize;
    loop {
        let n = read(s, &mut buf);
        if n == EINTR {
            continue;
        }
        if n < 0 {
            fail(b"read ", src, n);
            result = n;
            break;
        }
        if n == 0 {
            break;
        }
        let n = n as usize;
        let mut off = 0usize;
        while off < n {
            let w = write(d, &buf[off..n]);
            if w == EINTR {
                continue;
            }
            if w <= 0 {
                fail(b"write ", dst, if w < 0 { w } else { EACCES_ });
                result = if w < 0 { w } else { EACCES_ };
                break;
            }
            off += w as usize;
        }
        if result < 0 {
            break;
        }
    }
    let _ = close(s);
    let _ = close(d);
    result
}

fn copy_tree(src: &[u8], dst: &[u8], depth: usize, files: &mut usize, force: bool) -> bool {
    if depth > MAX_DEPTH {
        fail(b"directory nesting limit exceeded: ", src, 0);
        return false;
    }
    if !real_dir(src) {
        fail(b"not a directory: ", src, ENOTDIR_);
        return false;
    }
    let mut dst_st = FsStat { size: 0, kind: 0, _pad: 0 };
    let dst_exists = stat_ex(dst, &mut dst_st) == 0;
    if dst_exists {
        if dst_st.kind != 1 {
            fail(b"destination exists and is not a directory: ", dst, EEXIST_);
            return false;
        }
    } else {
        let r = mkdir(dst);
        if r < 0 {
            fail(b"cannot create directory ", dst, r);
            return false;
        }
    }

    let mut ents = [Dirent::zeroed(); MAX_DIRENTS];
    let n = readdir(src, &mut ents);
    if n < 0 {
        fail(b"cannot read directory ", src, n);
        return false;
    }
    let count = (n as usize).min(MAX_DIRENTS);
    let mut ok = true;
    if n as usize >= MAX_DIRENTS {
        fail(b"directory larger than the readdir window under ", src, 0);
        ok = false;
    }
    let mut i = 0usize;
    while i < count {
        let name = ents[i].name_bytes();
        if name.is_empty() || name == b"." || name == b".." {
            i += 1;
            continue;
        }
        let (sp, sl) = match join(src, name) {
            Some(v) => v,
            None => {
                fail(b"path too long under ", src, ENAMETOOLONG_);
                ok = false;
                i += 1;
                continue;
            }
        };
        let (dp, dl) = match join(dst, name) {
            Some(v) => v,
            None => {
                fail(b"path too long under ", dst, ENAMETOOLONG_);
                ok = false;
                i += 1;
                continue;
            }
        };
        if ents[i].kind == 1 {
            if !copy_tree(&sp[..sl], &dp[..dl], depth + 1, files, force) {
                ok = false;
            }
        } else {
            if *files >= MAX_FILES {
                fail(b"file count limit exceeded under ", src, 0);
                ok = false;
                break;
            }
            *files += 1;
            if copy_file(&sp[..sl], &dp[..dl], force) < 0 {
                ok = false;
            }
        }
        i += 1;
    }
    ok
}

fn usage() {
    println!("usage: cp [-f] [-r|-R] SOURCE... DEST");
    println!("  copies files; -r copies directory trees (depth <= 8, files <= 512)");
    println!("  symlinks are not followed and directory metadata is not copied");
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut recursive = false;
    let mut force = false;
    let mut operands: [&[u8]; MAX_ARGS] = [b""; MAX_ARGS];
    let mut nops = 0usize;
    let mut only_paths = false;
    for i in 1..argc {
        let Some(arg) = (unsafe { argv_get(argc, argv, i) }) else { continue };
        if !only_paths && arg == b"--" {
            only_paths = true;
            continue;
        }
        if !only_paths && arg.len() > 1 && arg[0] == b'-' {
            for &c in &arg[1..] {
                match c {
                    b'r' | b'R' => recursive = true,
                    b'f' => force = true,
                    b'h' => {
                        usage();
                        return 0;
                    }
                    _ => {
                        usage();
                        return 2;
                    }
                }
            }
            continue;
        }
        if nops >= MAX_ARGS {
            println!("cp: too many arguments");
            return 2;
        }
        operands[nops] = arg;
        nops += 1;
    }
    if nops < 2 {
        usage();
        return 2;
    }
    let dst = operands[nops - 1];
    if dst.is_empty() || dst.len() >= PATH_BUF {
        fail(b"invalid destination ", dst, EINVAL_);
        return 2;
    }

    let mut dst_st = FsStat { size: 0, kind: 0, _pad: 0 };
    let dst_is_dir = stat_ex(dst, &mut dst_st) == 0 && dst_st.kind == 1;
    if dst_is_dir && !real_dir(dst) {
        fail(b"refusing symlink destination directory ", dst, ELOOP_);
        return 1;
    }
    if nops > 2 && !dst_is_dir {
        fail(b"destination is not a directory: ", dst, ENOTDIR_);
        return 1;
    }

    let mut status = 0;
    let mut files = 0usize;
    for idx in 0..nops - 1 {
        let src = operands[idx];
        if src.is_empty() || src.len() >= PATH_BUF {
            fail(b"invalid source ", src, EINVAL_);
            status = 1;
            continue;
        }
        let mut sst = FsStat { size: 0, kind: 0, _pad: 0 };
        if stat_ex(src, &mut sst) < 0 {
            fail(b"", src, ENOENT_);
            status = 1;
            continue;
        }
        // The final destination path: either DEST itself (single source and
        // DEST is not a directory) or DEST/basename(SOURCE).
        let (target, tlen) = if dst_is_dir {
            let base = basename(src);
            if base.is_empty() || base == b"." || base == b".." {
                fail(b"invalid source basename ", src, EINVAL_);
                status = 1;
                continue;
            }
            match join(dst, base) {
                Some((b, n)) => (b, n),
                None => {
                    fail(b"destination path too long for ", src, ENAMETOOLONG_);
                    status = 1;
                    continue;
                }
            }
        } else {
            let mut b = [0u8; PATH_BUF];
            b[..dst.len()].copy_from_slice(dst);
            (b, dst.len())
        };
        if sst.kind == 1 {
            if !recursive {
                fail(b"omitting directory ", src, EISDIR_);
                status = 1;
                continue;
            }
            if path_inside(&target[..tlen], src) {
                fail(b"cannot copy a directory into itself: ", src, EINVAL_);
                status = 1;
                continue;
            }
            if !copy_tree(src, &target[..tlen], 0, &mut files, force) {
                status = 1;
            }
        } else if copy_file(src, &target[..tlen], force) < 0 {
            status = 1;
        }
    }
    status
}
