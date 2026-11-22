// grep: fixed-string line matching (no regex options yet).
#![no_std]
#![no_main]

include!("../userlib.rs");

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() { return true; }
    if needle.len() > hay.len() { return false; }
    for i in 0..=(hay.len() - needle.len()) {
        if &hay[i..i + needle.len()] == needle { return true; }
    }
    false
}

fn scan(fd: usize, needle: &[u8], prefix: Option<&[u8]>) -> (bool, bool) {
    let mut buf = [0u8; 4096];
    let mut line = [0u8; 4096];
    let mut len = 0usize;
    let mut matched = false;
    loop {
        let n = read(fd, &mut buf);
        if n < 0 { return (matched, false); }
        if n == 0 { break; }
        for &b in &buf[..n as usize] {
            if len < line.len() { line[len] = b; }
            len += 1;
            if b == b'\n' {
                let l = &line[..len.min(line.len())];
                if contains(l, needle) {
                    matched = true;
                    if let Some(p) = prefix {
                        write_all(1, p);
                        write_all(1, b":");
                    }
                    write_all(1, l);
                }
                len = 0;
            }
        }
    }
    if len > 0 {
        let l = &line[..len.min(line.len())];
        if contains(l, needle) {
            matched = true;
            if let Some(p) = prefix {
                write_all(1, p);
                write_all(1, b":");
            }
            write_all(1, l);
            write_all(1, b"\n");
        }
    }
    (matched, true)
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if argc < 2 {
        println!("usage: grep PATTERN [FILE...]");
        return 2;
    }
    let pat = unsafe { argv_get(argc, argv, 1) }.unwrap_or(b"");
    if argc == 2 {
        let (m, ok) = scan(0, pat, None);
        return if !ok { 2 } else if m { 0 } else { 1 };
    }
    let mut any = false;
    let mut status = 1;
    for i in 2..argc {
        let name = unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
        let fd = open(name, O_RDONLY);
        if fd < 0 {
            print!("grep: ");
            write_all(1, name);
            println!(": cannot open ({})", Dec(fd as i64));
            status = 2;
            continue;
        }
        let (m, ok) = scan(fd as usize, pat, Some(name));
        close(fd as usize);
        if !ok { status = 2; }
        any |= m;
    }
    if status == 2 { 2 } else if any { 0 } else { 1 }
}
