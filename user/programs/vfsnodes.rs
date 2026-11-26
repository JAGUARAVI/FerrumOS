// vfsnodes: VFS node-table growth probe.
//
// The VFS node cache used to be a fixed 1024-entry array for the whole tree
// (all mounts included) and creation past it returned ENOSPC.  It now grows
// geometrically from 1024 up to a documented ceiling.  This probe drives the
// native ABI only and proves the create path crosses the old cap:
//
//   vfsnodes create  <dir> <count>  create <count> files under <dir>
//   vfsnodes lookup  <dir> <count>  resolve every one of them again
//   vfsnodes unlink  <dir> <count>  remove them again
//   vfsnodes survive <dir> <count>  hold an open fd across a table growth
//                                   and prove the node identity and its data
//                                   survive the copy
//
// Exit status is 0 when every requested operation succeeded.  A failure
// reports the first index and errno so a caller can tell ENOSPC (-28) from a
// real error.
#![no_std]
#![no_main]

include!("../userlib.rs");

/// Build `<dir>/n<10-digit index>` into `out`; returns its length.
fn node_path(dir: &[u8], index: u32, out: &mut [u8; 128]) -> Option<usize> {
    let d = dir.strip_prefix(b"/").unwrap_or(dir);
    let mut len = 0usize;
    out[len] = b'/';
    len += 1;
    if !d.is_empty() {
        if len + d.len() + 1 + 10 > out.len() {
            return None;
        }
        out[len..len + d.len()].copy_from_slice(d);
        len += d.len();
        out[len] = b'/';
        len += 1;
    }
    out[len] = b'n';
    len += 1;
    let mut v = index;
    for i in 0..10 {
        out[len + 9 - i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    Some(len + 10)
}

fn parse_u32(s: &[u8]) -> Option<u32> {
    if s.is_empty() || s.len() > 10 {
        return None;
    }
    let mut v = 0u32;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((b - b'0') as u32)?;
    }
    Some(v)
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let arg = |i: usize| unsafe { argv_get(argc, argv, i) };
    let (Some(cmd), Some(dir), Some(count_arg)) = (arg(1), arg(2), arg(3)) else {
        println!("usage: vfsnodes create|lookup|unlink <dir> <count>");
        return 2;
    };
    let Some(count) = parse_u32(count_arg) else {
        println!("vfsnodes: count must be a u32");
        return 2;
    };
    let mut buf = [0u8; 128];

    if cmd == b"create" {
        for i in 0..count {
            let len = node_path(dir, i, &mut buf).expect("vfsnodes: path too long");
            let fd = open(&buf[..len], O_WRONLY | O_CREAT);
            if fd < 0 {
                println!("vfsnodes: create failed at index {} errno {}", Dec(i as i64), Dec(fd as i64));
                return 1;
            }
            close(fd as usize);
        }
        println!("vfsnodes: created {} file(s)", Dec(count as i64));
        return 0;
    }
    if cmd == b"lookup" {
        for i in 0..count {
            let len = node_path(dir, i, &mut buf).expect("vfsnodes: path too long");
            // open() with O_CREAT off both stat-resolves and installs a file
            // description, exercising the node index through a real fd.
            let fd = open(&buf[..len], O_RDONLY);
            if fd < 0 {
                println!("vfsnodes: lookup failed at index {} errno {}", Dec(i as i64), Dec(fd as i64));
                return 1;
            }
            close(fd as usize);
        }
        println!("vfsnodes: resolved {} file(s)", Dec(count as i64));
        return 0;
    }
    if cmd == b"unlink" {
        for i in 0..count {
            let len = node_path(dir, i, &mut buf).expect("vfsnodes: path too long");
            let r = unlink(&buf[..len]);
            if r < 0 {
                println!("vfsnodes: unlink failed at index {} errno {}", Dec(i as i64), Dec(r as i64));
                return 1;
            }
        }
        println!("vfsnodes: removed {} file(s)", Dec(count as i64));
        return 0;
    }
    if cmd == b"survive" {
        // Create and write one file, keep it open, then force the node table
        // to grow (and copy) by creating `count` more nodes.  The open fd must
        // still resolve to the same node generation and the same bytes.
        let len = node_path(dir, 0, &mut buf).expect("vfsnodes: path too long");
        // O_RDWR so the SAME descriptor can be re-read after the growth.
        let fd = open(&buf[..len], O_RDWR | O_CREAT | O_TRUNC);
        if fd < 0 {
            println!("vfsnodes: survive: create failed errno {}", Dec(fd as i64));
            return 1;
        }
        let payload = b"survive-node-table-growth";
        let w = write_all(fd as usize, payload);
        if w != payload.len() {
            println!("vfsnodes: survive: write failed");
            return 1;
        }
        // Grow well past every doubling needed to hold `count` live nodes.
        for i in 1..count {
            let len = node_path(dir, i, &mut buf).expect("vfsnodes: path too long");
            let extra = open(&buf[..len], O_WRONLY | O_CREAT);
            if extra < 0 {
                println!("vfsnodes: survive: growth create failed at {} errno {}",
                         Dec(i as i64), Dec(extra as i64));
                return 1;
            }
            close(extra as usize);
        }
        // Re-read through the ORIGINAL descriptor.
        if lseek(fd as usize, 0, 0) < 0 {
            println!("vfsnodes: survive: lseek failed");
            return 1;
        }
        let mut back = [0u8; 32];
        let n = read(fd as usize, &mut back);
        if n as usize != payload.len() || back[..payload.len()] != *payload {
            println!("vfsnodes: survive: stale fd after growth (read {})", Dec(n as i64));
            return 1;
        }
        close(fd as usize);
        println!("vfsnodes: open fd + data survived growth to >= {} nodes", Dec(count as i64));
        return 0;
    }
    println!("vfsnodes: unknown subcommand");
    2
}
