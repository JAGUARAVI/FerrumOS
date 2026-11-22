// whoami: resolve the effective/real uid name from /etc/passwd.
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

fn lookup_name(file: &[u8], uid: u32) -> Option<&[u8]> {
    for line in file.split(|&b| b == b'\n') {
        let mut it = line.split(|&b| b == b':');
        let name = it.next()?;
        let _password = it.next()?;
        let id = it.next()?;
        if parse_u32(id) == Some(uid) {
            return Some(name);
        }
    }
    None
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let uid = getuid();
    let mut passwd = [0u8; 4096];
    let n = read_file(b"/etc/passwd", &mut passwd);
    if let Some(name) = lookup_name(&passwd[..n], uid) {
        write_all(1, name);
        write_all(1, b"\n");
    } else {
        println!("{}", Dec(uid as i64));
    }
    0
}
