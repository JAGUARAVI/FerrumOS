// ls: list directory entries through the native ABI.
//
// Supports the common `-a` (include dotfiles) and `-l` (size in bytes) forms.
// The kernel readdir window is 32 entries, which is the VFS sibling cap; this
// command never invents a second window or an unbounded scan.
#![no_std]
#![no_main]

include!("../userlib.rs");

const MAX_ENTS: usize = 32;
const MAX_PATHS: usize = 16;

fn is_dot_name(name: &[u8]) -> bool {
    name.first().copied() == Some(b'.')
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
        print!("ls: ");
        write_all(1, path);
        println!(": cannot open directory");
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

fn list_one(path: &[u8], show_all: bool, long: bool) -> i32 {
    let mut st = FsStat { size: 0, kind: 0, _pad: 0 };
    let r = stat_ex(path, &mut st);
    if r < 0 {
        print!("ls: ");
        write_all(1, path);
        println!(": no such file or directory");
        return 1;
    }
    if st.kind == 1 {
        list_dir(path, show_all, long)
    } else {
        if long {
            write_all(1, b"- ");
            print!("{} ", Dec(st.size as i64));
        }
        write_all(1, path);
        write_all(1, b"\n");
        0
    }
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
