// df: report mounted filesystems and free/total space via SYS_MOUNTS.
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

fn print_mib(bytes: u64) -> u64 {
    bytes / (1024 * 1024)
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let zero = MountInfo {
        point: [0; 64],
        source: [0; 24],
        kind: 0,
        rw: 0,
        _pad: [0; 2],
        refs: 0,
        free_bytes: 0,
        total_bytes: 0,
    };
    let mut out = [zero; 16];
    let n = mounts(&mut out);
    if n < 0 {
        println!("df: mounts failed ({})", Dec(n as i64));
        return 1;
    }
    println!("Filesystem      Type       Size  Avail  Mounted on");
    let mut total_free = 0u64;
    let mut total_size = 0u64;
    for i in 0..(n as usize).min(out.len()) {
        let m = &out[i];
        total_free = total_free.saturating_add(m.free_bytes);
        total_size = total_size.saturating_add(m.total_bytes);
        print!("/dev/");
        write_all(1, m.source_str());
        write_all(1, b"  ");
        write_all(1, kind_name(m.kind));
        write_all(1, b"  ");
        print!("{}  {}  ", Dec(print_mib(m.total_bytes) as i64),
               Dec(print_mib(m.free_bytes) as i64));
        write_all(1, m.point_str());
        write_all(1, b"\n");
    }
    println!("Total: {} MiB size, {} MiB free",
             Dec(print_mib(total_size) as i64),
             Dec(print_mib(total_free) as i64));
    0
}
