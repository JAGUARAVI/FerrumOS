// ln: create hard links or symbolic links through the native VFS.
//
// Usage: ln [-s] [-f] TARGET LINK_NAME
// -s creates a symlink; -f removes an existing LINK_NAME first.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn usage() -> i32 {
    println!("usage: ln [-s] [-f] TARGET LINK_NAME");
    2
}

fn perr(path: &[u8], e: isize) {
    print!("ln: ");
    write_all(1, path);
    println!(": errno {}", Dec(e as i64));
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut symbolic = false;
    let mut force = false;
    let mut only_paths = false;
    let mut operands: [&[u8]; 2] = [b""; 2];
    let mut n = 0usize;
    for i in 1..argc {
        let Some(arg) = (unsafe { argv_get(argc, argv, i) }) else { continue };
        if !only_paths && arg == b"--" {
            only_paths = true;
            continue;
        }
        if !only_paths && arg.len() > 1 && arg[0] == b'-' {
            for &c in &arg[1..] {
                match c {
                    b's' => symbolic = true,
                    b'f' => force = true,
                    _ => {
                        print!("ln: invalid option -- '");
                        write_all(1, &[c]);
                        write_all(1, b"'\n");
                        return 2;
                    }
                }
            }
            continue;
        }
        if n == operands.len() {
            return usage();
        }
        operands[n] = arg;
        n += 1;
    }
    if n != operands.len() {
        return usage();
    }
    if force {
        // ENOENT is fine; other errors are left for link()/symlink() to report.
        let _ = unlink(operands[1]);
    }
    let r = if symbolic {
        symlink(operands[0], operands[1])
    } else {
        link(operands[0], operands[1])
    };
    if r < 0 {
        perr(operands[1], r);
        1
    } else {
        0
    }
}
