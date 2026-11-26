// du: bounded native disk-usage walker.
//
// Usage: du [-s] [-a] PATH...
// Sizes are reported in KiB.  -s prints only each named path's total; -a
// prints every file and directory.  Symlinks are not followed.
#![no_std]
#![no_main]

include!("../userlib.rs");

/// Directory entries fetched per `readdir`.  A v2 `Dirent` is 272 bytes and
/// `walk` recurses to depth 32, so 64 entries is 17 KiB per frame; the
/// worst-case path (33 live frames) stays near 0.6 MiB of the 2 MiB user
/// stack.  A 32-entry window silently under-reported any large directory.
const MAX_ENTRIES: usize = 64;
const MAX_DEPTH: usize = 32;
/// `vfs::PATH_MAX`; the kernel rejects longer paths with `ENAMETOOLONG`.
const PATH_MAX: usize = 512;

fn join(dir: &[u8], name: &[u8], out: &mut [u8]) -> Option<usize> {
    if name.is_empty() {
        return None;
    }
    if dir.len() > out.len() {
        return None;
    }
    out[..dir.len()].copy_from_slice(dir);
    let mut n = dir.len();
    if n == 0 {
        out[0] = b'/';
        n = 1;
    } else if dir[n - 1] != b'/' {
        if n >= out.len() {
            return None;
        }
        out[n] = b'/';
        n += 1;
    }
    if n + name.len() >= out.len() {
        return None;
    }
    out[n..n + name.len()].copy_from_slice(name);
    Some(n + name.len())
}

fn show(kib: u64, path: &[u8]) {
    print!("{} ", Dec(kib as i64));
    write_all(1, path);
    println!();
}

fn kib(size: u64) -> u64 {
    (size + 1023) / 1024
}

fn perr(path: &[u8], e: isize) {
    print!("du: ");
    write_all(1, path);
    println!(": errno {}", Dec(e as i64));
}

/// Returns the byte total for `path`.  `all` prints every file; `summary`
/// suppresses subdirectory totals (the caller prints each named path).
fn walk(path: &[u8], depth: usize, all: bool, summary: bool, status: &mut i32) -> u64 {
    if depth > MAX_DEPTH {
        *status = 1;
        return 0;
    }
    let mut meta = FsMeta::zeroed();
    let r = stat_meta(path, &mut meta);
    if r < 0 {
        perr(path, r);
        *status = 1;
        return 0;
    }
    if meta.kind != 1 {
        if all || !summary {
            show(kib(meta.size), path);
        }
        return meta.size;
    }
    let mut entries = [Dirent::zeroed(); MAX_ENTRIES];
    let n = readdir(path, &mut entries);
    if n < 0 {
        perr(path, n);
        *status = 1;
        return 0;
    }
    // A directory that fills the window may have more entries; say so rather
    // than silently under-reporting the total.
    if n as usize >= MAX_ENTRIES {
        print!("du: directory larger than the readdir window: ");
        write_all(1, path);
        println!();
        *status = 1;
    }
    let mut total = 0u64;
    let mut child = [0u8; PATH_MAX];
    for i in 0..n as usize {
        let name = entries[i].name_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        let Some(len) = join(path, name, &mut child) else {
            continue;
        };
        let p = &child[..len];
        if entries[i].is_dir() {
            total += walk(p, depth + 1, all, summary, status);
        } else {
            total += entries[i].size;
            if all {
                show(kib(entries[i].size), p);
            }
        }
    }
    if !summary || depth == 0 {
        show(kib(total), path);
    }
    total
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut summary = false;
    let mut all = false;
    let mut only_paths = false;
    let mut paths: [&[u8]; 32] = [b""; 32];
    let mut npaths = 0usize;
    for i in 1..argc {
        let Some(arg) = (unsafe { argv_get(argc, argv, i) }) else { continue };
        if !only_paths && arg == b"--" {
            only_paths = true;
            continue;
        }
        if !only_paths && arg.len() > 1 && arg[0] == b'-' {
            for &c in &arg[1..] {
                match c {
                    b's' => summary = true,
                    b'a' => all = true,
                    _ => {
                        print!("du: invalid option -- '");
                        write_all(1, &[c]);
                        write_all(1, b"'\n");
                        return 2;
                    }
                }
            }
            continue;
        }
        if npaths == paths.len() {
            println!("du: too many paths");
            return 2;
        }
        paths[npaths] = arg;
        npaths += 1;
    }
    if npaths == 0 {
        paths[0] = b".";
        npaths = 1;
    }
    let mut status = 0;
    for i in 0..npaths {
        let _ = walk(paths[i], 0, all, summary, &mut status);
    }
    status
}
