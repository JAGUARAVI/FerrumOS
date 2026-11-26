// rmdir: remove empty directories through the native VFS.
#![no_std]
#![no_main]

include!("../userlib.rs");

/// `vfs::PATH_MAX`: one component may be 255 bytes, so a 128-byte buffer
/// could not spell a legal long name path.
const PATH_BUF: usize = 512;
const MAX_ARGS: usize = 32;

const EINVAL_: isize = -22;
const ENOENT_: isize = -2;
const ENOENT_STAT_: isize = -3;
const EACCES_: isize = -13;
const EBUSY_: isize = -16;
const EISDIR_: isize = -21;
const ENOTDIR_: isize = -20;
const EROFS_: isize = -30;
const ENAMETOOLONG_: isize = -36;
const ENOTEMPTY_: isize = -39;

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
        EINVAL_ => b"invalid argument",
        _ => b"input/output error",
    }
}

fn fail(path: &[u8], code: isize) {
    write_all(2, b"rmdir: ");
    write_all(2, path);
    write_all(2, b": ");
    write_all(2, err_text(code));
    write_all(2, b"\n");
}

fn usage() {
    println!("usage: rmdir DIRECTORY...");
    println!("  removes empty directories only; use rm -r for trees");
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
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
            usage();
            return 2;
        }
        if npaths >= MAX_ARGS {
            println!("rmdir: too many arguments");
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
        if path == b"/" || path == b"." || path == b".." || path.ends_with(b"/.") || path.ends_with(b"/..") {
            write_all(2, b"rmdir: refusing unsafe path: ");
            write_all(2, path);
            write_all(2, b"\n");
            status = 1;
            continue;
        }
        let r = rmdir(path);
        if r < 0 {
            fail(path, r);
            status = 1;
        }
    }
    status
}
