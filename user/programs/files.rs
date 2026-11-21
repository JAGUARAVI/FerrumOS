// files: reads /etc/version and /etc/motd through open/read/close, and asks
// the kernel for its identity with uname().  The static buffer deliberately
// produces a .bss (memsz > filesz) segment so the loader's zero-fill path is
// exercised.
#![no_std]
#![no_main]

include!("../userlib.rs");

static mut UNAME_BUF: [u8; 256] = [0; 256];

fn dump(path: &[u8]) -> bool {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        print!("files: open ");
        write_all(1, path);
        println!(" failed ({})", Dec(fd as i64));
        return false;
    }
    let fd = fd as usize;

    print!("files: --- ");
    write_all(1, path);
    write_all(1, b" ---\n");

    let mut buf = [0u8; 1024];
    let mut total = 0usize;
    let mut last = 0u8;
    loop {
        let n = read(fd, &mut buf);
        if n == EINTR {
            continue;
        }
        if n < 0 {
            println!("files: read failed ({})", Dec(n as i64));
            close(fd);
            return false;
        }
        if n == 0 {
            break;
        }
        let n = n as usize;
        total += n;
        last = buf[n - 1];
        write_all(1, &buf[..n]);
    }

    // Keep the transcript readable when a file lacks a trailing newline.
    if total > 0 && last != b'\n' {
        write_all(1, b"\n");
    }

    let c = close(fd);
    if c < 0 {
        println!("files: close failed ({})", Dec(c as i64));
        return false;
    }
    true
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    // uname first: it is cheap and independent of the archive contents.
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(UNAME_BUF) };
    let n = uname(&mut buf[..]);
    if n < 0 {
        println!("files: uname failed ({})", Dec(n as i64));
    } else {
        let n = n as usize;
        print!("files: uname = ");
        write_all(1, &buf[..n]);
        if n == 0 || buf[n - 1] != b'\n' {
            write_all(1, b"\n");
        }
    }

    let mut ok = true;
    ok &= dump(b"/etc/version");
    ok &= dump(b"/etc/motd");
    if ok {
        println!("files: done");
        0
    } else {
        println!("files: FAILED");
        1
    }
}
