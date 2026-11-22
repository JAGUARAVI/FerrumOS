// head: print the first N lines (default 10) of files or stdin.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn emit(fd: usize, limit: u64) -> bool {
    let mut buf = [0u8; 4096];
    let mut seen = 0u64;
    loop {
        let n = read(fd, &mut buf);
        if n < 0 { return false; }
        if n == 0 { return true; }
        let n = n as usize;
        let mut end = n;
        for i in 0..n {
            if buf[i] == b'\n' {
                seen += 1;
                if seen >= limit {
                    end = i + 1;
                    break;
                }
            }
        }
        write_all(1, &buf[..end]);
        if seen >= limit { return true; }
    }
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut limit = 10u64;
    let mut first = 1usize;
    if argc > 2 {
        let a = unsafe { argv_get(argc, argv, 1) }.unwrap_or(b"");
        if a == b"-n" {
            let b = unsafe { argv_get(argc, argv, 2) }.unwrap_or(b"");
            limit = match core::str::from_utf8(b).ok().and_then(|s| s.parse::<u64>().ok()) {
                Some(v) => v,
                None => { println!("head: invalid line count"); return 2; }
            };
            first = 3;
        }
    }
    if first >= argc {
        return if emit(0, limit) { 0 } else { 1 };
    }
    let mut status = 0;
    for i in first..argc {
        let name = unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
        let fd = open(name, O_RDONLY);
        if fd < 0 {
            print!("head: ");
            write_all(1, name);
            println!(": cannot open ({})", Dec(fd as i64));
            status = 1;
            continue;
        }
        if !emit(fd as usize, limit) { status = 1; }
        close(fd as usize);
    }
    status
}
