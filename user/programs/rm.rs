// rm: remove files and, with -r, directory trees through the native VFS.
//
// Symlinks are detected with readlink and unlinked themselves; recursion
// never follows a link into another directory.  "/" and the dot entries are
// refused outright.  -f suppresses "no such file" errors only, matching the
// useful part of POSIX rm.
#![no_std]
#![no_main]

include!("../userlib.rs");

/// `vfs::PATH_MAX`: one component may be 255 bytes.
const PATH_BUF: usize = 512;
const MAX_ARGS: usize = 32;
const MAX_DEPTH: usize = 16;
/// Directory entries fetched per `readdir`.  A v2 `Dirent` is 272 bytes, so
/// 64 entries is 17 KiB per `remove_tree` frame; recursion is capped at depth
/// 16 (17 frames ≈ 290 KiB of the 2 MiB user stack).  The old 32-entry window
/// silently left entries behind in any larger directory.
const MAX_DIRENTS: usize = 64;

const EINVAL_: isize = -22;
const ENOENT_: isize = -2;
const ENOENT_STAT_: isize = -3;
const EACCES_: isize = -13;
const EBUSY_: isize = -16;
const EISDIR_: isize = -21;
const ENOTDIR_: isize = -20;
const ELOOP_: isize = -40;
const EROFS_: isize = -30;
const ENAMETOOLONG_: isize = -36;
const ENOTEMPTY_: isize = -39;
const ENOSYS_VFS: isize = -95;

fn err_text(code: isize) -> &'static [u8] {
    if code == ENOENT_ || code == ENOENT_STAT_ {
        return b"no such file or directory";
    }
    match code {
        EACCES_ => b"permission denied",
        EISDIR_ => b"is a directory",
        ENOTDIR_ => b"not a directory",
        EROFS_ => b"read-only filesystem",
        EBUSY_ => b"device or resource busy",
        ENAMETOOLONG_ => b"name too long",
        ENOTEMPTY_ => b"directory not empty",
        ELOOP_ => b"too many symbolic links",
        EINVAL_ => b"invalid argument",
        ENOSYS_VFS => b"operation not supported",
        _ => b"input/output error",
    }
}

fn fail(path: &[u8], code: isize) {
    write_all(2, b"rm: ");
    write_all(2, path);
    write_all(2, b": ");
    write_all(2, err_text(code));
    write_all(2, b"\n");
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

#[derive(PartialEq)]
enum Kind {
    Missing(isize),
    Symlink,
    Dir,
    File,
    Error(isize),
}

fn classify(path: &[u8]) -> Kind {
    // readlink succeeds only for a symlink (a regular file returns EINVAL),
    // so this distinguishes "link to directory" from "directory" without
    // another syscall family.
    let mut target = [0u8; 128];
    let r = readlink(path, &mut target);
    if r >= 0 {
        return Kind::Symlink;
    }
    if r != EINVAL_ {
        // Not a symlink but readlink failed for another reason; fall through
        // to stat so real files still work on unusual mounts.
    }
    let mut st = FsStat { size: 0, kind: 0, _pad: 0 };
    let s = stat_ex(path, &mut st);
    if s < 0 {
        if s == ENOENT_ || s == ENOENT_STAT_ {
            return Kind::Missing(s);
        }
        return Kind::Error(s);
    }
    if st.kind == 1 {
        Kind::Dir
    } else {
        Kind::File
    }
}

fn safe_path(path: &[u8]) -> bool {
    if path.is_empty() || path == b"/" || path == b"." || path == b".." {
        return false;
    }
    // Refuse a trailing "/." or "/.." which could target the root or parent.
    if path.ends_with(b"/.") || path.ends_with(b"/..") {
        return false;
    }
    true
}

fn remove_tree(path: &[u8], depth: usize) -> bool {
    if depth > MAX_DEPTH {
        fail(path, EINVAL_);
        return false;
    }
    match classify(path) {
        Kind::Missing(e) => {
            fail(path, e);
            false
        }
        Kind::Error(e) => {
            fail(path, e);
            false
        }
        Kind::Symlink | Kind::File => {
            let r = unlink(path);
            if r < 0 {
                fail(path, r);
                return false;
            }
            true
        }
        Kind::Dir => {
            let mut ents = [Dirent::zeroed(); MAX_DIRENTS];
            let n = readdir(path, &mut ents);
            if n < 0 {
                fail(path, n);
                return false;
            }
            let count = (n as usize).min(MAX_DIRENTS);
            let mut ok = true;
            for e in ents[..count].iter() {
                let name = e.name_bytes();
                if name.is_empty() || name == b"." || name == b".." {
                    continue;
                }
                let (child, clen) = match join(path, name) {
                    Some(v) => v,
                    None => {
                        fail(path, ENAMETOOLONG_);
                        ok = false;
                        continue;
                    }
                };
                if !remove_tree(&child[..clen], depth + 1) {
                    ok = false;
                }
            }
            let r = rmdir(path);
            if r < 0 {
                fail(path, r);
                return false;
            }
            ok
        }
    }
}

fn usage() {
    println!("usage: rm [-f] [-r|-R] PATH...");
    println!("  -r removes directory trees (depth <= 16), never following symlinks");
    println!("  -f ignores a missing path; \"/\", \".\" and \"..\" are always refused");
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut recursive = false;
    let mut force = false;
    let mut paths: [&[u8]; MAX_ARGS] = [b""; MAX_ARGS];
    let mut npaths = 0usize;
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
        if npaths >= MAX_ARGS {
            println!("rm: too many arguments");
            return 2;
        }
        paths[npaths] = arg;
        npaths += 1;
    }
    if npaths == 0 {
        usage();
        return 2;
    }

    let mut status = 0;
    for path in paths[..npaths].iter() {
        let path = *path;
        if path.is_empty() || path.len() >= PATH_BUF {
            fail(path, EINVAL_);
            status = 1;
            continue;
        }
        if !safe_path(path) {
            write_all(2, b"rm: refusing unsafe path: ");
            write_all(2, path);
            write_all(2, b"\n");
            status = 1;
            continue;
        }
        match classify(path) {
            Kind::Missing(e) => {
                if !force {
                    fail(path, e);
                    status = 1;
                }
            }
            Kind::Error(e) => {
                fail(path, e);
                status = 1;
            }
            Kind::Dir => {
                if !recursive {
                    fail(path, EISDIR_);
                    status = 1;
                } else if !remove_tree(path, 0) {
                    status = 1;
                }
            }
            Kind::Symlink | Kind::File => {
                let r = unlink(path);
                if r < 0 {
                    fail(path, r);
                    status = 1;
                }
            }
        }
    }
    status
}
