// mount: list mounts or mount SOURCE TARGET [ro] through SYS_MOUNT.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn kind_name(kind: u8) -> &'static [u8] {
    match kind {
        0 => b"memfs",
        // Kind 1 was FerrumFS1 and is no longer produced; the numeric
        // MountInfo ABI preserves the old gap, so FFS2 stays kind 3.
        1 => b"unknown",
        2 => b"fat32",
        3 => b"ferrumfs2",
        4 => b"devtmpfs",
        _ => b"unknown",
    }
}

fn list() -> i32 {
    let zero = MountInfo {
        point: [0; 64], source: [0; 24], kind: 0, rw: 0,
        _pad: [0; 2], refs: 0, free_bytes: 0, total_bytes: 0,
    };
    let mut out = [zero; 16];
    let n = mounts(&mut out);
    if n < 0 {
        println!("mount: mounts failed ({})", Dec(n as i64));
        return 1;
    }
    for m in &out[..(n as usize).min(out.len())] {
        write_all(1, m.source_str());
        write_all(1, b" on ");
        write_all(1, m.point_str());
        write_all(1, b" type ");
        write_all(1, kind_name(m.kind));
        write_all(1, if m.rw != 0 { b" (rw)\n" } else { b" (ro)\n" });
    }
    0
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if argc <= 1 {
        return list();
    }
    let a1 = unsafe { argv_get(argc, argv, 1) }.unwrap_or(b"");
    if a1 == b"-l" {
        return list();
    }
    if argc < 3 {
        println!("usage: mount [SOURCE TARGET [ro]]");
        return 2;
    }
    let a2 = unsafe { argv_get(argc, argv, 2) }.unwrap_or(b"");
    let flags = if argc >= 4 {
        unsafe { argv_get(argc, argv, 3) }.map(|a| a == b"ro").unwrap_or(false)
    } else {
        false
    } as usize;
    let r = mount(a1, a2, flags);
    if r < 0 {
        println!("mount: failed ({})", Dec(r as i64));
        return 1;
    }
    0
}
