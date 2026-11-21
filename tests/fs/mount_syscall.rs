// mount_syscall: exercise SYS_MOUNT / SYS_UMOUNT / SYS_MOUNTS through the
// native ABI, including duplicate-volume rejection, rollback of the
// auto-created mount point, EBUSY on a non-empty mount, and EROFS writes.
//
// Built by tests/fs/mount_fat_test.py with the userland flags and injected
// into the seed FerrumFS image at /bin/mount_syscall.
#![no_std]
#![no_main]

include!("../../user/userlib.rs");

fn empty_info() -> MountInfo {
    MountInfo {
        point: [0; 64],
        source: [0; 24],
        kind: 0,
        rw: 0,
        _pad: [0; 2],
        refs: 0,
        free_bytes: 0,
        total_bytes: 0,
    }
}

fn read_file(path: &[u8], out: &mut [u8]) -> (isize, usize) {
    // Use the documented wrapper first.  Older FerrumOS kernels dispatched
    // SYS_OPEN from RSI/RDX; fall back to that raw order so the probe runs on
    // both the pre-fix and post-fix kernel.
    let mut fd = open(path, 0);
    if fd < 0 {
        fd = unsafe { syscall3(SYS_OPEN, 0, path.as_ptr() as usize, path.len()) };
    }
    if fd < 0 {
        return (fd, 0);
    }
    let fd = fd as usize;
    let mut total = 0usize;
    loop {
        let n = read(fd, &mut out[total..]);
        if n == EINTR {
            continue;
        }
        if n < 0 {
            close(fd);
            return (n, total);
        }
        if n == 0 {
            break;
        }
        total += n as usize;
        if total >= out.len() {
            break;
        }
    }
    close(fd);
    (0, total)
}

fn check(name: &str, ok: bool, pass: &mut u32, fail: &mut u32) {
    if ok {
        *pass += 1;
        println!("MOUNTCHECK {} PASS", name);
    } else {
        *fail += 1;
        println!("MOUNTCHECK {} FAIL", name);
    }
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let mut pass = 0u32;
    let mut fail = 0u32;
    let mut list = [empty_info(); 8];

    let n0 = mounts(&mut list);
    check("mounts-initial", n0 >= 3, &mut pass, &mut fail);

    check(
        "mkdir-mnt",
        mkdir(b"/mnt") >= 0,
        &mut pass,
        &mut fail,
    );
    check(
        "mount-fs2-rw",
        mount(b"ata1m", b"/mnt/sys", 0) == 0,
        &mut pass,
        &mut fail,
    );

    let proof = b"syscall-mount-proof\n";
    check(
        "write-proof",
        write_file(b"/mnt/sys/proof.txt", proof) == proof.len() as isize,
        &mut pass,
        &mut fail,
    );
    let mut buf = [0u8; 128];
    let (rc, len) = read_file(b"/mnt/sys/proof.txt", &mut buf);
    check(
        "read-proof",
        rc == 0 && len == proof.len() && &buf[..len] == proof,
        &mut pass,
        &mut fail,
    );

    let dup = mount(b"ata1m", b"/mnt/sys2", 0);
    check("duplicate-volume-ebusy", dup == EBUSY, &mut pass, &mut fail);
    check(
        "mountpoint-rollback",
        stat(b"/mnt/sys2") == ENOENT,
        &mut pass,
        &mut fail,
    );

    check(
        "mkdir-fat2",
        mkdir(b"/mnt/fat2") >= 0,
        &mut pass,
        &mut fail,
    );
    check(
        "mount-fat-ro",
        mount(b"ata0s", b"/mnt/fat2", 1) == 0,
        &mut pass,
        &mut fail,
    );
    check(
        "fat-ro-write-eroFS",
        write_file(b"/mnt/fat2/RO.TXT", b"nope\n") == EROFS,
        &mut pass,
        &mut fail,
    );
    let mut fat = [0u8; 128];
    let (rc, flen) = read_file(b"/mnt/fat2/HELLO.TXT", &mut fat);
    check(
        "fat-read-hello",
        rc == 0 && flen == b"fat32 read ok\n".len() && &fat[..flen] == b"fat32 read ok\n",
        &mut pass,
        &mut fail,
    );

    check(
        "umount-nonempty-ebusy",
        umount(b"/mnt/sys") == EBUSY,
        &mut pass,
        &mut fail,
    );
    check(
        "unlink-proof",
        unlink(b"/mnt/sys/proof.txt") == 0,
        &mut pass,
        &mut fail,
    );
    check(
        "umount-after-empty",
        umount(b"/mnt/sys") == 0,
        &mut pass,
        &mut fail,
    );
    check(
        "remount-readonly",
        mount(b"ata1m", b"/mnt/sys", 1) == 0,
        &mut pass,
        &mut fail,
    );
    check(
        "readonly-write-eroFS",
        write_file(b"/mnt/sys/RO2.TXT", b"nope\n") == EROFS,
        &mut pass,
        &mut fail,
    );
    check(
        "umount-readonly",
        umount(b"/mnt/sys") == 0,
        &mut pass,
        &mut fail,
    );

    let n1 = mounts(&mut list);
    check("mounts-multi", n1 >= 4, &mut pass, &mut fail);

    println!("MOUNTTEST {} passed, {} failed", pass, fail);
    if fail == 0 {
        println!("MOUNTTEST OK");
        0
    } else {
        1
    }
}
