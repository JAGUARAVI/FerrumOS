// tail: print the last N lines (default 10) of files or stdin.
// Small files are read whole; larger files use the final 256 KiB window.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn emit_lines(buf: &[u8], mut skip: usize) {
    let mut start = 0usize;
    if skip > 0 {
        for i in 0..buf.len() {
            if buf[i] == b'\n' {
                start = i + 1;
                skip -= 1;
                if skip == 0 { break; }
            }
        }
        if skip != 0 { return; }
    }
    write_all(1, &buf[start..]);
}

fn tail_fd(fd: usize, limit: u64) -> bool {
    let mut buf = [0u8; 262144];
    let size = lseek(fd, 0, 2);
    if size < 0 { return false; }
    let size = size as u64;
    let start = if size > buf.len() as u64 { size - buf.len() as u64 } else { 0 };
    if lseek(fd, start as i64, 0) < 0 { return false; }
    let mut len = 0usize;
    loop {
        if len >= buf.len() { break; }
        let n = read(fd, &mut buf[len..]);
        if n < 0 { return false; }
        if n == 0 { break; }
        len += n as usize;
    }
    let data = &buf[..len];
    let total = data.iter().filter(|&&b| b == b'\n').count() as u64
        + if len > 0 && data[len - 1] != b'\n' { 1 } else { 0 };
    let skip = total.saturating_sub(limit) as usize;
    emit_lines(data, skip);
    true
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
                None => { println!("tail: invalid line count"); return 2; }
            };
            first = 3;
        }
    }
    if first >= argc {
        return if tail_fd(0, limit) { 0 } else { 1 };
    }
    let mut status = 0;
    for i in first..argc {
        let name = unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
        let fd = open(name, O_RDONLY);
        if fd < 0 {
            print!("tail: ");
            write_all(1, name);
            println!(": cannot open ({})", Dec(fd as i64));
            status = 1;
            continue;
        }
        if !tail_fd(fd as usize, limit) { status = 1; }
        close(fd as usize);
    }
    status
}
