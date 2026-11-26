// ls: list directory entries through the native ABI.
//
// Supports the common `-a` (include dotfiles) and `-l` (size in bytes) forms.
// The kernel readdir window is 4096 entries; the userland window below is the
// only limit this command imposes, and it reports truncation explicitly.
#![no_std]
#![no_main]

include!("../userlib.rs");

/// Directory entries fetched per `readdir`.  A v2 `Dirent` is 272 bytes, so
/// 512 entries is 136 KiB of the 2 MiB user stack and covers any realistic
/// directory (`/bin` alone holds 100+ programs).  The old 32-entry window
/// silently listed only the first 32.
const MAX_ENTS: usize = 512;
const MAX_PATHS: usize = 16;
/// Kernel `SYS_*` path arguments are 1..=511 bytes (`user::PATH_BUF`, the
/// VFS `PATH_MAX`); one component may be 255 bytes.
const PATH_BUF: usize = 512;

fn is_dot_name(name: &[u8]) -> bool {
    name.first().copied() == Some(b'.')
}

/// Native VFS syscalls take absolute paths: the kernel VFS has no per-task
/// cwd and rejects a path whose first byte is not `/`.  The native shell keeps
/// a logical cwd and exports it as `PWD`, so a relative operand is joined
/// against it here.  With no `PWD` (for example `run /bin/ls` from the kernel
/// monitor) the kernel-shell root is the only base the program can assume.
fn resolve_path(operand: &[u8], out: &mut [u8; PATH_BUF]) -> Option<usize> {
    if operand.is_empty() {
        return None;
    }
    let mut n = 0usize;
    if operand[0] != b'/' {
        let pwd = env_lookup(b"PWD").unwrap_or(b"/");
        let pwd = if pwd.first().copied() == Some(b'/') {
            pwd
        } else {
            b"/"
        };
        if pwd.len() + 1 + operand.len() > out.len() {
            return None;
        }
        out[..pwd.len()].copy_from_slice(pwd);
        n = pwd.len();
        if out[n - 1] != b'/' {
            out[n] = b'/';
            n += 1;
        }
    }
    if n + operand.len() >= out.len() {
        return None;
    }
    out[n..n + operand.len()].copy_from_slice(operand);
    Some(n + operand.len())
}

/// Diagnostics go to stderr, like `rm`, `mkdir` and `find`; only listings use
/// stdout.  The operand is printed as the user typed it, not the resolved path.
fn fail(operand: &[u8], msg: &[u8]) {
    write_all(2, b"ls: ");
    write_all(2, operand);
    write_all(2, b": ");
    write_all(2, msg);
    write_all(2, b"\n");
}

fn cmp_name(a: &[u8], b: &[u8]) -> core::cmp::Ordering {
    let n = a.len().min(b.len());
    let mut i = 0;
    while i < n {
        if a[i] != b[i] {
            return a[i].cmp(&b[i]);
        }
        i += 1;
    }
    a.len().cmp(&b.len())
}

fn print_name(name: &[u8], dir: bool) {
    write_all(1, name);
    if dir {
        write_all(1, b"/");
    }
}

fn list_dir(path: &[u8], show_all: bool, long: bool) -> i32 {
    let mut ents = [Dirent::zeroed(); MAX_ENTS];
    let n = readdir(path, &mut ents);
    if n < 0 {
        return 1;
    }
    let mut count = (n as usize).min(MAX_ENTS);
    // Stable insertion sort: readdir returns sibling order, ls users expect
    // lexical order and the cap is small enough that this is free.
    let mut i = 1;
    while i < count {
        let mut j = i;
        while j > 0 && cmp_name(&ents[j - 1].name, &ents[j].name) == core::cmp::Ordering::Greater {
            ents.swap(j - 1, j);
            j -= 1;
        }
        i += 1;
    }
    // If the directory is exactly as large as the window, the listing may be
    // truncated.  Say so rather than silently showing a prefix: that silent
    // prefix is what hid `/bin` entries behind a 32-entry buffer.
    if n as usize >= MAX_ENTS {
        fail(path, b"listing truncated (directory larger than the readdir window)");
    }
    let mut printed = 0usize;
    for e in ents[..count].iter() {
        let name = e.name.split(|&b| b == 0).next().unwrap_or(b"");
        if !show_all && is_dot_name(name) {
            continue;
        }
        if long {
            if e.kind == 1 {
                write_all(1, b"d ");
            } else {
                write_all(1, b"- ");
            }
            print!("{} ", Dec(e.size as i64));
            print_name(name, e.kind == 1);
            write_all(1, b"\n");
        } else {
            print_name(name, e.kind == 1);
            write_all(1, b"  ");
            printed += 1;
        }
    }
    if !long && printed > 0 {
        write_all(1, b"\n");
    }
    0
}

fn list_one(operand: &[u8], show_all: bool, long: bool) -> i32 {
    if operand.is_empty() {
        fail(operand, b"no such file or directory");
        return 1;
    }
    let mut path = [0u8; PATH_BUF];
    let Some(len) = resolve_path(operand, &mut path) else {
        fail(operand, b"name too long");
        return 1;
    };
    let path = &path[..len];
    let mut st = FsStat { size: 0, kind: 0, _pad: 0 };
    let r = stat_ex(path, &mut st);
    if r < 0 {
        fail(operand, b"no such file or directory");
        return 1;
    }
    if st.kind != 1 {
        if long {
            write_all(1, b"- ");
            print!("{} ", Dec(st.size as i64));
        }
        write_all(1, operand);
        write_all(1, b"\n");
        return 0;
    }
    if list_dir(path, show_all, long) != 0 {
        fail(operand, b"cannot open directory");
        return 1;
    }
    0
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut show_all = false;
    let mut long = false;
    let mut paths: [&[u8]; MAX_PATHS] = [b""; MAX_PATHS];
    let mut npaths = 0usize;
    let mut only_paths = false;
    for i in 1..argc {
        let Some(arg) = (unsafe { argv_get(argc, argv, i) }) else { continue };
        if !only_paths && arg == b"--" {
            only_paths = true;
            continue;
        }
        if !only_paths && arg.len() > 1 && arg[0] == b'-' {
            let mut ok = true;
            for &c in &arg[1..] {
                match c {
                    b'a' => show_all = true,
                    b'l' => long = true,
                    _ => {
                        print!("ls: invalid option -- '");
                        write_all(1, &[c]);
                        println!("'");
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                return 2;
            }
            continue;
        }
        if npaths < MAX_PATHS {
            paths[npaths] = arg;
            npaths += 1;
        }
    }
    if npaths == 0 {
        paths[0] = b".";
        npaths = 1;
    }
    let mut status = 0;
    for i in 0..npaths {
        if npaths > 1 {
            if i != 0 {
                write_all(1, b"\n");
            }
            write_all(1, paths[i]);
            write_all(1, b":\n");
        }
        status |= list_one(paths[i], show_all, long);
    }
    status
}
