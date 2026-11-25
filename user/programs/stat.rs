// stat: report the metadata exposed by the native VFS stat call.
//
// The native `SYS_STAT` result currently carries only type and size; mode,
// uid/gid and timestamps are not exposed through this ABI.  Do not print
// invented values.  `ls -l` uses the same metadata.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn type_name(kind: u32) -> &'static [u8] {
    match kind {
        0 => b"file",
        1 => b"directory",
        _ => b"other",
    }
}

fn perr(path: &[u8], e: isize) {
    print!("stat: ");
    write_all(1, path);
    println!(": errno {}", Dec(e as i64));
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if argc < 2 {
        println!("usage: stat PATH...");
        return 2;
    }
    let mut status = 0;
    for i in 1..argc {
        let path = unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
        if path.is_empty() {
            status = 1;
            continue;
        }
        let mut st = FsStat { size: 0, kind: 0, _pad: 0 };
        let r = stat_ex(path, &mut st);
        if r < 0 {
            perr(path, r);
            status = 1;
            continue;
        }
        print!("stat: ");
        write_all(1, path);
        print!(" type=");
        write_all(1, type_name(st.kind));
        println!(" size={}", Dec(st.size as i64));
    }
    status
}
