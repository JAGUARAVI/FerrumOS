// chown: change native VFS owner/group IDs.
//
// Usage: chown UID[:GID] PATH...
// UID/GID are decimal; -1 means "leave unchanged".  Name lookup is deliberately
// not implemented in this small alpha tool (use numeric IDs).
#![no_std]
#![no_main]

include!("../userlib.rs");

fn parse_id(b: &[u8]) -> Option<i32> {
    if b == b"-1" {
        return Some(-1);
    }
    if b.is_empty() || b.len() > 10 {
        return None;
    }
    let mut v: u64 = 0;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (c - b'0') as u64;
        if v > i32::MAX as u64 {
            return None;
        }
    }
    Some(v as i32)
}

fn split_owner(b: &[u8]) -> Option<(i32, i32)> {
    let mut it = b.splitn(2, |&c| c == b':');
    let uid = parse_id(it.next()?)?;
    let gid = match it.next() {
        Some(g) => parse_id(g)?,
        None => -1,
    };
    Some((uid, gid))
}

fn perr(path: &[u8], e: isize) {
    print!("chown: ");
    write_all(1, path);
    println!(": errno {}", Dec(e as i64));
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if argc < 3 {
        println!("usage: chown UID[:GID] PATH...");
        return 2;
    }
    let owner_arg = unsafe { argv_get(argc, argv, 1) }.unwrap_or(b"");
    let Some((uid, gid)) = split_owner(owner_arg) else {
        print!("chown: invalid owner: ");
        write_all(1, owner_arg);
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
        let r = chown(path, uid, gid);
        if r < 0 {
            perr(path, r);
            status = 1;
        }
    }
    status
}
