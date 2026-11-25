// chmod: change native VFS permission bits.
//
// Usage: chmod MODE PATH...
// MODE is octal, up to 07777.  The kernel applies DAC/ownership policy; this
// tool is not a security boundary.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn parse_mode(b: &[u8]) -> Option<u32> {
    if b.is_empty() || b.len() > 5 {
        return None;
    }
    let mut v = 0u32;
    for &c in b {
        if !(b'0'..=b'7').contains(&c) {
            return None;
        }
        v = v * 8 + (c - b'0') as u32;
        if v > 0o7777 {
            return None;
        }
    }
    Some(v)
}

fn perr(path: &[u8], e: isize) {
    print!("chmod: ");
    write_all(1, path);
    println!(": errno {}", Dec(e as i64));
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if argc < 3 {
        println!("usage: chmod MODE PATH...");
        return 2;
    }
    let mode_arg = unsafe { argv_get(argc, argv, 1) }.unwrap_or(b"");
    let Some(mode) = parse_mode(mode_arg) else {
        print!("chmod: invalid mode: ");
        write_all(1, mode_arg);
        write_all(1, b"\n");
        return 2;
    };
    let mut status = 0;
    for i in 2..argc {
        let path = unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
        if path.is_empty() {
            status = 1;
            continue;
        }
        let r = chmod(path, mode);
        if r < 0 {
            perr(path, r);
            status = 1;
        }
    }
    status
}
