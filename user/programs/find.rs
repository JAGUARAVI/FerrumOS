// find: bounded directory walk with a basename glob and a type filter.
//
// Syntax: find [PATH...] [-name PATTERN] [-maxdepth N] [-type f|d|l]
//
// The default depth is 8 (hard maximum 16) and one run visits at most 4096
// entries.  PATTERN supports only `*` and `?`; there is no expression
// language, -exec, -mtime or symlink following.  Symlinks are reported as
// type `l` and never traversed.
#![no_std]
#![no_main]

include!("../userlib.rs");

const PATH_BUF: usize = 512;
const MAX_PATHS: usize = 16;
const MAX_PATTERN: usize = 64;
const HARD_DEPTH: usize = 16;
const MAX_ENTRIES: usize = 4096;
/// Directory entries fetched per `readdir` call while walking.  The kernel
/// window is 4096, but `visit` recurses and a v2 `Dirent` is 272 bytes, so
/// the per-frame batch must stay small.  Stack arithmetic for the worst
/// legal walk (depth 16 = 17 live `visit` frames, each holding one batch and
/// one `[u8; PATH_BUF]` join buffer):
///
///   128 * 272              = 34,816 B per frame
///   17 frames * 34,816     = 591,872 B
///   17 * (512 + ~256)      =  13,056 B paths/locals
///   total                  ~605 KiB of the 2 MiB user stack
///
/// 128 entries also covers the stock `/bin` (101 programs), so `find /`
/// lists every program; a directory bigger than the batch still reports
/// truncation explicitly.  The old 32-entry window silently hid entries.
const MAX_DIRENTS: usize = 128;

const EINVAL_: isize = -22;
const ENOENT_: isize = -2;
const ENOENT_STAT_: isize = -3;
const ENAMETOOLONG_: isize = -36;

fn err_text(code: isize) -> &'static [u8] {
    if code == ENOENT_ || code == ENOENT_STAT_ {
        return b"no such file or directory";
    }
    match code {
        ENAMETOOLONG_ => b"name too long",
        EINVAL_ => b"invalid argument",
        _ => b"input/output error",
    }
}

fn fail(msg: &[u8], path: &[u8], code: isize) {
    write_all(2, b"find: ");
    write_all(2, msg);
    write_all(2, path);
    if code != 0 {
        write_all(2, b": ");
        write_all(2, err_text(code));
    }
    write_all(2, b"\n");
}

fn basename(path: &[u8]) -> &[u8] {
    let mut end = path.len();
    while end > 1 && path[end - 1] == b'/' {
        end -= 1;
    }
    let p = &path[..end];
    match p.iter().rposition(|&b| b == b'/') {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

fn join(dir: &[u8], name: &[u8]) -> Option<([u8; PATH_BUF], usize)> {
    let mut out = [0u8; PATH_BUF];
    let mut n = dir.len();
    if n == 0 || n + 1 + name.len() >= PATH_BUF {
        return None;
    }
    out[..n].copy_from_slice(dir);
    if out[n - 1] != b'/' {
        out[n] = b'/';
        n += 1;
    }
    if n + name.len() >= PATH_BUF {
        return None;
    }
    out[n..n + name.len()].copy_from_slice(name);
    n += name.len();
    Some((out, n))
}

fn glob(pat: &[u8], name: &[u8]) -> bool {
    if pat.is_empty() {
        return name.is_empty();
    }
    match pat[0] {
        b'*' => {
            let mut i = 0usize;
            loop {
                if glob(&pat[1..], &name[i..]) {
                    return true;
                }
                if i >= name.len() {
                    return false;
                }
                i += 1;
            }
        }
        b'?' => !name.is_empty() && glob(&pat[1..], &name[1..]),
        c => !name.is_empty() && name[0] == c && glob(&pat[1..], &name[1..]),
    }
}

fn kind_of(path: &[u8], dirent_kind: u8) -> u8 {
    if dirent_kind == 1 {
        return b'd';
    }
    let mut target = [0u8; 128];
    if readlink(path, &mut target) >= 0 {
        b'l'
    } else {
        b'f'
    }
}

struct Walk {
    pattern: [u8; MAX_PATTERN],
    plen: usize,
    type_filter: u8, // 0 = any, otherwise 'f', 'd' or 'l'
    maxdepth: usize,
    entries: usize,
    over_limit: bool,
}

impl Walk {
    fn matches(&self, path: &[u8], kind: u8) -> bool {
        if self.type_filter != 0 && self.type_filter != kind {
            return false;
        }
        glob(&self.pattern[..self.plen], basename(path))
    }

    fn visit(&mut self, path: &[u8], depth: usize, dirent_kind: u8) -> bool {
        if self.entries >= MAX_ENTRIES {
            if !self.over_limit {
                fail(b"entry limit exceeded at ", path, 0);
                self.over_limit = true;
            }
            return false;
        }
        self.entries += 1;
        let kind = kind_of(path, dirent_kind);
        if self.matches(path, kind) {
            write_all(1, path);
            write_all(1, b"\n");
        }
        if kind != b'd' || depth >= self.maxdepth {
            return true;
        }
        // The kernel's readdir window is 4096, but one v2 `Dirent` is 272
        // bytes and `visit` recurses, so this stays bounded: 128 entries is
        // 34 KiB per frame and the walk is capped at depth 16, i.e. ~605 KiB
        // of the 2 MiB user stack (see MAX_DIRENTS).  A 32-entry window
        // silently hid most of a large directory.
        let mut ents = [Dirent::zeroed(); MAX_DIRENTS];
        let n = readdir(path, &mut ents);
        if n < 0 {
            fail(b"cannot read directory ", path, n);
            return false;
        }
        if n as usize >= MAX_DIRENTS {
            fail(b"directory listing truncated at ", path, 0);
            self.over_limit = true;
        }
        let count = (n as usize).min(MAX_DIRENTS);
        let mut ok = true;
        let mut i = 0usize;
        while i < count {
            let name = ents[i].name_bytes();
            if name.is_empty() || name == b"." || name == b".." {
                i += 1;
                continue;
            }
            let (child, clen) = match join(path, name) {
                Some(v) => v,
                None => {
                    fail(b"path too long under ", path, ENAMETOOLONG_);
                    ok = false;
                    i += 1;
                    continue;
                }
            };
            if !self.visit(&child[..clen], depth + 1, ents[i].kind) {
                ok = false;
                if self.over_limit {
                    break;
                }
            }
            i += 1;
        }
        ok
    }
}

fn usage() {
    println!("usage: find [PATH...] [-name GLOB] [-maxdepth N] [-type f|d|l]");
    println!("  GLOB supports * and ?; depth defaults to 8 and is capped at 16");
    println!("  visits at most 4096 entries and never follows symlinks");
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut paths: [&[u8]; MAX_PATHS] = [b""; MAX_PATHS];
    let mut npaths = 0usize;
    let mut pattern = [0u8; MAX_PATTERN];
    let mut plen = 1usize;
    pattern[0] = b'*';
    let mut type_filter = 0u8;
    let mut maxdepth = 8usize;
    let mut i = 1usize;
    while i < argc {
        let arg = unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
        if arg == b"-h" || arg == b"--help" {
            usage();
            return 0;
        } else if arg == b"-name" {
            i += 1;
            let p = unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
            if p.is_empty() || p.len() >= MAX_PATTERN {
                println!("find: -name needs a 1..63 byte pattern");
                return 2;
            }
            pattern[..p.len()].copy_from_slice(p);
            plen = p.len();
        } else if arg == b"-maxdepth" {
            i += 1;
            let v = unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
            let s = match core::str::from_utf8(v).ok().and_then(|s| s.parse::<usize>().ok()) {
                Some(v) => v,
                None => {
                    println!("find: -maxdepth needs a number");
                    return 2;
                }
            };
            if s > HARD_DEPTH {
                println!("find: -maxdepth is capped at 16");
                return 2;
            }
            maxdepth = s;
        } else if arg == b"-type" {
            i += 1;
            let v = unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
            if v.len() != 1 || (v[0] != b'f' && v[0] != b'd' && v[0] != b'l') {
                println!("find: -type must be f, d or l");
                return 2;
            }
            type_filter = v[0];
        } else if arg == b"-print" {
            // The default action already prints; accepted for compatibility.
        } else if arg.len() > 1 && arg[0] == b'-' {
            println!("find: unknown option");
            usage();
            return 2;
        } else {
            if npaths >= MAX_PATHS {
                println!("find: too many starting paths");
                return 2;
            }
            paths[npaths] = arg;
            npaths += 1;
        }
        i += 1;
    }
    if npaths == 0 {
        paths[0] = b".";
        npaths = 1;
    }

    let mut walk = Walk {
        pattern,
        plen,
        type_filter,
        maxdepth,
        entries: 0,
        over_limit: false,
    };
    let mut status = 0;
    for path in paths[..npaths].iter() {
        let path = *path;
        if path.is_empty() || path.len() >= PATH_BUF {
            fail(b"invalid path ", path, EINVAL_);
            status = 1;
            continue;
        }
        let mut st = FsStat { size: 0, kind: 0, _pad: 0 };
        if stat_ex(path, &mut st) < 0 {
            fail(b"", path, ENOENT_);
            status = 1;
            continue;
        }
        let mut target = [0u8; 128];
        let is_link = readlink(path, &mut target) >= 0;
        if !walk.visit(path, 0, if st.kind == 1 && !is_link { 1 } else { 0 }) {
            status = 1;
        }
    }
    status
}
