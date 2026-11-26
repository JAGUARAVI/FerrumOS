// mkdir: create directories; -p creates missing parents and accepts an
// existing directory as success.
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
const ENOTDIR_: isize = -20;
const EROFS_: isize = -30;
const ENAMETOOLONG_: isize = -36;

fn err_text(code: isize) -> &'static [u8] {
    if code == ENOENT_ || code == ENOENT_STAT_ {
        return b"no such file or directory";
    }
    match code {
        EACCES_ => b"permission denied",
        EEXIST_ => b"file exists",
        ENOTDIR_ => b"not a directory",
        EROFS_ => b"read-only filesystem",
        ENAMETOOLONG_ => b"name too long",
        EINVAL_ => b"invalid argument",
        _ => b"input/output error",
    }
}

fn fail(path: &[u8], code: isize) {
    write_all(2, b"mkdir: ");
    write_all(2, path);
    write_all(2, b": ");
    write_all(2, err_text(code));
    write_all(2, b"\n");
}

fn is_dir(path: &[u8]) -> bool {
    let mut st = FsStat { size: 0, kind: 0, _pad: 0 };
    stat_ex(path, &mut st) == 0 && st.kind == 1
}

fn make_one(path: &[u8], parents: bool) -> bool {
    if path.is_empty() || path.len() >= PATH_BUF {
        fail(path, EINVAL_);
        return false;
    }
    if parents {
        // Create each non-empty prefix ending at a slash.  The full path is
        // created below so a trailing slash and the final component behave.
        let mut i = 1usize;
        while i < path.len() {
            if path[i] == b'/' {
                let prefix = &path[..i];
                if !prefix.is_empty() && !is_dir(prefix) {
                    let r = mkdir(prefix);
                    if r < 0 && !is_dir(prefix) {
                        fail(prefix, r);
                        return false;
                    }
                }
            }
            i += 1;
        }
    }
    if !parents {
        // The VFS mkdir itself recursively creates missing parents (it is the
        // kernel's documented mkdir -p behaviour).  Enforce POSIX mkdir(2)
        // semantics here so the command distinguishes `mkdir` from `mkdir -p`.
        let mut end = path.len();
        while end > 0 && path[end - 1] == b'/' {
            end -= 1;
        }
        if let Some(pos) = path[..end].iter().rposition(|&b| b == b'/') {
            let parent = if pos == 0 { &path[..1] } else { &path[..pos] };
            if !is_dir(parent) {
                fail(parent, ENOENT_);
                return false;
            }
        }
    }
    if is_dir(path) {
        if parents {
            return true;
        }
        fail(path, EEXIST_);
        return false;
    }
    let r = mkdir(path);
    if r == 0 {
        return true;
    }
    if parents && r == EEXIST_ && is_dir(path) {
        return true;
    }
    fail(path, r);
    false
}

fn usage() {
    println!("usage: mkdir [-p] DIRECTORY...");
    println!("  -p creates missing parent directories and accepts an existing directory");
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut parents = false;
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
                    b'p' => parents = true,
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
            println!("mkdir: too many arguments");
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
        if !make_one(path, parents) {
            status = 1;
        }
    }
    status
}
