// hostname: print the configured UTS nodename (SYS_HOSTNAME, 103).
#![no_std]
#![no_main]

include!("../userlib.rs");

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let mut buf = [0u8; 64];
    match hostname_get(&mut buf) {
        Ok(n) if n > 0 => {
            write_all(1, &buf[..n]);
            write_all(1, b"\n");
            return 0;
        }
        Ok(_) => {
            println!("hostname: empty");
            return 1;
        }
        Err(_) => {}
    }
    // Fallback for an old kernel without SYS_HOSTNAME: the initrd value.
    let fd = open(b"/etc/hostname", O_RDONLY);
    if fd < 0 {
        // Fall back to the kernel identity rather than inventing a hostname.
        println!("ferrum");
        return 0;
    }
    let mut buf = [0u8; 128];
    let n = read(fd as usize, &mut buf);
    close(fd as usize);
    if n <= 0 {
        println!("hostname: empty");
        return 1;
    }
    let mut end = n as usize;
    while end > 0 && (buf[end - 1] == b'\n' || buf[end - 1] == b'\r') {
        end -= 1;
    }
    write_all(1, &buf[..end]);
    write_all(1, b"\n");
    0
}
