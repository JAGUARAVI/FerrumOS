// chown: change native VFS owner/group IDs.
//
// Usage: chown OWNER[:GROUP] PATH...
//
// OWNER and GROUP may be decimal IDs, names from `/etc/passwd` and
// `/etc/group`, or `-1` to leave that field unchanged.  Numeric-only was a
// real limitation: `chown alice file` is what every install script and every
// `cp -p`-style tool writes, and failing it forced users to look the uid up
// first.  A name that is not in the database is reported as such rather than
// silently treated as an ID.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn parse_id(b: &[u8]) -> Option<i32> {
    if b == b"-1" {
        return Some(-1);
    }
    if b.is_empty() || b.len() > 10 {
        return None;
    }
    let mut v: u64 = 0;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (c - b'0') as u64;
        if v > i32::MAX as u64 {
            return None;
        }
    }
    Some(v as i32)
}

/// Read a small text file into `buf`, returning the byte count (0 on error).
fn read_small(path: &[u8], buf: &mut [u8]) -> usize {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return 0;
    }
    let mut n = 0usize;
    while n < buf.len() {
        let r = read(fd as usize, &mut buf[n..]);
        if r <= 0 {
            break;
        }
        n += r as usize;
    }
    close(fd as usize);
    n
}

/// Look `name` up in a passwd- or group-style database.
///
/// Column 0 is the name; `id_col` selects the ID column (3 for `/etc/passwd`'s
/// uid — name, passwd, uid — and 2 for `/etc/group`'s gid — name, passwd, gid).
/// Blank lines and `#` comments are skipped, as the login tools treat them.
fn lookup_name(path: &[u8], name: &[u8], id_col: usize) -> Option<i32> {
    let mut buf = [0u8; 8192];
    let n = read_small(path, &mut buf);
    if n == 0 {
        return None;
    }
    for line in buf[..n].split(|&c| c == b'\n') {
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        // Walk the colon-separated fields.  The name has to match column 0
        // before the ID column is trusted, so a name that happens to appear
        // in a comment or a home directory cannot resolve to an ID.
        let mut col = 0usize;
        let mut start = 0usize;
        let mut matched = false;
        let mut found: Option<i32> = None;
        for i in 0..=line.len() {
            if i != line.len() && line[i] != b':' {
                continue;
            }
            let field = &line[start..i];
            if col == 0 {
                if field != name {
                    break;
                }
                matched = true;
            } else if col == id_col && matched {
                found = parse_id(field);
                break;
            }
            col += 1;
            start = i + 1;
        }
        if let Some(v) = found {
            return Some(v);
        }
    }
    None
}

/// Resolve an owner/group argument: decimal ID, `-1`, or a database name.
fn resolve_owner(spec: &[u8], db: &[u8], id_col: usize) -> Option<i32> {
    if spec.is_empty() {
        return None;
    }
    if let Some(v) = parse_id(spec) {
        return Some(v);
    }
    lookup_name(db, spec, id_col)
}

fn split_owner(b: &[u8]) -> Option<(i32, i32)> {
    let mut it = b.splitn(2, |&c| c == b':');
    let user = it.next()?;
    let uid = resolve_owner(user, b"/etc/passwd", 2)?;
    let gid = match it.next() {
        Some(g) if !g.is_empty() => resolve_owner(g, b"/etc/group", 2)?,
        // A bare user name with no group takes that user's primary gid, which
        // is column 3 of /etc/passwd -- that is what `chown alice file` means.
        _ => {
            if parse_id(user).is_some() {
                -1
            } else {
                lookup_name(b"/etc/passwd", user, 3).unwrap_or(-1)
            }
        }
    };
    Some((uid, gid))
}
fn perr(path: &[u8], e: isize) {
    print!("chown: ");
    write_all(1, path);
    println!(": errno {}", Dec(e as i64));
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if argc < 3 {
        println!("usage: chown OWNER[:GROUP] PATH...");
        return 2;
    }
    let owner_arg = unsafe { argv_get(argc, argv, 1) }.unwrap_or(b"");
    let Some((uid, gid)) = split_owner(owner_arg) else {
        print!("chown: invalid owner: ");
        write_all(1, owner_arg);
        write_all(1, b"\n");
        return 2;
    };
    let mut status = 0;
    for i in 2..argc {
        let path = unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
        if path.is_empty() {
            status = 1;
            continue;
        }
        let r = chown(path, uid, gid);
        if r < 0 {
            perr(path, r);
            status = 1;
        }
    }
    status
}
