// touch: create empty files, or validate that an existing file is writable.
//
// The native ABI has no utime/utimensat call, so `touch` does NOT update the
// modification time of an existing file.  It preserves the contents and
// reports success; the limitation is documented in docs/USERLAND.md.  A
// missing parent is an error (there is no -p option here; use mkdir -p).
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
const EEXIST_: isize = -17;
const EISDIR_: isize = -21;
const ENOTDIR_: isize = -20;
const ELOOP_: isize = -40;
const EROFS_: isize = -30;
const ENAMETOOLONG_: isize = -36;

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
        ELOOP_ => b"too many symbolic links",
        ENAMETOOLONG_ => b"name too long",
        EINVAL_ => b"invalid argument",
        _ => b"input/output error",
    }
}

fn fail(path: &[u8], code: isize) {
    write_all(2, b"touch: ");
    write_all(2, path);
    write_all(2, b": ");
    write_all(2, err_text(code));
    write_all(2, b"\n");
}

fn touch_one(path: &[u8]) -> bool {
    if path.is_empty() || path.len() >= PATH_BUF {
        fail(path, EINVAL_);
        return false;
    }
    // O_CREAT without O_TRUNC leaves an existing file untouched; O_NOFOLLOW
    // refuses to create through a symlink.
    let fd = open(path, O_WRONLY | O_CREAT | O_NOFOLLOW);
    if fd < 0 {
        fail(path, fd);
        return false;
    }
    let _ = close(fd as usize);
    true
}

fn usage() {
    println!("usage: touch FILE...");
    println!("  creates missing files; existing files keep their contents");
    println!("  (no native utime: timestamps are not updated)");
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
            match arg {
                b"-h" | b"--help" => {
                    usage();
                    return 0;
                }
                _ => {
                    usage();
                    return 2;
                }
            }
        }
        if npaths >= MAX_ARGS {
            println!("touch: too many arguments");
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
        if !touch_one(path) {
            status = 1;
        }
    }
    status
}
