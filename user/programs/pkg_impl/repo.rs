// Repository client, installed database, transaction lock and resolver for
// the native package manager.  This module is part of `user/programs/pkg.rs`
// (the build script only auto-discovers top-level programs) and uses the
// parent's bounded syscall helpers, path builder and package records.
//
// Boundaries, stated once:
//   * the index is a local directory, no HTTPS client;
//   * index/sidecar signatures are not verified (there is no trust root);
//   * a package is a v1 FERRPKG1 payload; the index only adds metadata;
//   * the guest verifies the package file SHA-256/size from the index before
//     it creates the install transaction;
//   * `installed.db` is the installed-package database (name/version/files and
//     relations), written temp+rename; per-package manifests remain for
//     compatibility and for `pkg check`.

use super::*;
use core::cmp::Ordering;

pub const MAX_REPOS: usize = 8;
/// Repository index bound, matching `docs/PACKAGING.md` limit 15.  A single
/// GNOME v2 package already contributes ~1 MiB of per-file SHA-256 records
/// (measured: 3,410 files, 1,029,547 bytes of the 1,095,224-byte repository
/// index), so the original 1 MiB value rejected a repository that also held
/// the SDDM/GDM greeter packages ("repository index size out of bounds").
/// This is still a fixed, checked ceiling; it grows no dynamic allocation.
const MAX_INDEX_BYTES: usize = 4 * 1024 * 1024;
const MAX_DB_BYTES: usize = 2 * 1024 * 1024;
const MAX_DB_PACKAGES: usize = 128;
const MAX_PLAN: usize = 24;
const LOCK_STALE_MS: u64 = 10 * 60 * 1000;
// The native VFS errno space uses the Linux values for open/unlink/rename
// errors (-2 ENOENT, -17 EEXIST), while `SYS_STAT` and the native table use
// -3/-9.  Accept both where the syscall can return either.
const VFS_ENOENT: isize = -2;
const VFS_EEXIST: isize = -17;

// ---------------------------------------------------------------------------
// SHA-256 (FIPS 180-4), streaming and allocation-free
// ---------------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
    0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
    0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
    0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
    0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
    0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
    0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
    0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
    0xc67178f2,
];

struct Sha256 {
    h: [u32; 8],
    buf: [u8; 64],
    used: usize,
    total: u64,
}

impl Sha256 {
    fn new() -> Self {
        Sha256 {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c,
                0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0; 64],
            used: 0,
            total: 0,
        }
    }

    fn block(&mut self, block: &[u8]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut a = self.h[0];
        let mut b = self.h[1];
        let mut c = self.h[2];
        let mut d = self.h[3];
        let mut e = self.h[4];
        let mut f = self.h[5];
        let mut g = self.h[6];
        let mut h = self.h[7];
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
        self.h[4] = self.h[4].wrapping_add(e);
        self.h[5] = self.h[5].wrapping_add(f);
        self.h[6] = self.h[6].wrapping_add(g);
        self.h[7] = self.h[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        while !data.is_empty() {
            let n = core::cmp::min(64 - self.used, data.len());
            self.buf[self.used..self.used + n].copy_from_slice(&data[..n]);
            self.used += n;
            data = &data[n..];
            if self.used == 64 {
                let block = self.buf;
                self.block(&block);
                self.used = 0;
            }
        }
    }

    fn finish(mut self) -> [u8; 32] {
        let bits = self.total.wrapping_mul(8);
        let mut pad = [0u8; 72];
        pad[0] = 0x80;
        let pad_len = if self.used < 56 { 56 - self.used } else { 120 - self.used };
        self.update(&pad[..pad_len]);
        self.update(&bits.to_be_bytes());
        let mut out = [0u8; 32];
        for i in 0..8 {
            out[i * 4..i * 4 + 4].copy_from_slice(&self.h[i].to_be_bytes());
        }
        out
    }
}

/// Hash one package file and return its byte size.  The caller compares the
/// digest and size with the index before any install transaction exists.
pub fn sha256_file(path: &[u8], out: &mut [u8; 32]) -> Result<u64, &'static str> {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return Err("cannot open package file");
    }
    let fd = fd as usize;
    let mut st = FsStat {
        size: 0,
        kind: 2,
        _pad: 0,
    };
    if fstat(fd, &mut st) < 0 || st.kind != 0 || st.size > MAX_PACKAGE_FILE {
        close(fd);
        return Err("package file size out of bounds");
    }
    let mut h = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let r = read(fd, &mut buf);
        if r == EINTR {
            continue;
        }
        if r < 0 {
            close(fd);
            return Err("cannot read package file");
        }
        if r == 0 {
            break;
        }
        h.update(&buf[..r as usize]);
    }
    close(fd);
    *out = h.finish();
    Ok(st.size)
}

// ---------------------------------------------------------------------------
// bounded memory mapping for index/database text
// ---------------------------------------------------------------------------

struct Map {
    p: *mut u8,
    len: usize,
}

impl Map {
    fn new(len: usize) -> Result<Self, &'static str> {
        let r = mmap(len, PROT_READ | PROT_WRITE);
        if r < 0 {
            return Err("out of memory for package metadata");
        }
        Ok(Map {
            p: r as usize as *mut u8,
            len,
        })
    }

    fn slice(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.p, self.len) }
    }

    fn slice_mut(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.p, self.len) }
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        munmap(self.p as usize, self.len);
    }
}

// ---------------------------------------------------------------------------
// small text helpers
// ---------------------------------------------------------------------------

fn split_n<'a>(line: &'a [u8], out: &mut [&'a [u8]; 10]) -> usize {
    let mut n = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i <= line.len() {
        if i == line.len() || line[i] == b' ' {
            if n < out.len() {
                out[n] = &line[start..i];
                n += 1;
            }
            start = i + 1;
        }
        i += 1;
    }
    n
}

fn next_line<'a>(data: &'a [u8], off: &mut usize) -> Option<&'a [u8]> {
    if *off >= data.len() {
        return None;
    }
    let start = *off;
    while *off < data.len() && data[*off] != b'\n' {
        *off += 1;
    }
    let mut line = &data[start..*off];
    if *off < data.len() {
        *off += 1;
    }
    if line.ends_with(b"\r") {
        line = &line[..line.len() - 1];
    }
    Some(line)
}

fn hex_digit(v: u8) -> u8 {
    if v < 10 {
        b'0' + v
    } else {
        b'a' + (v - 10)
    }
}

fn parse_hex_digest(b: &[u8], out: &mut [u8; 32]) -> bool {
    if b.len() != 64 {
        return false;
    }
    for i in 0..32 {
        let hi = match b[i * 2] {
            c @ b'0'..=b'9' => c - b'0',
            c @ b'a'..=b'f' => c - b'a' + 10,
            c @ b'A'..=b'F' => c - b'A' + 10,
            _ => return false,
        };
        let lo = match b[i * 2 + 1] {
            c @ b'0'..=b'9' => c - b'0',
            c @ b'a'..=b'f' => c - b'a' + 10,
            c @ b'A'..=b'F' => c - b'A' + 10,
            _ => return false,
        };
        out[i] = (hi << 4) | lo;
    }
    true
}

fn sha_equal(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut d = 0u8;
    for i in 0..32 {
        d |= a[i] ^ b[i];
    }
    d == 0
}

fn rel_satisfied(version: &[u8], rel: &Rel) -> bool {
    if rel.op == REL_ANY {
        return true;
    }
    let ord = version_cmp(version, rel.version_bytes());
    match rel.op {
        REL_GE => ord != Ordering::Less,
        REL_GT => ord == Ordering::Greater,
        REL_EQ => ord == Ordering::Equal,
        REL_LT => ord == Ordering::Less,
        REL_LE => ord != Ordering::Greater,
        _ => false,
    }
}

pub fn print_rel(rel: &Rel) {
    write_all(1, rel.name_bytes());
    if rel.op != REL_ANY {
        write_all(1, b" ");
        write_all(1, rel_op_bytes(rel.op));
        write_all(1, b" ");
        write_all(1, rel.version_bytes());
    }
}

// ---------------------------------------------------------------------------
// repository list (`var/lib/pkg/repos.db`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct Repo {
    name: [u8; MAX_NAME],
    name_len: usize,
    dir: [u8; MAX_PATH],
    dir_len: usize,
}

pub const REPO_EMPTY: Repo = Repo {
    name: [0; MAX_NAME],
    name_len: 0,
    dir: [0; MAX_PATH],
    dir_len: 0,
};

impl Repo {
    pub fn name_bytes(&self) -> &[u8] {
        &self.name[..self.name_len]
    }
    pub fn dir_bytes(&self) -> &[u8] {
        &self.dir[..self.dir_len]
    }
}

fn repos_path(root: &Path, out: &mut Path) -> bool {
    let mut db = Path::new();
    db_dir(root, &mut db) && join_path(&db, b"repos.db", out)
}

fn db_file_path(root: &Path, name: &[u8], out: &mut Path) -> bool {
    let mut db = Path::new();
    db_dir(root, &mut db) && join_path(&db, name, out)
}

fn ensure_db_dir(root: &Path) -> Result<(), &'static str> {
    let mut db = Path::new();
    if !db_dir(root, &mut db) {
        return Err("package database path too long");
    }
    mkdir_p(&db)
}

fn read_text_file(path: &[u8], out: &mut [u8]) -> Result<usize, &'static str> {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        if fd == ENOENT || fd == VFS_ENOENT {
            return Ok(0);
        }
        return Err("cannot open package metadata file");
    }
    let fd = fd as usize;
    let mut st = FsStat {
        size: 0,
        kind: 2,
        _pad: 0,
    };
    if fstat(fd, &mut st) < 0 || st.kind != 0 || st.size as usize > out.len() {
        close(fd);
        return Err("package metadata file is too large");
    }
    if !read_full(fd, &mut out[..st.size as usize]) {
        close(fd);
        return Err("cannot read package metadata file");
    }
    close(fd);
    Ok(st.size as usize)
}

pub fn repo_load(root: &Path, out: &mut [Repo; MAX_REPOS]) -> Result<usize, &'static str> {
    let mut p = Path::new();
    if !repos_path(root, &mut p) {
        return Err("repository database path too long");
    }
    let mut data = [0u8; 8192];
    let n = read_text_file(p.as_bytes(), &mut data)?;
    if n == 0 {
        return Ok(0);
    }
    let data = &data[..n];
    let mut off = 0usize;
    let first = next_line(data, &mut off).ok_or("empty repository database")?;
    if first != b"FPREPO 1" {
        return Err("bad repository database magic");
    }
    let mut count = 0usize;
    while let Some(line) = next_line(data, &mut off) {
        if line.is_empty() {
            continue;
        }
        let mut f = [&[][..]; 10];
        let nf = split_n(line, &mut f);
        if nf != 3 || f[0] != b"repo" || !valid_pkg_name(f[1]) || !valid_root_path(f[2]) {
            return Err("bad repository database entry");
        }
        if count >= MAX_REPOS {
            return Err("too many repositories");
        }
        for i in 0..count {
            if out[i].name_bytes() == f[1] {
                return Err("duplicate repository name");
            }
        }
        let mut r = REPO_EMPTY;
        r.name_len = copy_into(&mut r.name, f[1]);
        r.dir_len = copy_into(&mut r.dir, f[2]);
        out[count] = r;
        count += 1;
    }
    Ok(count)
}

fn repo_store(root: &Path, repos: &[Repo; MAX_REPOS], count: usize) -> Result<(), &'static str> {
    ensure_db_dir(root)?;
    let mut p = Path::new();
    if !repos_path(root, &mut p) {
        return Err("repository database path too long");
    }
    let mut tmp = Path::new();
    if !db_file_path(root, b"repos.db.tmp", &mut tmp) {
        return Err("repository database path too long");
    }
    let mut data = [0u8; 8192];
    let mut b = SliceBuf::new(&mut data);
    b.push(b"FPREPO 1\n");
    for i in 0..count {
        b.push(b"repo ");
        b.push(repos[i].name_bytes());
        b.byte(b' ');
        b.push(repos[i].dir_bytes());
        b.byte(b'\n');
    }
    if b.full {
        return Err("repository database exceeds size limit");
    }
    write_buf_file(tmp.as_bytes(), b.data())?;
    if rename(tmp.as_bytes(), p.as_bytes()) < 0 {
        unlink(tmp.as_bytes());
        return Err("cannot commit repository database");
    }
    Ok(())
}

pub fn repo_add(root: &Path, name: &[u8], dir: &[u8]) -> Result<bool, &'static str> {
    let mut repos = [REPO_EMPTY; MAX_REPOS];
    let mut count = repo_load(root, &mut repos)?;
    let mut updated = false;
    for i in 0..count {
        if repos[i].name_bytes() == name {
            repos[i].dir_len = copy_into(&mut repos[i].dir, dir);
            updated = true;
            break;
        }
    }
    if !updated {
        if count >= MAX_REPOS {
            return Err("repository limit reached (8)");
        }
        let mut r = REPO_EMPTY;
        r.name_len = copy_into(&mut r.name, name);
        r.dir_len = copy_into(&mut r.dir, dir);
        repos[count] = r;
        count += 1;
    }
    repo_store(root, &repos, count)?;
    Ok(updated)
}

pub fn repo_remove(root: &Path, name: &[u8]) -> Result<(), &'static str> {
    let mut repos = [REPO_EMPTY; MAX_REPOS];
    let count = repo_load(root, &mut repos)?;
    let mut out = [REPO_EMPTY; MAX_REPOS];
    let mut n = 0usize;
    let mut found = false;
    for i in 0..count {
        if repos[i].name_bytes() == name {
            found = true;
        } else {
            out[n] = repos[i];
            n += 1;
        }
    }
    if !found {
        return Err("repository not found");
    }
    repo_store(root, &out, n)
}

// ---------------------------------------------------------------------------
// transaction lock (`var/lib/pkg/.lock`, O_CREAT|O_EXCL + stale check)
// ---------------------------------------------------------------------------

pub struct LockGuard {
    path: Path,
    held: bool,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        if self.held {
            unlink(self.path.as_bytes());
        }
    }
}

fn lock_path(root: &Path, out: &mut Path) -> bool {
    db_file_path(root, b".lock", out)
}

fn owner_alive(pid: u64) -> bool {
    if pid == 0 || pid > u32::MAX as u64 {
        return false;
    }
    let mut ps = [PsEntry::zeroed(); 128];
    let n = ps_entries(&mut ps);
    if n <= 0 {
        // Without a task list, fall back to the uptime staleness test.
        return true;
    }
    for e in &ps[..(n as usize).min(ps.len())] {
        if e.pid as u64 == pid {
            return true;
        }
    }
    false
}

fn ps_entries(out: &mut [PsEntry]) -> isize {
    ps(out)
}

fn parse_lock_owner(data: &[u8]) -> Option<(u64, u64)> {
    let mut off = 0usize;
    let line = next_line(data, &mut off)?;
    let mut f = [&[][..]; 10];
    let n = split_n(line, &mut f);
    if n < 4 || f[0] != b"pid" || f[2] != b"uptime" {
        return None;
    }
    let pid = parse_dec(f[1])?;
    let uptime = parse_dec(f[3])?;
    Some((pid, uptime))
}

/// Acquire the package-manager lock.  A stale owner is one whose PID is gone
/// or whose recorded uptime is older than ten minutes; a malformed lock is
/// stale.  The lock file itself is created with O_EXCL, so two live installers
/// cannot both enter the transaction.
pub fn lock_acquire(root: &Path) -> Result<LockGuard, i32> {
    if ensure_db_dir(root).is_err() {
        eprintln!("pkg: cannot create package database directory");
        return Err(EXIT_DB);
    }
    let mut p = Path::new();
    if !lock_path(root, &mut p) {
        eprintln!("pkg: lock path too long");
        return Err(EXIT_DB);
    }
    let mut tries = 0;
    loop {
        let fd = open(p.as_bytes(), O_WRONLY | O_CREAT | O_EXCL);
        if fd >= 0 {
            let fd = fd as usize;
            let mut line = [0u8; 96];
            let mut b = SliceBuf::new(&mut line);
            b.push(b"pid ");
            b.dec(getpid().max(0) as u64);
            b.push(b" uptime ");
            b.dec(uptime());
            b.byte(b'\n');
            let ok = write_full(fd, b.data());
            let closed = close(fd);
            if !ok || closed < 0 {
                unlink(p.as_bytes());
                eprintln!("pkg: cannot write lock file");
                return Err(EXIT_DB);
            }
            return Ok(LockGuard { path: p, held: true });
        }
        if fd != EEXIST && fd != VFS_EEXIST {
            eprintln!("pkg: cannot create lock file");
            return Err(EXIT_DB);
        }
        let mut data = [0u8; 128];
        let n = match read_text_file(p.as_bytes(), &mut data) {
            Ok(n) => n,
            Err(_) => 0,
        };
        let now = uptime();
        let stale = match parse_lock_owner(&data[..n]) {
            Some((pid, owner_uptime)) => {
                now < owner_uptime
                    || now.saturating_sub(owner_uptime) > LOCK_STALE_MS
                    || !owner_alive(pid)
            }
            None => true,
        };
        if stale {
            unlink(p.as_bytes());
            tries += 1;
            if tries >= 3 {
                eprintln!("pkg: cannot clear stale lock");
                return Err(EXIT_DB);
            }
            continue;
        }
        let (pid, _) = parse_lock_owner(&data[..n]).unwrap_or((0, 0));
        eprintln!(
            "pkg: package database is locked by pid {} (remove {} if stale)",
            Dec(pid as i64),
            as_str(p.as_bytes())
        );
        return Err(EXIT_DB);
    }
}

// ---------------------------------------------------------------------------
// installed database (`var/lib/pkg/installed.db`)
// ---------------------------------------------------------------------------

fn installed_db_path(root: &Path, out: &mut Path) -> bool {
    db_file_path(root, b"installed.db", out)
}

#[derive(Clone, Copy)]
struct DbPkg {
    name: [u8; MAX_NAME],
    name_len: usize,
    version: [u8; MAX_VERSION],
    version_len: usize,
    files: usize,
    dirs: usize,
    deps: usize,
    provides: usize,
    conflicts: usize,
    replaces: usize,
    start: usize,
    end: usize,
}

const DB_PKG_EMPTY: DbPkg = DbPkg {
    name: [0; MAX_NAME],
    name_len: 0,
    version: [0; MAX_VERSION],
    version_len: 0,
    files: 0,
    dirs: 0,
    deps: 0,
    provides: 0,
    conflicts: 0,
    replaces: 0,
    start: 0,
    end: 0,
};

impl DbPkg {
    fn name_bytes(&self) -> &[u8] {
        &self.name[..self.name_len]
    }
    fn version_bytes(&self) -> &[u8] {
        &self.version[..self.version_len]
    }
}

fn parse_db_rel(line: &[u8], prefix: &[u8]) -> Result<(), &'static str> {
    if !bstarts(line, prefix) {
        return Err("bad installed database relation line");
    }
    let rest = &line[prefix.len()..];
    let mut f = [&[][..]; 10];
    let n = split_n(rest, &mut f);
    if n != 1 && n != 3 {
        return Err("bad installed database relation");
    }
    if !valid_pkg_name(f[0]) {
        return Err("bad installed database relation name");
    }
    if n == 3 {
        if parse_rel_op(f[1]).is_none() || !valid_version(f[2]) {
            return Err("bad installed database relation constraint");
        }
    }
    Ok(())
}

fn parse_db_file(line: &[u8]) -> Result<(), &'static str> {
    if !bstarts(line, b"file ") {
        return Err("bad installed database file line");
    }
    let mut f = [&[][..]; 10];
    let n = split_n(&line[5..], &mut f);
    if n != 4 {
        return Err("bad installed database file record");
    }
    let mode = parse_oct(f[0]).ok_or("bad installed database mode")?;
    if mode > 0o777 {
        return Err("bad installed database mode");
    }
    if parse_dec(f[1]).ok_or("bad installed database size")? > MAX_ENTRY_SIZE {
        return Err("installed database entry too large");
    }
    if parse_hex8(f[2]).is_none() {
        return Err("bad installed database crc");
    }
    if !valid_rel_path(f[3]) || reserved_rel_path(f[3]) {
        return Err("bad installed database path");
    }
    Ok(())
}

fn db_scan<F>(data: &[u8], f: &mut F) -> Result<usize, &'static str>
where
    F: FnMut(&DbPkg) -> Result<(), &'static str>,
{
    if data.is_empty() {
        return Err("empty installed database");
    }
    let mut off = 0usize;
    let first = next_line(data, &mut off).ok_or("empty installed database")?;
    if first != b"FPDB 1" {
        return Err("bad installed database magic");
    }
    let count_line = next_line(data, &mut off).ok_or("truncated installed database")?;
    let mut cf = [&[][..]; 10];
    if split_n(count_line, &mut cf) != 2 || cf[0] != b"packages" {
        return Err("bad installed database header");
    }
    let declared = parse_dec(cf[1]).ok_or("bad installed database count")? as usize;
    if declared > MAX_DB_PACKAGES {
        return Err("installed database exceeds package limit");
    }
    let mut seen = 0usize;
    while off < data.len() {
        let start = off;
        let header = next_line(data, &mut off).ok_or("truncated installed database")?;
        if header.is_empty() {
            continue;
        }
        let mut fields = [&[][..]; 10];
        let nf = split_n(header, &mut fields);
        if nf != 9 || fields[0] != b"package" {
            return Err("bad installed database package header");
        }
        if !valid_pkg_name(fields[1]) || !valid_version(fields[2]) {
            return Err("bad installed database identity");
        }
        let files = parse_dec(fields[3]).ok_or("bad installed database file count")? as usize;
        let dirs = parse_dec(fields[4]).ok_or("bad installed database dir count")? as usize;
        let deps = parse_dec(fields[5]).ok_or("bad installed database dep count")? as usize;
        let provides = parse_dec(fields[6]).ok_or("bad installed database provide count")? as usize;
        let conflicts = parse_dec(fields[7]).ok_or("bad installed database conflict count")? as usize;
        let replaces = parse_dec(fields[8]).ok_or("bad installed database replace count")? as usize;
        if files > MAX_ENTRIES || dirs > MAX_DIRS || deps > MAX_RELS
            || provides > MAX_RELS || conflicts > MAX_RELS || replaces > MAX_RELS
        {
            return Err("installed database record exceeds a format limit");
        }
        for _ in 0..deps {
            let l = next_line(data, &mut off).ok_or("truncated installed database")?;
            parse_db_rel(l, b"dep ")?;
        }
        for _ in 0..provides {
            let l = next_line(data, &mut off).ok_or("truncated installed database")?;
            parse_db_rel(l, b"provide ")?;
        }
        for _ in 0..conflicts {
            let l = next_line(data, &mut off).ok_or("truncated installed database")?;
            parse_db_rel(l, b"conflict ")?;
        }
        for _ in 0..replaces {
            let l = next_line(data, &mut off).ok_or("truncated installed database")?;
            parse_db_rel(l, b"replace ")?;
        }
        for _ in 0..files {
            let l = next_line(data, &mut off).ok_or("truncated installed database")?;
            parse_db_file(l)?;
        }
        for _ in 0..dirs {
            let l = next_line(data, &mut off).ok_or("truncated installed database")?;
            if !bstarts(l, b"dir ") {
                return Err("bad installed database dir line");
            }
            let path = &l[4..];
            if !valid_rel_path(path) || reserved_rel_path(path) {
                return Err("bad installed database dir path");
            }
        }
        let mut dp = DB_PKG_EMPTY;
        dp.name_len = copy_into(&mut dp.name, fields[1]);
        dp.version_len = copy_into(&mut dp.version, fields[2]);
        dp.files = files;
        dp.dirs = dirs;
        dp.deps = deps;
        dp.provides = provides;
        dp.conflicts = conflicts;
        dp.replaces = replaces;
        dp.start = start;
        dp.end = off;
        f(&dp)?;
        seen += 1;
    }
    if seen != declared {
        return Err("installed database package count mismatch");
    }
    // Duplicate package names are a database inconsistency.
    let mut i = 0usize;
    while i < seen {
        let a = db_find_raw(data, i)?;
        let mut j = i + 1;
        while j < seen {
            let b = db_find_raw(data, j)?;
            if a.name_bytes() == b.name_bytes() {
                return Err("duplicate installed database package");
            }
            j += 1;
        }
        i += 1;
    }
    Ok(seen)
}

fn db_find_raw(data: &[u8], want: usize) -> Result<DbPkg, &'static str> {
    let mut off = 0usize;
    let _ = next_line(data, &mut off).ok_or("empty installed database")?;
    let _ = next_line(data, &mut off).ok_or("truncated installed database")?;
    let mut index = 0usize;
    while off < data.len() {
        let start = off;
        let header = next_line(data, &mut off).ok_or("truncated installed database")?;
        if header.is_empty() {
            continue;
        }
        let mut f = [&[][..]; 10];
        if split_n(header, &mut f) != 9 || f[0] != b"package" {
            return Err("bad installed database package header");
        }
        let files = parse_dec(f[3]).ok_or("bad installed database")? as usize;
        let dirs = parse_dec(f[4]).ok_or("bad installed database")? as usize;
        let deps = parse_dec(f[5]).ok_or("bad installed database")? as usize;
        let provides = parse_dec(f[6]).ok_or("bad installed database")? as usize;
        let conflicts = parse_dec(f[7]).ok_or("bad installed database")? as usize;
        let replaces = parse_dec(f[8]).ok_or("bad installed database")? as usize;
        for _ in 0..(deps + provides + conflicts + replaces + files + dirs) {
            if next_line(data, &mut off).is_none() {
                return Err("truncated installed database");
            }
        }
        if index == want {
            let mut dp = DB_PKG_EMPTY;
            dp.name_len = copy_into(&mut dp.name, f[1]);
            dp.version_len = copy_into(&mut dp.version, f[2]);
            dp.files = files;
            dp.dirs = dirs;
            dp.deps = deps;
            dp.provides = provides;
            dp.conflicts = conflicts;
            dp.replaces = replaces;
            dp.start = start;
            dp.end = off;
            return Ok(dp);
        }
        index += 1;
    }
    Err("installed database record not found")
}

fn db_find(data: &[u8], name: &[u8]) -> Result<Option<DbPkg>, &'static str> {
    if data.is_empty() {
        return Ok(None);
    }
    let mut found: Option<DbPkg> = None;
    db_scan(data, &mut |p| {
        if p.name_bytes() == name && found.is_none() {
            found = Some(*p);
        }
        Ok(())
    })?;
    Ok(found)
}

fn db_read(root: &Path, map: &mut Map) -> Result<usize, &'static str> {
    let mut p = Path::new();
    if !installed_db_path(root, &mut p) {
        return Err("installed database path too long");
    }
    let fd = open(p.as_bytes(), O_RDONLY);
    if fd < 0 {
        if fd == ENOENT || fd == VFS_ENOENT {
            return Ok(0);
        }
        return Err("cannot open installed database");
    }
    let fd = fd as usize;
    let mut st = FsStat {
        size: 0,
        kind: 2,
        _pad: 0,
    };
    if fstat(fd, &mut st) < 0 || st.kind != 0 || st.size == 0 || st.size as usize > MAX_DB_BYTES {
        close(fd);
        return Err("installed database size out of bounds");
    }
    if !read_full(fd, &mut map.slice_mut()[..st.size as usize]) {
        close(fd);
        return Err("cannot read installed database");
    }
    close(fd);
    let n = st.size as usize;
    db_scan(&map.slice()[..n], &mut |_| Ok(()))?;
    Ok(n)
}

struct SliceBuf<'a> {
    d: &'a mut [u8],
    n: usize,
    full: bool,
}

impl<'a> SliceBuf<'a> {
    fn new(d: &'a mut [u8]) -> Self {
        SliceBuf { d, n: 0, full: false }
    }
    fn push(&mut self, b: &[u8]) {
        if self.full || self.n + b.len() > self.d.len() {
            self.full = true;
            return;
        }
        self.d[self.n..self.n + b.len()].copy_from_slice(b);
        self.n += b.len();
    }
    fn byte(&mut self, b: u8) {
        if self.full || self.n >= self.d.len() {
            self.full = true;
            return;
        }
        self.d[self.n] = b;
        self.n += 1;
    }
    fn dec(&mut self, mut v: u64) {
        let mut tmp = [0u8; 20];
        let mut i = tmp.len();
        if v == 0 {
            i -= 1;
            tmp[i] = b'0';
        }
        while v != 0 {
            i -= 1;
            tmp[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        self.push(&tmp[i..]);
    }
    fn oct(&mut self, mut v: u32) {
        let mut tmp = [0u8; 12];
        let mut i = tmp.len();
        if v == 0 {
            i -= 1;
            tmp[i] = b'0';
        }
        while v != 0 {
            i -= 1;
            tmp[i] = b'0' + (v % 8) as u8;
            v /= 8;
        }
        self.push(&tmp[i..]);
    }
    fn hex8(&mut self, v: u32) {
        let mut tmp = [0u8; 8];
        let mut x = v;
        let mut i = 8;
        while i > 0 {
            i -= 1;
            tmp[i] = hex_digit((x & 0xf) as u8);
            x >>= 4;
        }
        self.push(&tmp);
    }
    fn data(&self) -> &[u8] {
        &self.d[..self.n]
    }
}

fn write_db_rel(b: &mut SliceBuf, prefix: &[u8], rel: &Rel) {
    b.push(prefix);
    b.push(rel.name_bytes());
    if rel.op != REL_ANY {
        b.byte(b' ');
        b.push(rel_op_bytes(rel.op));
        b.byte(b' ');
        b.push(rel.version_bytes());
    }
    b.byte(b'\n');
}

fn write_db_pkg(b: &mut SliceBuf, pkg: &Pkg) {
    b.push(b"package ");
    b.push(pkg.name_bytes());
    b.byte(b' ');
    b.push(pkg.version_bytes());
    b.byte(b' ');
    b.dec(pkg.entry_count as u64);
    b.byte(b' ');
    b.dec(pkg.dir_count as u64);
    b.byte(b' ');
    b.dec(pkg.dep_count as u64);
    b.byte(b' ');
    b.dec(pkg.provide_count as u64);
    b.byte(b' ');
    b.dec(pkg.conflict_count as u64);
    b.byte(b' ');
    b.dec(pkg.replace_count as u64);
    b.byte(b'\n');
    for i in 0..pkg.dep_count {
        write_db_rel(b, b"dep ", &pkg.deps[i]);
    }
    for i in 0..pkg.provide_count {
        write_db_rel(b, b"provide ", &pkg.provides[i]);
    }
    for i in 0..pkg.conflict_count {
        write_db_rel(b, b"conflict ", &pkg.conflicts[i]);
    }
    for i in 0..pkg.replace_count {
        write_db_rel(b, b"replace ", &pkg.replaces[i]);
    }
    for i in 0..pkg.entry_count {
        let e = &pkg.entries[i];
        b.push(b"file ");
        b.oct(e.mode);
        b.byte(b' ');
        b.dec(e.size);
        b.byte(b' ');
        b.hex8(e.crc);
        b.byte(b' ');
        b.push(pkg.entry_path(i));
        b.byte(b'\n');
    }
    for i in 0..pkg.dir_count {
        b.push(b"dir ");
        b.push(pkg.dir_path(i));
        b.byte(b'\n');
    }
}

fn db_commit(root: &Path, data: &[u8]) -> Result<(), &'static str> {
    ensure_db_dir(root)?;
    let mut p = Path::new();
    if !installed_db_path(root, &mut p) {
        return Err("installed database path too long");
    }
    let mut tmp = Path::new();
    if !db_file_path(root, b"installed.db.tmp", &mut tmp) {
        return Err("installed database path too long");
    }
    write_buf_file(tmp.as_bytes(), data)?;
    if rename(tmp.as_bytes(), p.as_bytes()) < 0 {
        unlink(tmp.as_bytes());
        return Err("cannot commit installed database");
    }
    Ok(())
}

fn db_copy_blocks(
    b: &mut SliceBuf,
    data: &[u8],
    skip: Option<&[u8]>,
    new_pkg: Option<&Pkg>,
) -> Result<usize, &'static str> {
    let mut count = 0usize;
    let mut off = 0usize;
    let _ = next_line(data, &mut off).ok_or("empty installed database")?;
    let _ = next_line(data, &mut off).ok_or("truncated installed database")?;
    let mut block_start = off;
    let mut block_name: [u8; MAX_NAME] = [0; MAX_NAME];
    let mut block_name_len = 0usize;
    while off < data.len() {
        let start = off;
        let line = next_line(data, &mut off).ok_or("truncated installed database")?;
        if line.is_empty() {
            continue;
        }
        if bstarts(line, b"package ") {
            if block_start < start {
                let keep = skip.map(|s| s != &block_name[..block_name_len]).unwrap_or(true);
                if keep {
                    b.push(&data[block_start..start]);
                    count += 1;
                }
            }
            let mut f = [&[][..]; 10];
            if split_n(line, &mut f) != 9 || !valid_pkg_name(f[1]) {
                return Err("bad installed database package header");
            }
            block_name_len = copy_into(&mut block_name, f[1]);
            block_start = start;
        }
    }
    if block_start < data.len() {
        let keep = skip.map(|s| s != &block_name[..block_name_len]).unwrap_or(true);
        if keep {
            b.push(&data[block_start..data.len()]);
            count += 1;
        }
    }
    if let Some(pkg) = new_pkg {
        write_db_pkg(b, pkg);
        count += 1;
    }
    Ok(count)
}

fn db_write_with(root: &Path, skip: Option<&[u8]>, new_pkg: Option<&Pkg>) -> Result<(), &'static str> {
    let mut old = Map::new(MAX_DB_BYTES)?;
    let old_len = db_read(root, &mut old)?;
    let mut new = Map::new(MAX_DB_BYTES)?;
    {
        let mut b = SliceBuf::new(new.slice_mut());
        b.push(b"FPDB 1\npackages ");
        // Reserve the count by writing a placeholder, then patch it after the
        // blocks are copied.  The header is at a fixed small offset.
        let count_pos = b.n;
        b.push(b"000\n");
        let count = if old_len > 0 {
            db_copy_blocks(&mut b, &old.slice()[..old_len], skip, new_pkg)?
        } else {
            let mut count = 0usize;
            if let Some(pkg) = new_pkg {
                write_db_pkg(&mut b, pkg);
                count += 1;
            }
            count
        };
        if b.full {
            return Err("installed database exceeds size limit");
        }
        if count > MAX_DB_PACKAGES {
            return Err("installed database exceeds package limit");
        }
        // Patch the decimal count in place.  It is at most three digits for
        // MAX_DB_PACKAGES = 128, and the placeholder is exactly three bytes.
        let mut digits = [b'0'; 3];
        let mut v = count;
        let mut i = 3;
        while i > 0 {
            i -= 1;
            digits[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        if v != 0 {
            return Err("too many installed packages");
        }
        b.d[count_pos..count_pos + 3].copy_from_slice(&digits);
        db_commit(root, b.data())?;
    }
    Ok(())
}

pub fn db_ensure(root: &Path) -> Result<(), &'static str> {
    let mut map = Map::new(MAX_DB_BYTES)?;
    match db_read(root, &mut map) {
        Ok(_) => Ok(()),
        Err(e) => {
            let names = list_manifests(root)?;
            if names.count == 0 {
                // No manifests are the package truth, so an unreadable
                // database has nothing to preserve.  Drop it and let the
                // next successful transaction recreate it.
                let mut p = Path::new();
                if installed_db_path(root, &mut p) {
                    unlink(p.as_bytes());
                    return Ok(());
                }
                return Err(e);
            }
            db_rebuild(root)
        }
    }
}

pub fn db_rebuild(root: &Path) -> Result<(), &'static str> {
    let names = list_manifests(root)?;
    if names.truncated {
        return Err("manifest database exceeds the readdir window");
    }
    let mut new = Map::new(MAX_DB_BYTES)?;
    {
        let mut b = SliceBuf::new(new.slice_mut());
        b.push(b"FPDB 1\npackages ");
        let count_pos = b.n;
        b.push(b"000\n");
        let mut count = 0usize;
        for i in 0..names.count {
            let _m = ArenaMark::new();
            let pkg = new_pkg();
            read_manifest_by_name(root, names.name(i), pkg)?;
            if pkg.name_bytes() != names.name(i) {
                return Err("installed manifest name mismatch");
            }
            write_db_pkg(&mut b, &pkg);
            count += 1;
        }
        if b.full || count > MAX_DB_PACKAGES {
            return Err("installed database exceeds size limit");
        }
        let mut digits = [b'0'; 3];
        let mut v = count;
        let mut i = 3;
        while i > 0 {
            i -= 1;
            digits[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        b.d[count_pos..count_pos + 3].copy_from_slice(&digits);
        db_commit(root, b.data())?;
    }
    Ok(())
}

pub fn db_update_install(root: &Path, pkg: &Pkg) -> Result<(), &'static str> {
    db_write_with(root, Some(pkg.name_bytes()), Some(pkg))
}

pub fn db_update_remove(root: &Path, name: &[u8]) -> Result<(), &'static str> {
    db_write_with(root, Some(name), None)
}

pub fn db_list(root: &Path) -> Result<(usize, usize), &'static str> {
    let mut map = Map::new(MAX_DB_BYTES)?;
    let n = db_read(root, &mut map)?;
    if n == 0 {
        return Ok((0, 0));
    }
    let data = &map.slice()[..n];
    let mut count = 0usize;
    let mut files = 0usize;
    db_scan(data, &mut |p| {
        println!(
            "{} {} files={} deps={}",
            as_str(p.name_bytes()),
            as_str(p.version_bytes()),
            Dec(p.files as i64),
            Dec(p.deps as i64)
        );
        count += 1;
        files += p.files;
        Ok(())
    })?;
    Ok((count, files))
}

pub fn db_pkg(root: &Path, name: &[u8], pkg: &mut Pkg) -> Result<bool, &'static str> {
    let mut map = Map::new(MAX_DB_BYTES)?;
    let n = db_read(root, &mut map)?;
    if n == 0 {
        return Ok(false);
    }
    let data = &map.slice()[..n];
    let dp = match db_find(data, name)? {
        Some(p) => p,
        None => return Ok(false),
    };
    db_pkg_to_pkg(data, &dp, pkg)?;
    Ok(true)
}

fn db_pkg_to_pkg(data: &[u8], dp: &DbPkg, pkg: &mut Pkg) -> Result<(), &'static str> {
    pkg_reset(pkg);
    pkg.name_len = copy_into(&mut pkg.name, dp.name_bytes());
    pkg.version_len = copy_into(&mut pkg.version, dp.version_bytes());
    let mut off = dp.start;
    let header = next_line(data, &mut off).ok_or("truncated installed database")?;
    let _ = header;
    while off < dp.end {
        let line = next_line(data, &mut off).ok_or("truncated installed database")?;
        if line.is_empty() {
            continue;
        }
        if bstarts(line, b"dep ") || bstarts(line, b"provide ")
            || bstarts(line, b"conflict ") || bstarts(line, b"replace ")
        {
            let (kind, rest) = match line {
                l if bstarts(l, b"dep ") => (0u8, &l[4..]),
                l if bstarts(l, b"provide ") => (1u8, &l[8..]),
                l if bstarts(l, b"conflict ") => (2u8, &l[9..]),
                l => (3u8, &l[8..]),
            };
            let mut f = [&[][..]; 10];
            let n = split_n(rest, &mut f);
            let mut rel = REL_EMPTY;
            rel.name_len = copy_into(&mut rel.name, f[0]);
            if n == 3 {
                rel.op = parse_rel_op(f[1]).ok_or("bad installed relation op")?;
                rel.version_len = copy_into(&mut rel.version, f[2]);
            }
            let (arr, cnt): (&mut [Rel; MAX_RELS], &mut usize) = match kind {
                0 => (&mut pkg.deps, &mut pkg.dep_count),
                1 => (&mut pkg.provides, &mut pkg.provide_count),
                2 => (&mut pkg.conflicts, &mut pkg.conflict_count),
                _ => (&mut pkg.replaces, &mut pkg.replace_count),
            };
            if *cnt >= MAX_RELS {
                return Err("installed database relation overflow");
            }
            arr[*cnt] = rel;
            *cnt += 1;
        } else if bstarts(line, b"file ") {
            let mut f = [&[][..]; 10];
            if split_n(&line[5..], &mut f) != 4 || pkg.entry_count >= MAX_ENTRIES {
                return Err("bad installed database file record");
            }
            let mode = parse_oct(f[0]).ok_or("bad installed database mode")?;
            let size = parse_dec(f[1]).ok_or("bad installed database size")?;
            let crc = parse_hex8(f[2]).ok_or("bad installed database crc")?;
            if !valid_rel_path(f[3]) || reserved_rel_path(f[3]) {
                return Err("bad installed database path");
            }
            pkg.total_size = pkg.total_size.checked_add(size).ok_or("installed size overflow")?;
            let mut e = ENTRY_EMPTY;
            e.path_len = copy_into(&mut e.path, f[3]);
            e.mode = mode;
            e.size = size;
            e.crc = crc;
            pkg.entries[pkg.entry_count] = e;
            pkg.entry_count += 1;
        } else if bstarts(line, b"dir ") {
            if pkg.dir_count >= MAX_DIRS {
                return Err("installed database dir overflow");
            }
            let path = &line[4..];
            if !valid_rel_path(path) || reserved_rel_path(path) {
                return Err("bad installed database dir path");
            }
            let mut d = DIR_EMPTY;
            d.path_len = copy_into(&mut d.path, path);
            pkg.dirs[pkg.dir_count] = d;
            pkg.dir_count += 1;
        } else {
            return Err("unknown installed database line");
        }
    }
    Ok(())
}

pub fn db_owner(root: &Path, rel: &[u8], out: &mut [u8; 64]) -> Result<Option<usize>, &'static str> {
    let mut map = Map::new(MAX_DB_BYTES)?;
    let n = db_read(root, &mut map)?;
    if n == 0 {
        return Ok(None);
    }
    db_owner_data(&map.slice()[..n], rel, out)
}

/// Scan one already-loaded installed-database image for the owner of `rel`.
///
/// `pkg install` used to call `db_owner` for every entry before and after the
/// lock, so installing a 400-file package opened and re-read the whole
/// growing database 800 times.  The install path now loads the database once
/// per preflight pass and calls this in-memory form.
pub fn db_owner_data(data: &[u8], rel: &[u8], out: &mut [u8; 64]) -> Result<Option<usize>, &'static str> {
    if data.is_empty() {
        return Ok(None);
    }
    let mut found: Option<usize> = None;
    db_scan(data, &mut |p| {
        if found.is_some() {
            return Ok(());
        }
        let mut off = p.start;
        let _ = next_line(data, &mut off).ok_or("truncated installed database")?;
        while off < p.end {
            let line = next_line(data, &mut off).ok_or("truncated installed database")?;
            if bstarts(line, b"file ") {
                let mut f = [&[][..]; 10];
                if split_n(&line[5..], &mut f) == 4 && f[3] == rel {
                    let len = p.name_bytes().len().min(64);
                    out[..len].copy_from_slice(&p.name_bytes()[..len]);
                    found = Some(len);
                    return Ok(());
                }
            }
        }
        Ok(())
    })?;
    Ok(found)
}

/// One reusable installed-database image for a single install transaction.
pub struct DbCache {
    map: Map,
    len: usize,
}

impl DbCache {
    pub fn load(root: &Path) -> Result<Self, &'static str> {
        let mut map = Map::new(MAX_DB_BYTES)?;
        let len = db_read(root, &mut map)?;
        Ok(DbCache { map, len })
    }

    pub fn owner(&self, rel: &[u8], out: &mut [u8; 64]) -> Result<Option<usize>, &'static str> {
        db_owner_data(&self.map.slice()[..self.len], rel, out)
    }
}

pub fn db_dependents(root: &Path, target: &Pkg, out: &mut [u8; 64]) -> Result<Option<usize>, &'static str> {
    let mut map = Map::new(MAX_DB_BYTES)?;
    let n = db_read(root, &mut map)?;
    if n == 0 {
        return Ok(None);
    }
    let data = &map.slice()[..n];
    let target_dp = match db_find(data, target.name_bytes())? {
        Some(p) => p,
        None => return Ok(None),
    };
    let mut provides = [REL_EMPTY; MAX_RELS];
    let mut provide_count = 0usize;
    let mut off = target_dp.start;
    let _ = next_line(data, &mut off).ok_or("truncated installed database")?;
    while off < target_dp.end {
        let line = next_line(data, &mut off).ok_or("truncated installed database")?;
        if bstarts(line, b"provide ") {
            let mut f = [&[][..]; 10];
            let nf = split_n(&line[8..], &mut f);
            if nf >= 1 && provide_count < MAX_RELS {
                let mut rel = REL_EMPTY;
                rel.name_len = copy_into(&mut rel.name, f[0]);
                if nf == 3 {
                    rel.op = parse_rel_op(f[1]).ok_or("bad installed database relation")?;
                    rel.version_len = copy_into(&mut rel.version, f[2]);
                }
                provides[provide_count] = rel;
                provide_count += 1;
            }
        }
    }
    let mut found: Option<usize> = None;
    db_scan(data, &mut |p| {
        if found.is_some() || p.name_bytes() == target.name_bytes() {
            return Ok(());
        }
        let mut off = p.start;
        let _ = next_line(data, &mut off).ok_or("truncated installed database")?;
        while off < p.end {
            let line = next_line(data, &mut off).ok_or("truncated installed database")?;
            if bstarts(line, b"dep ") {
                let mut f = [&[][..]; 10];
                let nf = split_n(&line[4..], &mut f);
                if nf < 1 {
                    return Err("bad installed database dependency");
                }
                let mut rel = REL_EMPTY;
                rel.name_len = copy_into(&mut rel.name, f[0]);
                if nf == 3 {
                    rel.op = parse_rel_op(f[1]).ok_or("bad installed database relation")?;
                    rel.version_len = copy_into(&mut rel.version, f[2]);
                }
                let mut hit = false;
                if rel.name_bytes() == target.name_bytes() {
                    hit = rel_satisfied(target.version_bytes(), &rel);
                } else {
                    for pr in &provides[..provide_count] {
                        if pr.name_bytes() != rel.name_bytes() {
                            continue;
                        }
                        if rel.op == REL_ANY {
                            hit = true;
                        } else if pr.op == REL_EQ && pr.version_len > 0 {
                            hit = rel_satisfied(pr.version_bytes(), &rel);
                        }
                        break;
                    }
                }
                if hit {
                    let len = p.name_bytes().len().min(64);
                    out[..len].copy_from_slice(&p.name_bytes()[..len]);
                    found = Some(len);
                    return Ok(());
                }
            }
        }
        Ok(())
    })?;
    Ok(found)
}

pub fn db_stats(root: &Path) -> Result<(usize, usize, usize), &'static str> {
    let mut map = Map::new(MAX_DB_BYTES)?;
    let n = db_read(root, &mut map)?;
    if n == 0 {
        return Ok((0, 0, 0));
    }
    let data = &map.slice()[..n];
    let mut packages = 0usize;
    let mut files = 0usize;
    let mut dirs = 0usize;
    db_scan(data, &mut |p| {
        packages += 1;
        files += p.files;
        dirs += p.dirs;
        Ok(())
    })?;
    Ok((packages, files, dirs))
}

pub fn db_check_manifests(root: &Path) -> Result<(), &'static str> {
    let names = list_manifests(root)?;
    if names.truncated {
        return Err("manifest database exceeds the readdir window");
    }
    let mut map = Map::new(MAX_DB_BYTES)?;
    let n = db_read(root, &mut map)?;
    if n == 0 {
        if names.count == 0 {
            return Ok(());
        }
        return Err("installed database is missing");
    }
    let data = &map.slice()[..n];
    for i in 0..names.count {
        let _m = ArenaMark::new();
        let pkg = new_pkg();
        read_manifest_by_name(root, names.name(i), pkg)?;
        let dp = db_find(data, names.name(i))?
            .ok_or("installed manifest is absent from the database")?;
        if dp.version_bytes() != pkg.version_bytes() {
            return Err("installed database version does not match the manifest");
        }
        if dp.files != pkg.entry_count || dp.deps != pkg.dep_count {
            return Err("installed database counts do not match the manifest");
        }
    }
    let mut db_names = 0usize;
    db_scan(data, &mut |p| {
        let mut found = false;
        for i in 0..names.count {
            if names.name(i) == p.name_bytes() {
                found = true;
            }
        }
        if !found {
            return Err("installed database names a package without a manifest");
        }
        db_names += 1;
        Ok(())
    })?;
    if db_names != names.count {
        return Err("installed database package count does not match the manifests");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// index.json parser (fixed metadata v2/v3 shape, bounded)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct Cand {
    pub name: [u8; MAX_NAME],
    pub name_len: usize,
    pub version: [u8; MAX_VERSION],
    pub version_len: usize,
    pub arch: [u8; 16],
    pub arch_len: usize,
    pub desc: [u8; MAX_DESC],
    pub desc_len: usize,
    pub filename: [u8; 128],
    pub filename_len: usize,
    pub size: u64,
    pub installed_size: u64,
    pub sha256: [u8; 32],
    pub deps: [Rel; MAX_RELS],
    pub dep_count: usize,
    pub provides: [Rel; MAX_RELS],
    pub provide_count: usize,
    pub conflicts: [Rel; MAX_RELS],
    pub conflict_count: usize,
    pub replaces: [Rel; MAX_RELS],
    pub replace_count: usize,
    pub repo: [u8; MAX_PATH],
    pub repo_len: usize,
}

pub const CAND_EMPTY: Cand = Cand {
    name: [0; MAX_NAME],
    name_len: 0,
    version: [0; MAX_VERSION],
    version_len: 0,
    arch: [0; 16],
    arch_len: 0,
    desc: [0; MAX_DESC],
    desc_len: 0,
    filename: [0; 128],
    filename_len: 0,
    size: 0,
    installed_size: 0,
    sha256: [0; 32],
    deps: [REL_EMPTY; MAX_RELS],
    dep_count: 0,
    provides: [REL_EMPTY; MAX_RELS],
    provide_count: 0,
    conflicts: [REL_EMPTY; MAX_RELS],
    conflict_count: 0,
    replaces: [REL_EMPTY; MAX_RELS],
    replace_count: 0,
    repo: [0; MAX_PATH],
    repo_len: 0,
};

impl Cand {
    pub fn name_bytes(&self) -> &[u8] {
        &self.name[..self.name_len]
    }
    pub fn version_bytes(&self) -> &[u8] {
        &self.version[..self.version_len]
    }
    pub fn desc_bytes(&self) -> &[u8] {
        &self.desc[..self.desc_len]
    }
    fn arch_bytes(&self) -> &[u8] {
        &self.arch[..self.arch_len]
    }
    fn filename_bytes(&self) -> &[u8] {
        &self.filename[..self.filename_len]
    }
    fn repo_bytes(&self) -> &[u8] {
        &self.repo[..self.repo_len]
    }
}

struct Json<'a> {
    d: &'a [u8],
    i: usize,
    depth: u8,
    rel_object: bool,
}

impl<'a> Json<'a> {
    fn new(d: &'a [u8]) -> Self {
        Json {
            d,
            i: 0,
            depth: 0,
            rel_object: false,
        }
    }

    fn ws(&mut self) {
        while self.i < self.d.len() && matches!(self.d[self.i], b' ' | b'\t' | b'\r' | b'\n') {
            self.i += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.ws();
        self.d.get(self.i).copied()
    }

    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        if self.d.get(self.i).copied() == Some(c) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, c: u8) -> Result<(), &'static str> {
        if self.eat(c) {
            Ok(())
        } else {
            Err("malformed index JSON")
        }
    }

    fn enter(&mut self) -> Result<(), &'static str> {
        if self.depth >= 64 {
            return Err("index JSON nesting too deep");
        }
        self.depth += 1;
        Ok(())
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn string(&mut self, out: &mut [u8]) -> Result<usize, &'static str> {
        self.expect(b'"')?;
        let mut n = 0usize;
        loop {
            let c = *self.d.get(self.i).ok_or("truncated index JSON")?;
            self.i += 1;
            match c {
                b'"' => return Ok(n),
                b'\\' => {
                    let e = *self.d.get(self.i).ok_or("truncated index escape")?;
                    self.i += 1;
                    let v = match e {
                        b'"' => b'"',
                        b'\\' => b'\\',
                        b'/' => b'/',
                        b'b' => 8,
                        b'f' => 12,
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        b'u' => {
                            let mut v = 0u32;
                            for _ in 0..4 {
                                let h = *self.d.get(self.i).ok_or("truncated index escape")?;
                                self.i += 1;
                                v = (v << 4)
                                    | match h {
                                        c @ b'0'..=b'9' => (c - b'0') as u32,
                                        c @ b'a'..=b'f' => (c - b'a' + 10) as u32,
                                        c @ b'A'..=b'F' => (c - b'A' + 10) as u32,
                                        _ => return Err("bad index JSON escape"),
                                    };
                            }
                            if v > 0x7e {
                                return Err("non-ASCII index string");
                            }
                            v as u8
                        }
                        _ => return Err("bad index JSON escape"),
                    };
                    if n >= out.len() {
                        return Err("index string too long");
                    }
                    out[n] = v;
                    n += 1;
                }
                0x00..=0x1f => return Err("control byte in index string"),
                _ => {
                    if n >= out.len() {
                        return Err("index string too long");
                    }
                    out[n] = c;
                    n += 1;
                }
            }
        }
    }

    fn number_u64(&mut self) -> Result<u64, &'static str> {
        self.ws();
        let start = self.i;
        let mut v = 0u64;
        while let Some(c) = self.d.get(self.i).copied() {
            if !c.is_ascii_digit() {
                break;
            }
            v = v
                .checked_mul(10)
                .and_then(|x| x.checked_add((c - b'0') as u64))
                .ok_or("index number out of range")?;
            self.i += 1;
        }
        if self.i == start {
            return Err("expected a non-negative integer in the index");
        }
        Ok(v)
    }

    fn boolean(&mut self) -> Result<bool, &'static str> {
        self.ws();
        if self.d[self.i..].starts_with(b"true") {
            self.i += 4;
            Ok(true)
        } else if self.d[self.i..].starts_with(b"false") {
            self.i += 5;
            Ok(false)
        } else {
            Err("expected a JSON boolean")
        }
    }

    fn null(&mut self) -> Result<(), &'static str> {
        self.ws();
        if self.d[self.i..].starts_with(b"null") {
            self.i += 4;
            Ok(())
        } else {
            Err("expected JSON null")
        }
    }

    fn skip_value(&mut self) -> Result<(), &'static str> {
        self.enter()?;
        let c = self.peek().ok_or("truncated index JSON")?;
        match c {
            b'"' => {
                let mut scratch = [0u8; 512];
                self.string(&mut scratch)?;
            }
            b'{' => {
                self.expect(b'{')?;
                if !self.eat(b'}') {
                    loop {
                        let mut key = [0u8; 128];
                        self.string(&mut key)?;
                        self.expect(b':')?;
                        self.skip_value()?;
                        if self.eat(b'}') {
                            break;
                        }
                        self.expect(b',')?;
                    }
                }
            }
            b'[' => {
                self.expect(b'[')?;
                if !self.eat(b']') {
                    loop {
                        self.skip_value()?;
                        if self.eat(b']') {
                            break;
                        }
                        self.expect(b',')?;
                    }
                }
            }
            b't' | b'f' => {
                self.boolean()?;
            }
            b'n' => {
                self.null()?;
            }
            b'-' => return Err("negative index number"),
            b'0'..=b'9' => {
                self.number_u64()?;
            }
            _ => return Err("malformed index JSON value"),
        }
        self.leave();
        Ok(())
    }
}

fn parse_rel_array(j: &mut Json, out: &mut [Rel; MAX_RELS], count: &mut usize) -> Result<(), &'static str> {
    *count = 0;
    j.expect(b'[')?;
    if j.eat(b']') {
        return Ok(());
    }
    loop {
        if *count >= MAX_RELS {
            return Err("index relation list exceeds 32 entries");
        }
        let c = j.peek().ok_or("truncated index relation array")?;
        let mut rel = REL_EMPTY;
        if c == b'"' {
            let n = j.string(&mut rel.name)?;
            if !valid_pkg_name(&rel.name[..n]) {
                return Err("invalid index relation name");
            }
            rel.name_len = n;
        } else if c == b'{' {
            j.rel_object = true;
            j.expect(b'{')?;
            let mut seen = 0u8;
            let mut have_name = false;
            let mut have_op = false;
            let mut have_version = false;
            if !j.eat(b'}') {
                loop {
                    let mut key = [0u8; 64];
                    let kn = j.string(&mut key)?;
                    j.expect(b':')?;
                    let key = &key[..kn];
                    if key == b"name" {
                        if have_name {
                            return Err("duplicate relation key");
                        }
                        let n = j.string(&mut rel.name)?;
                        if !valid_pkg_name(&rel.name[..n]) {
                            return Err("invalid index relation name");
                        }
                        rel.name_len = n;
                        have_name = true;
                        seen |= 1;
                    } else if key == b"op" {
                        if have_op {
                            return Err("duplicate relation key");
                        }
                        let mut op = [0u8; 4];
                        let n = j.string(&mut op)?;
                        rel.op = parse_rel_op(&op[..n])
                            .ok_or("index relation op must be >= > = < <=")?;
                        have_op = true;
                        seen |= 2;
                    } else if key == b"version" {
                        if have_version {
                            return Err("duplicate relation key");
                        }
                        let n = j.string(&mut rel.version)?;
                        if !valid_version(&rel.version[..n]) {
                            return Err("invalid index relation version");
                        }
                        rel.version_len = n;
                        have_version = true;
                        seen |= 4;
                    } else {
                        return Err("unknown index relation key");
                    }
                    if j.eat(b'}') {
                        break;
                    }
                    j.expect(b',')?;
                }
            }
            if seen != 7 {
                return Err("index relation object requires name/op/version");
            }
        } else {
            return Err("index relation must be a string or object");
        }
        for i in 0..*count {
            if out[i].name_bytes() == rel.name_bytes() {
                return Err("duplicate index relation name");
            }
        }
        out[*count] = rel;
        *count += 1;
        if j.eat(b']') {
            break;
        }
        j.expect(b',')?;
    }
    Ok(())
}

fn parse_pkg_object(j: &mut Json, repo: &[u8], cand: &mut Cand) -> Result<(), &'static str> {
    *cand = CAND_EMPTY;
    cand.repo_len = copy_into(&mut cand.repo, repo);
    j.expect(b'{')?;
    let mut seen = 0u32;
    let mut has_desc = false;
    if j.eat(b'}') {
        return Err("index package object is empty");
    }
    loop {
        let mut key = [0u8; 64];
        let kn = j.string(&mut key)?;
        let key = &key[..kn];
        j.expect(b':')?;
        let bit = match key {
            b"metadata_version" => 1,
            b"package_format" => 2,
            b"name" => 4,
            b"version" => 8,
            b"arch" => 16,
            b"description" => 32,
            b"filename" => 64,
            b"size" => 128,
            b"sha256" => 256,
            b"installed_size" => 512,
            b"depends" => 1024,
            b"provides" => 2048,
            b"conflicts" => 4096,
            b"replaces" => 8192,
            b"files" => 16384,
            _ => 0,
        };
        if bit != 0 && seen & bit != 0 {
            return Err("duplicate index package key");
        }
        seen |= bit;
        match key {
            b"metadata_version" => {
                if j.number_u64()? != 2 {
                    return Err("index package metadata_version is not 2");
                }
            }
            b"package_format" => {
                let mut v = [0u8; 16];
                let n = j.string(&mut v)?;
                let f = &v[..n];
                if f != b"fpkg-v1" && f != b"fpkg-v2" {
                    return Err("index package_format is not fpkg-v1/fpkg-v2");
                }
            }
            b"name" => {
                cand.name_len = j.string(&mut cand.name)?;
                if !valid_pkg_name(cand.name_bytes()) {
                    return Err("invalid index package name");
                }
            }
            b"version" => {
                cand.version_len = j.string(&mut cand.version)?;
                if !valid_version(cand.version_bytes()) {
                    return Err("invalid index package version");
                }
            }
            b"arch" => {
                cand.arch_len = j.string(&mut cand.arch)?;
                if cand.arch_len == 0 || !cand.arch_bytes().iter().all(|&c| is_name_byte(c)) {
                    return Err("invalid index package arch");
                }
            }
            b"description" => {
                cand.desc_len = j.string(&mut cand.desc)?;
                if !valid_desc(cand.desc_bytes()) {
                    return Err("invalid index package description");
                }
                has_desc = true;
            }
            b"filename" => {
                cand.filename_len = j.string(&mut cand.filename)?;
                let f = cand.filename_bytes();
                if f.is_empty()
                    || f.len() > 128
                    || f.contains(&b'/')
                    || f == b"."
                    || f == b".."
                    || !f.iter().all(|&c| is_path_byte(c))
                {
                    return Err("invalid index package filename");
                }
            }
            b"size" => {
                cand.size = j.number_u64()?;
                if cand.size > MAX_PACKAGE_FILE {
                    return Err("index package size exceeds the package format limit");
                }
            }
            b"sha256" => {
                let mut v = [0u8; 64];
                let n = j.string(&mut v)?;
                if !parse_hex_digest(&v[..n], &mut cand.sha256) {
                    return Err("index package sha256 is not 64 hex digits");
                }
            }
            b"installed_size" => {
                cand.installed_size = j.number_u64()?;
                if cand.installed_size > MAX_TOTAL_SIZE {
                    return Err("index installed_size exceeds the package format limit");
                }
            }
            b"depends" => parse_rel_array(j, &mut cand.deps, &mut cand.dep_count)?,
            b"provides" => parse_rel_array(j, &mut cand.provides, &mut cand.provide_count)?,
            b"conflicts" => parse_rel_array(j, &mut cand.conflicts, &mut cand.conflict_count)?,
            b"replaces" => parse_rel_array(j, &mut cand.replaces, &mut cand.replace_count)?,
            b"files" => j.skip_value()?,
            _ => j.skip_value()?,
        }
        if j.eat(b'}') {
            break;
        }
        j.expect(b',')?;
    }
    let required = 1 | 2 | 4 | 8 | 16 | 32 | 64 | 128 | 256 | 512 | 1024 | 2048 | 4096 | 8192;
    if seen & required != required {
        return Err("index package is missing a required field");
    }
    let _ = has_desc;
    Ok(())
}

fn parse_index<F>(dir: &[u8], f: &mut F) -> Result<(u64, u64), &'static str>
where
    F: FnMut(&Cand) -> Result<(), &'static str>,
{
    let mut p = Path::from_bytes(dir).ok_or("repository path too long")?;
    if !p.push(b"/index.json") {
        return Err("repository path too long");
    }
    let mut map = Map::new(MAX_INDEX_BYTES)?;
    let fd = open(p.as_bytes(), O_RDONLY);
    if fd < 0 {
        return Err("cannot open repository index.json");
    }
    let fd = fd as usize;
    let mut st = FsStat {
        size: 0,
        kind: 2,
        _pad: 0,
    };
    if fstat(fd, &mut st) < 0 || st.kind != 0 || st.size == 0 || st.size as usize > MAX_INDEX_BYTES {
        close(fd);
        return Err("repository index size out of bounds");
    }
    if !read_full(fd, &mut map.slice_mut()[..st.size as usize]) {
        close(fd);
        return Err("cannot read repository index");
    }
    close(fd);
    let data = &map.slice()[..st.size as usize];
    let mut j = Json::new(data);
    let mut version = 0u64;
    let mut packages = 0u64;
    j.expect(b'{')?;
    if j.eat(b'}') {
        return Err("repository index is empty");
    }
    loop {
        let mut key = [0u8; 64];
        let kn = j.string(&mut key)?;
        let key = &key[..kn];
        j.expect(b':')?;
        match key {
            b"index_version" => {
                version = j.number_u64()?;
                if version != 2 && version != 3 {
                    eprintln!("pkg: index error: unsupported index_version {}", Dec(version as i64));
                    return Err("unsupported index_version");
                }
            }
            b"packages" => {
                if version == 0 {
                    return Err("index_version must precede packages");
                }
                j.expect(b'[')?;
                if !j.eat(b']') {
                    loop {
                        let mut cand = CAND_EMPTY;
                        parse_pkg_object(&mut j, dir, &mut cand)?;
                        f(&cand)?;
                        packages += 1;
                        if j.eat(b']') {
                            break;
                        }
                        j.expect(b',')?;
                    }
                }
            }
            b"signature" => {
                if j.peek() == Some(b'n') {
                    j.null()?;
                } else {
                    return Err("signed repository indexes are not supported");
                }
            }
            b"signed" => {
                if j.boolean()? {
                    return Err("signed repository indexes are not supported");
                }
            }
            _ => j.skip_value()?,
        }
        if j.eat(b'}') {
            break;
        }
        j.expect(b',')?;
    }
    j.ws();
    if j.i != data.len() {
        return Err("trailing bytes in repository index");
    }
    if version == 2 && j.rel_object {
        return Err("index_version 2 contains v3 relation objects");
    }
    Ok((version, packages))
}

/// Validate an index and return (index_version, package_count).  The
/// two-pass public helpers below make sure a malformed index is rejected
/// before any search line is printed.
pub fn index_validate(dir: &[u8]) -> Result<(u64, u64), &'static str> {
    parse_index(dir, &mut |_| Ok(()))
}

pub fn index_for_each<F>(dir: &[u8], f: &mut F) -> Result<(u64, u64), &'static str>
where
    F: FnMut(&Cand) -> Result<(), &'static str>,
{
    parse_index(dir, &mut |_: &Cand| Ok(()))?;
    parse_index(dir, f)
}

pub fn index_find(
    dir: &[u8],
    name: &[u8],
    constraint: Option<&Rel>,
    best: &mut Option<Cand>,
) -> Result<(), &'static str> {
    parse_index(dir, &mut |c| {
        if c.name_bytes() != name || c.arch_bytes() != b"x86_64" {
            return Ok(());
        }
        if let Some(rel) = constraint {
            if !rel_satisfied(c.version_bytes(), rel) {
                return Ok(());
            }
        }
        let better = match best {
            Some(b) => version_cmp(c.version_bytes(), b.version_bytes()) == Ordering::Greater,
            None => true,
        };
        if better {
            *best = Some(*c);
        }
        Ok(())
    })?;
    Ok(())
}

pub fn repos_for(
    root: &Path,
    explicit: Option<&[u8]>,
    out: &mut [Repo; MAX_REPOS],
) -> Result<usize, &'static str> {
    collect_repos(root, explicit, out)
}

fn collect_repos(
    root: &Path,
    explicit: Option<&[u8]>,
    out: &mut [Repo; MAX_REPOS],
) -> Result<usize, &'static str> {
    if let Some(dir) = explicit {
        let mut r = REPO_EMPTY;
        r.name_len = copy_into(&mut r.name, b"explicit");
        r.dir_len = copy_into(&mut r.dir, dir);
        out[0] = r;
        return Ok(1);
    }
    repo_load(root, out)
}

fn find_candidate(
    repos: &[Repo; MAX_REPOS],
    count: usize,
    name: &[u8],
    constraint: Option<&Rel>,
) -> Result<Option<Cand>, &'static str> {
    let mut best: Option<Cand> = None;
    for i in 0..count {
        index_find(repos[i].dir_bytes(), name, constraint, &mut best)?;
    }
    Ok(best)
}

fn cand_path(cand: &Cand, out: &mut Path) -> bool {
    out.clear();
    out.push(cand.repo_bytes()) && out.push(b"/") && out.push(cand.filename_bytes())
}

pub fn candidate_path(cand: &Cand, out: &mut Path) -> bool {
    cand_path(cand, out)
}

pub fn verify_candidate_file(cand: &Cand) -> Result<(), &'static str> {
    let mut p = Path::new();
    if !cand_path(cand, &mut p) {
        return Err("package path too long");
    }
    let fd = open(p.as_bytes(), O_RDONLY);
    if fd < 0 {
        return Err("cannot open repository package");
    }
    let fd = fd as usize;
    let mut st = FsStat {
        size: 0,
        kind: 2,
        _pad: 0,
    };
    let stat_ok = fstat(fd, &mut st) >= 0;
    close(fd);
    if !stat_ok || st.kind != 0 {
        return Err("repository package is not a regular file");
    }
    if st.size != cand.size {
        eprintln!(
            "pkg: package size mismatch for {}: index={} file={}",
            as_str(cand.filename_bytes()),
            Dec(cand.size as i64),
            Dec(st.size as i64)
        );
        return Err("package size does not match index");
    }
    let mut got = [0u8; 32];
    let size = sha256_file(p.as_bytes(), &mut got)?;
    if size != cand.size {
        return Err("package size changed while hashing");
    }
    if !sha_equal(&got, &cand.sha256) {
        eprintln!(
            "pkg: SHA-256 mismatch for {}",
            as_str(cand.filename_bytes())
        );
        return Err("package SHA-256 mismatch");
    }
    Ok(())
}

pub fn apply_candidate(pkg: &mut Pkg, cand: &Cand) -> Result<(), &'static str> {
    if pkg.name_bytes() != cand.name_bytes() || pkg.version_bytes() != cand.version_bytes() {
        return Err("index identity does not match the package payload");
    }
    if cand.arch_bytes() != b"x86_64" {
        return Err("index package architecture is not x86_64");
    }
    if pkg.total_size != cand.installed_size {
        return Err("index installed_size does not match the package payload");
    }
    if pkg.dep_count != cand.dep_count {
        return Err("index dependencies do not match the package payload");
    }
    for i in 0..pkg.dep_count {
        let mut found = false;
        for j in 0..cand.dep_count {
            if pkg.deps[i].name_bytes() == cand.deps[j].name_bytes() {
                found = true;
            }
        }
        if !found {
            return Err("index dependencies do not match the package payload");
        }
    }
    pkg.deps = cand.deps;
    pkg.dep_count = cand.dep_count;
    pkg.provides = cand.provides;
    pkg.provide_count = cand.provide_count;
    pkg.conflicts = cand.conflicts;
    pkg.conflict_count = cand.conflict_count;
    pkg.replaces = cand.replaces;
    pkg.replace_count = cand.replace_count;
    Ok(())
}

// ---------------------------------------------------------------------------
// resolver
// ---------------------------------------------------------------------------

pub struct Plan {
    pub items: [Cand; MAX_PLAN],
    pub action: [u8; MAX_PLAN],
    pub count: usize,
    pub replaced: [[[u8; MAX_NAME]; MAX_RELS]; MAX_PLAN],
    pub replaced_len: [[usize; MAX_RELS]; MAX_PLAN],
    pub replace_count: [usize; MAX_PLAN],
}

impl Plan {
    pub fn empty() -> Self {
        Plan {
            items: [CAND_EMPTY; MAX_PLAN],
            action: [0; MAX_PLAN],
            count: 0,
            replaced: [[[0; MAX_NAME]; MAX_RELS]; MAX_PLAN],
            replaced_len: [[0; MAX_RELS]; MAX_PLAN],
            replace_count: [0; MAX_PLAN],
        }
    }
}

struct ResolveState {
    names: [[u8; MAX_NAME]; MAX_PLAN],
    lens: [usize; MAX_PLAN],
    state: [u8; MAX_PLAN],
    count: usize,
}

impl ResolveState {
    fn new() -> Self {
        ResolveState {
            names: [[0; MAX_NAME]; MAX_PLAN],
            lens: [0; MAX_PLAN],
            state: [0; MAX_PLAN],
            count: 0,
        }
    }
    fn find(&self, name: &[u8]) -> Option<usize> {
        for i in 0..self.count {
            if &self.names[i][..self.lens[i]] == name {
                return Some(i);
            }
        }
        None
    }
    fn push(&mut self, name: &[u8], st: u8) -> Result<usize, i32> {
        if self.count >= MAX_PLAN {
            eprintln!("pkg: dependency graph exceeds {} packages", Dec(MAX_PLAN as i64));
            return Err(EXIT_DEP);
        }
        let i = self.count;
        self.lens[i] = copy_into(&mut self.names[i], name);
        self.state[i] = st;
        self.count += 1;
        Ok(i)
    }
}

fn pkg_matches_name_or_provides(name: &[u8], provides: &[Rel], provide_count: usize) -> bool {
    if name.is_empty() {
        return false;
    }
    for i in 0..provide_count {
        if provides[i].name_bytes() == name {
            return true;
        }
    }
    false
}

fn db_conflicts(data: &[u8], cand: &Cand, skip_name: &[u8]) -> Result<Option<[u8; 64]>, &'static str> {
    let mut hit: Option<[u8; 64]> = None;
    db_scan(data, &mut |p| {
        if hit.is_some() || p.name_bytes() == skip_name || p.name_bytes() == cand.name_bytes() {
            return Ok(());
        }
        let mut off = p.start;
        let _ = next_line(data, &mut off).ok_or("truncated installed database")?;
        let mut installed_conflicts: [Rel; MAX_RELS] = [REL_EMPTY; MAX_RELS];
        let mut installed_conflict_count = 0usize;
        let mut installed_provides: [Rel; MAX_RELS] = [REL_EMPTY; MAX_RELS];
        let mut installed_provide_count = 0usize;
        while off < p.end {
            let line = next_line(data, &mut off).ok_or("truncated installed database")?;
            if bstarts(line, b"conflict ") {
                let mut f = [&[][..]; 10];
                let n = split_n(&line[9..], &mut f);
                if n >= 1 && installed_conflict_count < MAX_RELS {
                    let mut r = REL_EMPTY;
                    r.name_len = copy_into(&mut r.name, f[0]);
                    installed_conflicts[installed_conflict_count] = r;
                    installed_conflict_count += 1;
                }
            } else if bstarts(line, b"provide ") {
                let mut f = [&[][..]; 10];
                let n = split_n(&line[8..], &mut f);
                if n >= 1 && installed_provide_count < MAX_RELS {
                    let mut r = REL_EMPTY;
                    r.name_len = copy_into(&mut r.name, f[0]);
                    installed_provides[installed_provide_count] = r;
                    installed_provide_count += 1;
                }
            }
        }
        let cand_name = cand.name_bytes();
        let cand_provides = &cand.provides[..cand.provide_count];
        let cand_conflicts = &cand.conflicts[..cand.conflict_count];
        let mut bad = false;
        for rel in cand_conflicts {
            if rel.name_bytes() == p.name_bytes()
                || pkg_matches_name_or_provides(rel.name_bytes(), &installed_provides, installed_provide_count)
            {
                bad = true;
            }
        }
        for rel in &installed_conflicts[..installed_conflict_count] {
            if rel.name_bytes() == cand_name
                || pkg_matches_name_or_provides(rel.name_bytes(), cand_provides, cand.provide_count)
            {
                bad = true;
            }
        }
        if bad {
            let len = p.name_bytes().len().min(64);
            let mut o = [0u8; 64];
            o[..len].copy_from_slice(&p.name_bytes()[..len]);
            hit = Some(o);
        }
        Ok(())
    })?;
    Ok(hit)
}

fn plan_conflict(plan: &Plan, cand: &Cand) -> Option<usize> {
    for i in 0..plan.count {
        let p = &plan.items[i];
        for r in &cand.conflicts[..cand.conflict_count] {
            if r.name_bytes() == p.name_bytes() {
                return Some(i);
            }
        }
        for r in &p.conflicts[..p.conflict_count] {
            if r.name_bytes() == cand.name_bytes() {
                return Some(i);
            }
        }
    }
    None
}

fn db_dep_satisfied(data: &[u8], rel: &Rel) -> Result<bool, &'static str> {
    if data.is_empty() {
        return Ok(false);
    }
    let mut ok = false;
    db_scan(data, &mut |p| {
        if ok {
            return Ok(());
        }
        if p.name_bytes() == rel.name_bytes() && rel_satisfied(p.version_bytes(), rel) {
            ok = true;
            return Ok(());
        }
        if p.name_bytes() == rel.name_bytes() {
            return Ok(());
        }
        let mut off = p.start;
        let _ = next_line(data, &mut off).ok_or("truncated installed database")?;
        while off < p.end {
            let line = next_line(data, &mut off).ok_or("truncated installed database")?;
            if bstarts(line, b"provide ") {
                let mut f = [&[][..]; 10];
                let n = split_n(&line[8..], &mut f);
                if n >= 1 && f[0] == rel.name_bytes() {
                    if rel.op == REL_ANY {
                        ok = true;
                    } else if n == 3 {
                        ok = rel_satisfied(f[2], rel);
                    }
                    return Ok(());
                }
            }
        }
        Ok(())
    })?;
    Ok(ok)
}

fn db_reverse_ok(data: &[u8], new_pkg: &Pkg) -> Result<Option<[u8; 64]>, &'static str> {
    if data.is_empty() {
        return Ok(None);
    }
    let mut bad: Option<[u8; 64]> = None;
    db_scan(data, &mut |p| {
        if bad.is_some() || p.name_bytes() == new_pkg.name_bytes() {
            return Ok(());
        }
        let mut off = p.start;
        let _ = next_line(data, &mut off).ok_or("truncated installed database")?;
        while off < p.end {
            let line = next_line(data, &mut off).ok_or("truncated installed database")?;
            if bstarts(line, b"dep ") {
                let mut f = [&[][..]; 10];
                let nf = split_n(&line[4..], &mut f);
                if nf >= 1 {
                    let mut rel = REL_EMPTY;
                    rel.name_len = copy_into(&mut rel.name, f[0]);
                    if nf == 3 {
                        rel.op = parse_rel_op(f[1]).ok_or("bad installed relation")?;
                        rel.version_len = copy_into(&mut rel.version, f[2]);
                    }
                    let provides = &new_pkg.provides[..new_pkg.provide_count];
                    if rel.name_bytes() == new_pkg.name_bytes()
                        && !rel_satisfied(new_pkg.version_bytes(), &rel)
                    {
                        let len = p.name_bytes().len().min(64);
                        let mut o = [0u8; 64];
                        o[..len].copy_from_slice(&p.name_bytes()[..len]);
                        bad = Some(o);
                        return Ok(());
                    }
                    for pr in provides {
                        if pr.name_bytes() == rel.name_bytes() && rel.op != REL_ANY {
                            let pv = if pr.op == REL_EQ && pr.version_len > 0 {
                                pr.version_bytes()
                            } else {
                                new_pkg.version_bytes()
                            };
                            if pr.op != REL_EQ || pr.version_len == 0 || !rel_satisfied(pv, &rel) {
                                let len = p.name_bytes().len().min(64);
                                let mut o = [0u8; 64];
                                o[..len].copy_from_slice(&p.name_bytes()[..len]);
                                bad = Some(o);
                                return Ok(());
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    })?;
    Ok(bad)
}

struct Resolver<'a> {
    repos: [Repo; MAX_REPOS],
    repo_count: usize,
    db: &'a [u8],
    plan: &'a mut Plan,
    state: ResolveState,
    upgrade_root: bool,
}

impl<'a> Resolver<'a> {
    fn visit(
        &mut self,
        name: &[u8],
        constraint: Option<&Rel>,
        requester: &[u8],
        root: bool,
    ) -> Result<(), i32> {
        if let Some(i) = self.state.find(name) {
            if self.state.state[i] == 1 {
                eprintln!("pkg: dependency cycle detected:");
                for j in 0..self.state.count {
                    write_all(2, b"  ");
                    write_all(2, &self.state.names[j][..self.state.lens[j]]);
                    write_all(2, b"\n");
                }
                eprintln!("pkg: {} is already being resolved", as_str(name));
                return Err(EXIT_DEP);
            }
            if self.state.state[i] == 2 {
                if let Some(rel) = constraint {
                    let planned = &self.plan.items[0..self.plan.count];
                    let mut found = false;
                    for c in planned {
                        if c.name_bytes() == name {
                            found = true;
                            if !rel_satisfied(c.version_bytes(), rel) {
                                eprintln!(
                                    "pkg: conflicting constraints for {}: planned {} does not satisfy",
                                    as_str(name),
                                    as_str(c.version_bytes())
                                );
                                return Err(EXIT_DEP);
                            }
                        }
                    }
                    if !found && !db_dep_satisfied(self.db, rel).unwrap_or(false) {
                        eprintln!("pkg: unsatisfied dependency {}", as_str(name));
                        return Err(EXIT_DEP);
                    }
                }
                return Ok(());
            }
        }

        let installed = db_find(self.db, name).ok().flatten();
        if root && self.upgrade_root && installed.is_none() {
            eprintln!("pkg: {} is not installed", as_str(name));
            return Err(EXIT_NOT_INSTALLED);
        }
        if !root {
            if let Some(rel) = constraint {
                if db_dep_satisfied(self.db, rel).unwrap_or(false) {
                    return Ok(());
                }
                // A package already in the plan may provide this virtual name.
                for i in 0..self.plan.count {
                    let p = &self.plan.items[i];
                    for pr in &p.provides[..p.provide_count] {
                        if pr.name_bytes() != rel.name_bytes() {
                            continue;
                        }
                        if rel.op == REL_ANY {
                            return Ok(());
                        }
                        if pr.op == REL_EQ && pr.version_len > 0
                            && rel_satisfied(pr.version_bytes(), rel)
                        {
                            return Ok(());
                        }
                    }
                }
            }
        }

        let mut cand = match find_candidate(
            &self.repos,
            self.repo_count,
            name,
            constraint,
        ) {
            Ok(Some(c)) => c,
            Ok(None) => {
                if let Some(rel) = constraint {
                    eprintln!(
                        "pkg: missing dependency {} (required by {})",
                        as_str(name),
                        as_str(requester)
                    );
                    write_all(2, b"pkg:   constraint ");
                    print_rel(rel);
                    write_all(2, b"\n");
                } else {
                    eprintln!("pkg: no package named {} in the selected repositories", as_str(name));
                }
                return Err(EXIT_DEP);
            }
            Err(e) => {
                eprintln!("pkg: index error: {}", e);
                return Err(EXIT_BAD_PKG);
            }
        };

        if let Some(old) = installed {
            let cmp = version_cmp(cand.version_bytes(), old.version_bytes());
            if root && !self.upgrade_root {
                if cmp == Ordering::Equal {
                    eprintln!(
                        "pkg: {} {} is already installed (use pkg upgrade)",
                        as_str(name),
                        as_str(old.version_bytes())
                    );
                    return Err(EXIT_CONFLICT);
                }
                if cmp == Ordering::Less {
                    eprintln!(
                        "pkg: installed {} {} is newer than the repository candidate {}",
                        as_str(name),
                        as_str(old.version_bytes()),
                        as_str(cand.version_bytes())
                    );
                    return Err(EXIT_CONFLICT);
                }
            }
            if root && self.upgrade_root && cmp != Ordering::Greater {
                eprintln!(
                    "pkg: {} {} is already up to date (repository candidate {})",
                    as_str(name),
                    as_str(old.version_bytes()),
                    as_str(cand.version_bytes())
                );
                return Err(EXIT_NOT_INSTALLED);
            }
            if !root && cmp != Ordering::Greater {
                eprintln!(
                    "pkg: installed {} {} does not satisfy the dependency and the repository candidate {} is not newer",
                    as_str(name),
                    as_str(old.version_bytes()),
                    as_str(cand.version_bytes())
                );
                return Err(EXIT_DEP);
            }
        }

        // Conflict checks see installed packages (excluding the one being
        // upgraded) and every package already in the plan.
        if let Ok(Some(hit)) = db_conflicts(self.db, &cand, name) {
            eprintln!(
                "pkg: conflict: {} conflicts with installed package {}",
                as_str(cand.name_bytes()),
                as_str(&hit[..hit.iter().position(|&b| b == 0).unwrap_or(hit.len())])
            );
            return Err(EXIT_CONFLICT);
        }
        if let Some(i) = plan_conflict(self.plan, &cand) {
            eprintln!(
                "pkg: conflict: {} conflicts with {}",
                as_str(cand.name_bytes()),
                as_str(self.plan.items[i].name_bytes())
            );
            return Err(EXIT_CONFLICT);
        }

        // Replaces: a candidate may take over one installed package.  The
        // replaced package must not be required by another installed package.
        let mut replaced: [[u8; MAX_NAME]; MAX_RELS] = [[0; MAX_NAME]; MAX_RELS];
        let mut replaced_len = [0usize; MAX_RELS];
        let mut replaced_count = 0usize;
        for rel in &cand.replaces[..cand.replace_count] {
            if let Ok(Some(old)) = db_find(self.db, rel.name_bytes()) {
                if old.name_bytes() == cand.name_bytes() {
                    continue;
                }
                let _m = ArenaMark::new();
                let target = new_pkg();
                target.name_len = copy_into(&mut target.name, old.name_bytes());
                target.version_len = copy_into(&mut target.version, old.version_bytes());
                let mut dep = [0u8; 64];
                if let Ok(Some(n)) = db_dependents_simple(self.db, &old, &mut dep) {
                    eprintln!(
                        "pkg: {} replaces {} which is required by {}",
                        as_str(cand.name_bytes()),
                        as_str(old.name_bytes()),
                        as_str(&dep[..n])
                    );
                    return Err(EXIT_DEP);
                }
                if replaced_count < MAX_RELS {
                    replaced_len[replaced_count] = copy_into(&mut replaced[replaced_count], old.name_bytes());
                    replaced_count += 1;
                }
            }
        }

        let idx = self.state.push(name, 1)?;
        for rel in &cand.deps[..cand.dep_count] {
            self.visit(rel.name_bytes(), Some(rel), cand.name_bytes(), false)?;
        }
        self.state.state[idx] = 2;
        if self.plan.count >= MAX_PLAN {
            eprintln!("pkg: dependency graph exceeds {} packages", Dec(MAX_PLAN as i64));
            return Err(EXIT_DEP);
        }
        let p = self.plan.count;
        self.plan.items[p] = cand;
        self.plan.action[p] = if installed.is_some() { 1 } else { 0 };
        for i in 0..replaced_count {
            self.plan.replaced[p][i] = replaced[i];
            self.plan.replaced_len[p][i] = replaced_len[i];
        }
        self.plan.replace_count[p] = replaced_count;
        self.plan.count += 1;
        Ok(())
    }
}

fn db_dependents_simple(
    data: &[u8],
    target: &DbPkg,
    out: &mut [u8; 64],
) -> Result<Option<usize>, &'static str> {
    let mut found: Option<usize> = None;
    db_scan(data, &mut |p| {
        if found.is_some() || p.name_bytes() == target.name_bytes() {
            return Ok(());
        }
        let mut off = p.start;
        let _ = next_line(data, &mut off).ok_or("truncated installed database")?;
        while off < p.end {
            let line = next_line(data, &mut off).ok_or("truncated installed database")?;
            if bstarts(line, b"dep ") {
                let mut f = [&[][..]; 10];
                let nf = split_n(&line[4..], &mut f);
                if nf >= 1 && f[0] == target.name_bytes() {
                    let len = p.name_bytes().len().min(64);
                    out[..len].copy_from_slice(&p.name_bytes()[..len]);
                    found = Some(len);
                    return Ok(());
                }
            }
        }
        Ok(())
    })?;
    Ok(found)
}

pub fn resolve_plan(
    root: &Path,
    explicit_repo: Option<&[u8]>,
    name: &[u8],
    upgrade: bool,
    plan: &mut Plan,
) -> Result<(), i32> {
    *plan = Plan::empty();
    let mut repos = [REPO_EMPTY; MAX_REPOS];
    let repo_count = match collect_repos(root, explicit_repo, &mut repos) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("pkg: {}", e);
            return Err(EXIT_DB);
        }
    };
    if repo_count == 0 {
        eprintln!("pkg: no repositories configured (use `pkg repo add NAME DIR` or --repo DIR)");
        return Err(EXIT_DB);
    }
    let mut map = match Map::new(MAX_DB_BYTES) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("pkg: {}", e);
            return Err(EXIT_DB);
        }
    };
    let db_len = match db_read(root, &mut map) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("pkg: {}", e);
            return Err(EXIT_DB);
        }
    };
    let db = &map.slice()[..db_len];
    let mut r = Resolver {
        repos,
        repo_count,
        db,
        plan,
        state: ResolveState::new(),
        upgrade_root: upgrade,
    };
    r.visit(name, None, b"<root>", true)
}

pub fn dependency_satisfied(root: &Path, rel: &Rel) -> Result<bool, &'static str> {
    let mut map = Map::new(MAX_DB_BYTES)?;
    let n = db_read(root, &mut map)?;
    if n == 0 {
        return Ok(false);
    }
    db_dep_satisfied(&map.slice()[..n], rel)
}

pub fn reverse_dep_conflict(root: &Path, pkg: &Pkg) -> Result<Option<[u8; 64]>, &'static str> {
    let mut map = Map::new(MAX_DB_BYTES)?;
    let n = db_read(root, &mut map)?;
    if n == 0 {
        return Ok(None);
    }
    db_reverse_ok(&map.slice()[..n], pkg)
}
