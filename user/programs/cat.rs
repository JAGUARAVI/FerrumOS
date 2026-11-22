// cat: copy files or stdin to stdout.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn copy(fd: usize) -> bool {
    let mut buf = [0u8; 4096];
    loop {
        let n = read(fd, &mut buf);
        if n < 0 { return false; }
        if n == 0 { return true; }
        write_all(1, &buf[..n as usize]);
    }
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if argc <= 1 {
        return if copy(0) { 0 } else { 1 };
    }
    let mut status = 0;
    for i in 1..argc {
        let name = unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
        if name.is_empty() || name == b"-" {
            if !copy(0) { status = 1; }
            continue;
        }
        let fd = open(name, O_RDONLY);
        if fd < 0 {
            print!("cat: ");
            write_all(1, name);
            println!(": cannot open ({})", Dec(fd as i64));
            status = 1;
            continue;
        }
        if !copy(fd as usize) {
            print!("cat: ");
            write_all(1, name);
            println!(": read failed");
            status = 1;
        }
        close(fd as usize);
    }
    status
}
