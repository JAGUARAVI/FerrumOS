// mv: rename files and directories, with a bounded copy+unlink fallback when
// the native VFS cannot rename across directories or mounts.
//
// Regular files are opened O_NOFOLLOW; directory destinations must be real
// directories (not symlinks).  Directories are only moved by rename; a
// cross-device directory move is refused rather than half-copied.
#![no_std]
#![no_main]

include!("../userlib.rs");

/// `vfs::PATH_MAX`: one component may be 255 bytes.
const PATH_BUF: usize = 512;
const MAX_ARGS: usize = 16;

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
const ENOSYS_VFS: isize = -95;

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
        EXDEV_ => b"cross-device link",
        EINVAL_ => b"invalid argument",
        ENOSYS_VFS => b"rename not supported across directories",
        _ => b"input/output error",
    }
}

fn fail(msg: &[u8], path: &[u8], code: isize) {
    write_all(2, b"mv: ");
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

fn copy_file(src: &[u8], dst: &[u8]) -> isize {
    let s = open(src, O_RDONLY | O_NOFOLLOW);
    if s < 0 {
        return s;
    }
    let s = s as usize;
    let mut st = FsStat { size: 0, kind: 0, _pad: 0 };
    if fstat(s, &mut st) < 0 || st.kind != 0 {
        let _ = close(s);
        return EISDIR_;
    }
    let d = open(dst, O_WRONLY | O_CREAT | O_TRUNC | O_NOFOLLOW);
    if d < 0 {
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

fn rename_or_copy(src: &[u8], dst: &[u8], src_is_dir: bool) -> isize {
    let mut r = rename(src, dst);
    if r == 0 {
        return 0;
    }
    if src_is_dir {
        // A directory rename is either atomic or refused; never leave a
        // partially copied tree behind from a cross-device mkdir/walk.
        fail(b"cannot move directory ", src, r);
        return r;
    }
    // Native memfs only renames within one directory (-95) and rename across
    // mounts is -18; both fall back to a checked copy+unlink for regular
    // files.  An existing destination file is replaced like POSIX mv.
    if r != ENOSYS_VFS && r != EXDEV_ && r != EEXIST_ {
        fail(b"cannot rename ", src, r);
        return r;
    }
    let mut dst_st = FsStat { size: 0, kind: 0, _pad: 0 };
    if stat_ex(dst, &mut dst_st) == 0 && dst_st.kind == 1 {
        fail(b"destination is a directory: ", dst, EISDIR_);
        return EISDIR_;
    }
    if stat_ex(dst, &mut dst_st) == 0 {
        let u = unlink(dst);
        if u < 0 {
            fail(b"cannot replace ", dst, u);
            return u;
        }
    }
    let c = copy_file(src, dst);
    if c < 0 {
        fail(b"cannot copy ", src, c);
        return c;
    }
    r = unlink(src);
    if r < 0 {
        fail(b"copied but cannot remove ", src, r);
        return r;
    }
    0
}

fn usage() {
    println!("usage: mv [-f] SOURCE... DEST");
    println!("  renames within a directory; cross-directory/mount regular files");
    println!("  are copied and the source removed.  Directories never use the fallback.");
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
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
                    // There is no interactive prompt, so mv always replaces a
                    // non-directory destination; -f is accepted for scripts.
                    b'f' => {}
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
            println!("mv: too many arguments");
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
        if src == &target[..tlen] {
            fail(b"source and destination are the same file: ", src, EINVAL_);
            status = 1;
            continue;
        }
        if sst.kind == 1 && path_inside(&target[..tlen], src) {
            fail(b"cannot move a directory into itself: ", src, EINVAL_);
            status = 1;
            continue;
        }
        if rename_or_copy(src, &target[..tlen], sst.kind == 1) < 0 {
            status = 1;
        }
    }
    status
}
