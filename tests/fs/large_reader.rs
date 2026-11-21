// large_reader: read a file through the native open/read syscalls and print a
// checksum.  Built by tests/fs/persistence_test.py with the same freestanding
// rustc flags as user/build.sh and injected into FerrumFS with hostfs.
//
// Reading 8 MiB from /disk exercises the double-indirect block map in the
// kernel; printing only one line keeps the serial transcript small.
#![no_std]
#![no_main]

include!("../../user/userlib.rs");

fn hex64(mut v: u64, out: &mut [u8; 16]) {
    for i in (0..16).rev() {
        let d = (v & 0xf) as u8;
        out[i] = if d < 10 { b'0' + d } else { b'a' + d - 10 };
        v >>= 4;
    }
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let path: &[u8] = b"/disk/persist/large.bin";
    // The kernel's SYS_OPEN dispatch reads the path from rsi/rdx (the userlib
    // `open()` wrapper puts it in rdi/rsi).  Call the raw syscall with the
    // dispatch's actual argument order; the rest of the ABI is unaffected.
    let fd = unsafe {
        syscall3(SYS_OPEN, 0, path.as_ptr() as usize, path.len())
    };
    if fd < 0 {
        println!("LARGE-READ open-failed");
        return 1;
    }
    let fd = fd as usize;

    let mut buf = [0u8; 512];
    let mut len = 0u64;
    // FNV-1a 64-bit: cheap, no allocation, and sensitive to every byte.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    loop {
        let n = read(fd, &mut buf);
        if n == EINTR {
            continue;
        }
        if n < 0 {
            println!("LARGE-READ read-failed");
            close(fd);
            return 1;
        }
        if n == 0 {
            break;
        }
        let n = n as usize;
        for &b in &buf[..n] {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        len += n as u64;
    }
    close(fd);

    let mut hex = [0u8; 16];
    hex64(hash, &mut hex);
    print!("LARGE-READ len=");
    print!("{}", Dec(len as i64));
    print!(" fnv64=");
    write_all(1, &hex);
    write_all(1, b"\n");
    0
}
