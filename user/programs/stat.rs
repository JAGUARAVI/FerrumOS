// stat: report native VFS metadata through the versioned `SYS_STAT_META` (105).
//
// The kernel validates the `FsMeta` header and fills inode, mode (including
// file-type bits), uid/gid, nlink, blocks and timestamps from `vfs::stat_info`.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn type_name(kind: u32) -> &'static [u8] {
    match kind {
        0 => b"file",
        1 => b"directory",
        2 => b"symlink",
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
        let mut meta = FsMeta::zeroed();
        let r = stat_meta(path, &mut meta);
        if r < 0 {
            perr(path, r);
            status = 1;
            continue;
        }
        print!("stat: ");
        write_all(1, path);
        print!(" type=");
        write_all(1, type_name(meta.kind));
        print!(" mode=0o{:o}", meta.mode);
        print!(
            " uid={} gid={} nlink={} size={} blocks={} mtime={} ino={}",
            Dec(meta.uid as i64),
            Dec(meta.gid as i64),
            Dec(meta.nlink as i64),
            Dec(meta.size as i64),
            Dec(meta.blocks as i64),
            Dec(meta.mtime as i64),
            Dec(meta.ino as i64)
        );
        println!();
    }
    status
}
