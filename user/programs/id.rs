// id: print the caller's uid/gid and names from /etc/passwd and /etc/group.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn parse_u32(b: &[u8]) -> Option<u32> {
    if b.is_empty() {
        return None;
    }
    let mut v = 0u32;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((c - b'0') as u32)?;
    }
    Some(v)
}

fn read_file(path: &[u8], out: &mut [u8]) -> usize {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return 0;
    }
    let mut n = 0usize;
    while n < out.len() {
        let r = read(fd as usize, &mut out[n..]);
        if r <= 0 {
            break;
        }
        n += r as usize;
    }
    close(fd as usize);
    n
}

/// Field 0 is the name; `field` is 1-based (passwd uid=2/gid=3, group gid=2).
fn lookup_name(file: &[u8], id: u32, field: usize) -> Option<&[u8]> {
    for line in file.split(|&b| b == b'\n') {
        let mut it = line.split(|&b| b == b':');
        let name = it.next()?;
        for (i, part) in it.enumerate() {
            if i + 1 == field && parse_u32(part) == Some(id) {
                return Some(name);
            }
        }
    }
    None
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let uid = getuid();
    let gid = getgid();
    let mut passwd = [0u8; 4096];
    let mut group = [0u8; 4096];
    let pn = read_file(b"/etc/passwd", &mut passwd);
    let gn = read_file(b"/etc/group", &mut group);
    let uname = lookup_name(&passwd[..pn], uid, 2)
        .and_then(|b| core::str::from_utf8(b).ok())
        .unwrap_or("?");
    let gname = lookup_name(&group[..gn], gid, 2)
        .and_then(|b| core::str::from_utf8(b).ok())
        .unwrap_or("?");
    println!(
        "uid={}({}) gid={}({}) groups={}({})",
        Dec(uid as i64),
        uname,
        Dec(gid as i64),
        gname,
        Dec(gid as i64),
        gname
    );
    0
}
