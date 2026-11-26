// which: locate a command in $PATH (or test an explicit path).
//
// Native VFS Stat does not expose execute permission bits, so a match is a
// regular file that can be opened read-only.  All search-path candidates are
// checked; -a prints every match, otherwise only the first.
#![no_std]
#![no_main]

include!("../userlib.rs");

/// `vfs::PATH_MAX`: one component may be 255 bytes, so a 128-byte buffer
/// could not spell a legal long name path.
const PATH_BUF: usize = 512;
const MAX_ARGS: usize = 16;
const DEFAULT_PATH: &[u8] = b"/bin:/disk/bin";

fn is_executable_file(path: &[u8]) -> bool {
    let mut st = FsStat { size: 0, kind: 0, _pad: 0 };
    if stat_ex(path, &mut st) < 0 || st.kind != 0 {
        return false;
    }
    let fd = open(path, O_RDONLY | O_NOFOLLOW);
    if fd < 0 {
        return false;
    }
    let _ = close(fd as usize);
    true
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

fn search(name: &[u8], all: bool, path_var: &[u8]) -> bool {
    if name.contains(&b'/') {
        if is_executable_file(name) {
            write_all(1, name);
            write_all(1, b"\n");
            return true;
        }
        return false;
    }
    let mut found = false;
    let mut start = 0usize;
    while start <= path_var.len() {
        let mut end = start;
        while end < path_var.len() && path_var[end] != b':' {
            end += 1;
        }
        let dir = &path_var[start..end];
        if !dir.is_empty() {
            if let Some((cand, clen)) = join(dir, name) {
                if is_executable_file(&cand[..clen]) {
                    write_all(1, &cand[..clen]);
                    write_all(1, b"\n");
                    found = true;
                    if !all {
                        return true;
                    }
                }
            }
        }
        if end == path_var.len() {
            break;
        }
        start = end + 1;
    }
    found
}

fn usage() {
    println!("usage: which [-a] COMMAND...");
    println!("  searches $PATH (default /bin:/disk/bin); -a prints every match");
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut all = false;
    let mut names: [&[u8]; MAX_ARGS] = [b""; MAX_ARGS];
    let mut nnames = 0usize;
    let mut only_paths = false;
    for i in 1..argc {
        let Some(arg) = (unsafe { argv_get(argc, argv, i) }) else { continue };
        if !only_paths && arg == b"--" {
            only_paths = true;
            continue;
        }
        if !only_paths && arg.len() > 1 && arg[0] == b'-' {
            match arg {
                b"-a" => all = true,
                b"-h" | b"--help" => {
                    usage();
                    return 0;
                }
                _ => {
                    usage();
                    return 2;
                }
            }
            continue;
        }
        if nnames >= MAX_ARGS {
            println!("which: too many arguments");
            return 2;
        }
        names[nnames] = arg;
        nnames += 1;
    }
    if nnames == 0 {
        usage();
        return 2;
    }
    let path_var = env_lookup(b"PATH").unwrap_or(DEFAULT_PATH);
    let mut status = 0;
    for name in names[..nnames].iter() {
        if name.is_empty() {
            status = 1;
            continue;
        }
        if !search(name, all, path_var) {
            status = 1;
        }
    }
    status
}
