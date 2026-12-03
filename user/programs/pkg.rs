// pkg: native FerrumOS package manager for local `.fpkg` files.
//
// The on-disk format, CLI, database layout and the explicit non-claims are
// documented in docs/USERLAND.md.  This program uses only the native syscall ABI
// (open/read/write/mkdir/unlink/rename/stat/readlink/chmod) and never loads
// an entire package into memory: install payload bytes are checked and copied
// in 64 KiB chunks; `check`/`verify` stream installed files in 1 MiB
// `O_DIRECT` reads and use a flat mmap-backed manifest index.
#![no_std]
#![no_main]

include!("../userlib.rs");

#[path = "pkg_impl/repo.rs"]
mod repo;
use repo::*;

// ---------------------------------------------------------------------------
// bounds (mirrored by docs/USERLAND.md and tests/pkg/fpkg.py)
// ---------------------------------------------------------------------------

const MAX_NAME: usize = 48;
const MAX_VERSION: usize = 32;
const MAX_DESC: usize = 256;
const MAX_DEPS: usize = 16;
const MAX_RELS: usize = 32;
/// Storage capacity for the largest wire format this build understands.
/// v1 packages are held to their declared limits by the parser; the arrays
/// are sized for `FERRPKG2` so one `Pkg` shape serves both.
const MAX_ENTRIES: usize = 4096;
const MAX_DIRS: usize = 1024;
const MAX_PATH: usize = 200;
/// One path component.  The VFS/FFS2 limit is 255; v1 packages are held to
/// the documented 63-byte grammar and v2 allows the filesystem maximum.
const MAX_COMPONENT: usize = 255;
// `.fpkg` v1 wire bounds (`FERRPKG1`, format version 1).  These are the
// alpha.2/toolchain bounds: 512 entries and 256 MiB/entry.
const V1_MAX_ENTRIES: usize = 512;
const V1_MAX_DIRS: usize = 384;
const V1_MAX_COMPONENT: usize = 63;
const V1_MAX_ENTRY_SIZE: u64 = 256 * 1024 * 1024;
const V1_MAX_TOTAL_SIZE: u64 = 2 * 1024 * 1024 * 1024;
const V1_MAX_PACKAGE_FILE: u64 = V1_MAX_TOTAL_SIZE + 64 * 1024 * 1024;
const V1_MANIFEST_MAX: usize = 192 * 1024;
// `.fpkg` v2 wire bounds (`FERRPKG2`, format version 2).  The entry encoding
// is identical; v2 raises only the counts and sizes so a real desktop
// runtime (GNOME Shell + mutter + mozjs + Mesa) can be one package.
const V2_MAX_ENTRY_SIZE: u64 = 128 * 1024 * 1024;
const V2_MAX_TOTAL_SIZE: u64 = 512 * 1024 * 1024;
const V2_MAX_PACKAGE_FILE: u64 = 512 * 1024 * 1024;
const V2_MANIFEST_MAX: usize = 2 * 1024 * 1024;
/// Parser/storage ceiling shared by both formats.  The `V1_*`/`V2_*` checks
/// are applied after the magic/format is known.
const MAX_ENTRY_SIZE: u64 = V1_MAX_ENTRY_SIZE;
const MAX_TOTAL_SIZE: u64 = V1_MAX_TOTAL_SIZE;
const MAX_PACKAGE_FILE: u64 = V1_MAX_PACKAGE_FILE;
const MANIFEST_MAX: usize = V2_MANIFEST_MAX;
const PATH_BUF: usize = 512;
const MAX_PACKAGES: usize = 256;
/// Directory entries fetched per `readdir` when scanning the package
/// database.  A v2 `Dirent` is 272 bytes, so 256 entries is 68 KiB and the
/// old 512-entry (v1) buffer would be 136 KiB; `list_manifests` has two live
/// calls at most (`check` reuses one at a time), so this stays far inside the
/// 2 MiB user stack.  The old 32 was a real truncation (it silently hid
/// manifests).
const MANIFEST_ENTRIES: usize = 256;
const MAX_FILES_IN_MANIFEST: usize = MAX_ENTRIES;
/// Transaction scratch arena for the large `Pkg` records and manifest text.
/// The 4096-entry `Pkg` is ~1.2 MiB; keeping it on the 2 MiB user stack next
/// to the second (installed) record is not safe.  The arena is demand-zero,
/// one mapping per process, and reset by an [`ArenaMark`] at the end of each
/// command.
const PKG_ARENA_SIZE: usize = 16 * 1024 * 1024;

/// Relation operators.  `REL_ANY` is the unconstrained v1 name form; the
/// index/sidecar v3 object form carries one of the five explicit operators.
const REL_ANY: u8 = 0xff;
const REL_GE: u8 = 0;
const REL_GT: u8 = 1;
const REL_EQ: u8 = 2;
const REL_LT: u8 = 3;
const REL_LE: u8 = 4;

const PKG_MAGIC: &[u8; 8] = b"FERRPKG1";
const PKG_MAGIC2: &[u8; 8] = b"FERRPKG2";
const PKG_TRAILER: &[u8; 4] = b"ENDP";
const MANIFEST_MAGIC: &[u8] = b"FPMANIFEST 1";
const CRC32C_POLY: u32 = 0x82F6_3B78;

const EXIT_OK: i32 = 0;
const EXIT_USAGE: i32 = 1;
const EXIT_BAD_PKG: i32 = 2;
const EXIT_DEP: i32 = 3;
const EXIT_CONFLICT: i32 = 4;
const EXIT_DB: i32 = 5;
const EXIT_NOT_INSTALLED: i32 = 6;

const EACCES_LOCAL: isize = -13;
const ENAMETOOLONG_LOCAL: isize = -36;

// ---------------------------------------------------------------------------
// transaction arena
//
// `Pkg` carries the whole installed file list (4096 entries in the v2
// storage shape), which is larger than the 2 MiB native user stack once the
// installed record and a manifest buffer are also live.  Allocate it from a
// demand-zero mapping instead.  `ArenaMark` releases everything a command
// allocated on every return path; there is no per-file heap and no libc.
// ---------------------------------------------------------------------------

static mut PKG_ARENA_BASE: usize = 0;
static mut PKG_ARENA_CUR: usize = 0;
static mut PKG_ARENA_END: usize = 0;

fn pkg_arena_alloc(size: usize, align: usize) -> *mut u8 {
    unsafe {
        if PKG_ARENA_BASE == 0 {
            let r = mmap_lazy(PKG_ARENA_SIZE, PROT_READ | PROT_WRITE);
            if r <= 0 {
                eprintln!("pkg: cannot map the transaction arena");
                exit(EXIT_DB as usize);
            }
            PKG_ARENA_BASE = r as usize;
            PKG_ARENA_CUR = PKG_ARENA_BASE;
            PKG_ARENA_END = PKG_ARENA_BASE + PKG_ARENA_SIZE;
        }
        let a = align.max(8);
        let p = (PKG_ARENA_CUR + a - 1) & !(a - 1);
        if p.checked_add(size).map_or(true, |e| e > PKG_ARENA_END) {
            eprintln!("pkg: transaction arena exhausted ({} bytes)", Dec(size as i64));
            exit(EXIT_DB as usize);
        }
        PKG_ARENA_CUR = p + size;
        p as *mut u8
    }
}

struct ArenaMark(usize);

impl ArenaMark {
    fn new() -> Self {
        unsafe { ArenaMark(PKG_ARENA_CUR) }
    }
}

impl Drop for ArenaMark {
    fn drop(&mut self) {
        unsafe {
            if PKG_ARENA_BASE != 0 && self.0 >= PKG_ARENA_BASE {
                PKG_ARENA_CUR = self.0;
            }
        }
    }
}

/// A zeroed `Pkg`.  Zero is the empty record: every length/count is 0, every
/// path/size/CRC is 0, and no empty relation slot is read.  Constructing it
/// in place avoids a ~1.2 MiB stack temporary.
fn new_pkg() -> &'static mut Pkg {
    let p = pkg_arena_alloc(core::mem::size_of::<Pkg>(), 16) as *mut Pkg;
    unsafe {
        core::ptr::write_bytes(p as *mut u8, 0, core::mem::size_of::<Pkg>());
        &mut *p
    }
}

fn arena_bytes(size: usize) -> &'static mut [u8] {
    let p = pkg_arena_alloc(size, 8);
    unsafe { core::slice::from_raw_parts_mut(p, size) }
}

/// Reset a record in place without constructing a large stack temporary.
fn pkg_reset(pkg: &mut Pkg) {
    unsafe {
        core::ptr::write_bytes(pkg as *mut Pkg as *mut u8, 0, core::mem::size_of::<Pkg>());
    }
}

// ---------------------------------------------------------------------------
// small byte helpers
// ---------------------------------------------------------------------------

fn bstarts(a: &[u8], b: &[u8]) -> bool {
    a.len() >= b.len() && &a[..b.len()] == b
}

fn as_str(b: &[u8]) -> &str {
    core::str::from_utf8(b).unwrap_or("?")
}

fn is_name_byte(c: u8) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'.' || c == b'_' || c == b'+' || c == b'-'
}

fn is_version_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'.' || c == b'_' || c == b'+' || c == b'-'
}

fn is_path_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'.' || c == b'_' || c == b'+' || c == b'-' || c == b'/'
}

fn valid_pkg_name(b: &[u8]) -> bool {
    if b.is_empty() || b.len() > MAX_NAME {
        return false;
    }
    if !(b[0].is_ascii_lowercase() || b[0].is_ascii_digit()) {
        return false;
    }
    b.iter().all(|&c| is_name_byte(c))
}

fn valid_version(b: &[u8]) -> bool {
    if b.is_empty() || b.len() > MAX_VERSION {
        return false;
    }
    b.iter().all(|&c| is_version_byte(c))
}

fn valid_desc(b: &[u8]) -> bool {
    b.len() <= MAX_DESC && b.iter().all(|&c| (0x20..=0x7e).contains(&c))
}

/// A package path is relative, printable ASCII, at most MAX_PATH bytes, with
/// no empty/"."/".." component and no component longer than `max_component`.
/// This deliberately excludes spaces so the manifest stays line-oriented.
fn valid_rel_path_limit(b: &[u8], max_component: usize) -> bool {
    if b.is_empty() || b.len() > MAX_PATH || b[0] == b'/' || b[b.len() - 1] == b'/' {
        return false;
    }
    for comp in b.split(|&c| c == b'/') {
        if comp.is_empty() || comp == b"." || comp == b".." || comp.len() > max_component {
            return false;
        }
        if !comp.iter().all(|&c| is_path_byte(c)) {
            return false;
        }
    }
    true
}

/// Internal/database form: the filesystem maximum.  Package-format parses use
/// `valid_rel_path_limit` with the format's own bound.
fn valid_rel_path(b: &[u8]) -> bool {
    valid_rel_path_limit(b, MAX_COMPONENT)
}

/// Never let a package forge the package database.
fn reserved_rel_path(b: &[u8]) -> bool {
    b == b"var/lib/pkg" || bstarts(b, b"var/lib/pkg/")
}

fn valid_root_path(b: &[u8]) -> bool {
    if b.is_empty() || b.len() > MAX_PATH || b[0] != b'/' {
        return false;
    }
    let trimmed = if b.len() > 1 {
        let mut n = b.len();
        while n > 1 && b[n - 1] == b'/' {
            n -= 1;
        }
        &b[..n]
    } else {
        b
    };
    if trimmed == b"/" {
        return true;
    }
    for comp in trimmed[1..].split(|&c| c == b'/') {
        if comp.is_empty() || comp == b"." || comp == b".." || comp.len() > MAX_COMPONENT {
            return false;
        }
        if !comp.iter().all(|&c| is_path_byte(c)) {
            return false;
        }
    }
    true
}

fn parse_dec(b: &[u8]) -> Option<u64> {
    if b.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((c - b'0') as u64)?;
    }
    Some(v)
}

fn parse_oct(b: &[u8]) -> Option<u32> {
    if b.is_empty() {
        return None;
    }
    let mut v = 0u32;
    for &c in b {
        if !(b'0'..=b'7').contains(&c) {
            return None;
        }
        v = v.checked_mul(8)?.checked_add((c - b'0') as u32)?;
    }
    Some(v)
}

fn hex_val(c: u8) -> Option<u32> {
    match c {
        b'0'..=b'9' => Some((c - b'0') as u32),
        b'a'..=b'f' => Some((c - b'a' + 10) as u32),
        b'A'..=b'F' => Some((c - b'A' + 10) as u32),
        _ => None,
    }
}

fn parse_hex8(b: &[u8]) -> Option<u32> {
    if b.len() != 8 {
        return None;
    }
    let mut v = 0u32;
    for &c in b {
        v = (v << 4) | hex_val(c)?;
    }
    Some(v)
}

fn copy_into(dst: &mut [u8], src: &[u8]) -> usize {
    let n = src.len().min(dst.len());
    dst[..n].copy_from_slice(&src[..n]);
    n
}

// ---------------------------------------------------------------------------
// version ordering
// ---------------------------------------------------------------------------
//
// Versions are the opaque byte strings carried by the package format.  The
// package manager needs a total order for --upgrade/--downgrade/--reinstall,
// so `version_cmp` defines one and docs/USERLAND.md specifies exactly the same
// rule:
//
//   * split both strings into maximal runs of ASCII digits and maximal runs
//     of non-digits;
//   * compare aligned numeric runs by numeric value (leading zeroes ignored,
//     a longer significant run wins);
//   * compare aligned non-numeric runs bytewise;
//   * when one run is numeric and the other is not, the numeric run is
//     greater;
//   * an exhausted version sorts before a version with more runs.
//
// This makes 1.0.10 > 1.0.9, 1.0.0 > 1.0, and 1.0.0a > 1.0.0.  It is not
// dpkg/rpm version semantics: there are no epochs, revisions, `~` or
// distribution-specific special cases, and the `.fpkg` grammar does not
// allow those characters anyway.

fn num_run_cmp(a: &[u8], b: &[u8]) -> core::cmp::Ordering {
    let mut ai = 0usize;
    while ai + 1 < a.len() && a[ai] == b'0' {
        ai += 1;
    }
    let mut bi = 0usize;
    while bi + 1 < b.len() && b[bi] == b'0' {
        bi += 1;
    }
    let an = &a[ai..];
    let bn = &b[bi..];
    if an.len() != bn.len() {
        return an.len().cmp(&bn.len());
    }
    an.cmp(bn)
}

fn version_cmp(a: &[u8], b: &[u8]) -> core::cmp::Ordering {
    use core::cmp::Ordering;
    let mut ia = 0usize;
    let mut ib = 0usize;
    while ia < a.len() || ib < b.len() {
        if ia >= a.len() {
            return Ordering::Less;
        }
        if ib >= b.len() {
            return Ordering::Greater;
        }
        let na = a[ia].is_ascii_digit();
        let nb = b[ib].is_ascii_digit();
        let sa = ia;
        while ia < a.len() && a[ia].is_ascii_digit() == na {
            ia += 1;
        }
        let sb = ib;
        while ib < b.len() && b[ib].is_ascii_digit() == nb {
            ib += 1;
        }
        let ra = &a[sa..ia];
        let rb = &b[sb..ib];
        let ord = match (na, nb) {
            (true, true) => num_run_cmp(ra, rb),
            (false, false) => ra.cmp(rb),
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

// ---------------------------------------------------------------------------
// explicit install/remove mode and test fault injection
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Fresh,
    Upgrade,
    Reinstall,
    Downgrade,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    /// Fail after N backups were copied.
    Backup(usize),
    /// Fail after N new files were committed.
    Install(usize),
    /// Fail immediately before the new manifest replaces the old one.
    Manifest,
    /// Fail after N files were unlinked during removal.
    Unlink(usize),
    /// Fail immediately before the manifest is removed.
    RemoveManifest,
}

fn parse_fault(b: &[u8]) -> Option<Fault> {
    let (name, n) = match b.iter().position(|&c| c == b':') {
        Some(p) => (&b[..p], parse_dec(&b[p + 1..])? as usize),
        None => (b, 0),
    };
    match name {
        b"backup" => Some(Fault::Backup(n)),
        b"install" => Some(Fault::Install(n)),
        b"manifest" => Some(Fault::Manifest),
        b"unlink" => Some(Fault::Unlink(n)),
        b"remove-manifest" => Some(Fault::RemoveManifest),
        _ => None,
    }
}

fn fault_hit(f: Fault, point: Fault, _n: usize) -> bool {
    match (f, point) {
        (Fault::Backup(want), Fault::Backup(now)) => now >= want.max(1),
        (Fault::Install(want), Fault::Install(now)) => now >= want.max(1),
        (Fault::Unlink(want), Fault::Unlink(now)) => now >= want.max(1),
        (Fault::Manifest, Fault::Manifest) => true,
        (Fault::RemoveManifest, Fault::RemoveManifest) => true,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// fixed path builder
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Path {
    b: [u8; PATH_BUF],
    n: usize,
}

impl Path {
    fn new() -> Self {
        Path {
            b: [0; PATH_BUF],
            n: 0,
        }
    }

    fn from_bytes(v: &[u8]) -> Option<Self> {
        if v.len() >= PATH_BUF {
            return None;
        }
        let mut p = Path::new();
        p.b[..v.len()].copy_from_slice(v);
        p.n = v.len();
        Some(p)
    }

    fn push(&mut self, v: &[u8]) -> bool {
        if self.n + v.len() >= PATH_BUF {
            return false;
        }
        self.b[self.n..self.n + v.len()].copy_from_slice(v);
        self.n += v.len();
        true
    }

    fn push_byte(&mut self, c: u8) -> bool {
        if self.n + 1 >= PATH_BUF {
            return false;
        }
        self.b[self.n] = c;
        self.n += 1;
        true
    }

    fn push_dec(&mut self, mut v: u64) -> bool {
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
        self.push(&tmp[i..])
    }

    fn as_bytes(&self) -> &[u8] {
        &self.b[..self.n]
    }

    fn clear(&mut self) {
        self.n = 0;
    }

}

/// Create every missing component one at a time.  The kernel's recursive
/// `mkdir` path is not used here: a multi-level missing path on FFS2 can
/// recurse through the VFS without returning.  The native `mkdir` program
/// already creates prefixes explicitly for the same reason.
fn mkdir_p(path: &Path) -> Result<(), &'static str> {
    let b = path.as_bytes();
    if b.is_empty() || b[0] != b'/' {
        return Err("not an absolute path");
    }
    let mut prefix = Path::new();
    prefix.push(b"/");
    let mut start = 1usize;
    let mut i = 1usize;
    while i <= b.len() {
        if i == b.len() || b[i] == b'/' {
            if i > start {
                if prefix.n > 1 && !prefix.push(b"/") {
                    return Err("path too long");
                }
                if !prefix.push(&b[start..i]) {
                    return Err("path too long");
                }
                if !path_is_dir(prefix.as_bytes()) {
                    let r = mkdir(prefix.as_bytes());
                    if r < 0 && !path_is_dir(prefix.as_bytes()) {
                        return Err("cannot create directory");
                    }
                }
            }
            start = i + 1;
        }
        i += 1;
    }
    Ok(())
}

fn join_path(root: &Path, rel: &[u8], out: &mut Path) -> bool {
    out.clear();
    if root.n == 1 && root.b[0] == b'/' {
        out.push(b"/") && out.push(rel)
    } else {
        out.push(root.as_bytes()) && out.push(b"/") && out.push(rel)
    }
}

fn parent_path(full: &Path, out: &mut Path) -> bool {
    let b = full.as_bytes();
    let Some(pos) = b.iter().rposition(|&c| c == b'/') else {
        return false;
    };
    out.clear();
    if pos == 0 {
        out.push(b"/")
    } else {
        out.push(&b[..pos])
    }
}

// ---------------------------------------------------------------------------
// package / manifest records
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Rel {
    name: [u8; MAX_NAME],
    name_len: usize,
    op: u8,
    version: [u8; MAX_VERSION],
    version_len: usize,
}

const REL_EMPTY: Rel = Rel {
    name: [0; MAX_NAME],
    name_len: 0,
    op: REL_ANY,
    version: [0; MAX_VERSION],
    version_len: 0,
};

impl Rel {
    fn name_bytes(&self) -> &[u8] {
        &self.name[..self.name_len]
    }
    fn version_bytes(&self) -> &[u8] {
        &self.version[..self.version_len]
    }
}

fn parse_rel_op(b: &[u8]) -> Option<u8> {
    match b {
        b">=" => Some(REL_GE),
        b">" => Some(REL_GT),
        b"=" => Some(REL_EQ),
        b"<" => Some(REL_LT),
        b"<=" => Some(REL_LE),
        _ => None,
    }
}

fn rel_op_bytes(op: u8) -> &'static [u8] {
    match op {
        REL_GE => b">=",
        REL_GT => b">",
        REL_EQ => b"=",
        REL_LT => b"<",
        REL_LE => b"<=",
        _ => b"",
    }
}

#[derive(Clone, Copy)]
struct Entry {
    path: [u8; MAX_PATH],
    path_len: usize,
    mode: u32,
    size: u64,
    crc: u32,
    existed: bool,
}

const ENTRY_EMPTY: Entry = Entry {
    path: [0; MAX_PATH],
    path_len: 0,
    mode: 0,
    size: 0,
    crc: 0,
    existed: false,
};

#[derive(Clone, Copy)]
struct DirRec {
    path: [u8; MAX_PATH],
    path_len: usize,
}

const DIR_EMPTY: DirRec = DirRec {
    path: [0; MAX_PATH],
    path_len: 0,
};

struct Pkg {
    /// Wire format of the record: 1 for `FERRPKG1`/legacy manifests, 2 for
    /// `FERRPKG2`.  Written as a `format` manifest line only for v2.
    format: u32,
    name: [u8; MAX_NAME],
    name_len: usize,
    version: [u8; MAX_VERSION],
    version_len: usize,
    desc: [u8; MAX_DESC],
    desc_len: usize,
    deps: [Rel; MAX_RELS],
    dep_count: usize,
    provides: [Rel; MAX_RELS],
    provide_count: usize,
    conflicts: [Rel; MAX_RELS],
    conflict_count: usize,
    replaces: [Rel; MAX_RELS],
    replace_count: usize,
    entries: [Entry; MAX_ENTRIES],
    entry_count: usize,
    dirs: [DirRec; MAX_DIRS],
    dir_count: usize,
    total_size: u64,
}

impl Pkg {
    fn name_bytes(&self) -> &[u8] {
        &self.name[..self.name_len]
    }

    fn version_bytes(&self) -> &[u8] {
        &self.version[..self.version_len]
    }

    fn desc_bytes(&self) -> &[u8] {
        &self.desc[..self.desc_len]
    }

    fn entry_path(&self, i: usize) -> &[u8] {
        &self.entries[i].path[..self.entries[i].path_len]
    }

    fn dir_path(&self, i: usize) -> &[u8] {
        &self.dirs[i].path[..self.dirs[i].path_len]
    }
}

// ---------------------------------------------------------------------------
// CRC-32C (Castagnoli), slicing-by-8 and streaming
// ---------------------------------------------------------------------------

/// Eight 256-entry reflected tables for slicing-by-8.  The kernel and host
/// tools use the same polynomial; the tables are generated at compile time so
/// the userland stays dependency-free.  A whole-tree audit hashes ~1 GiB and
/// the old bit-at-a-time loop dominated that path under TCG.
const fn crc32c_tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ CRC32C_POLY
            } else {
                c >> 1
            };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut s = 1usize;
    while s < 8 {
        let mut i = 0usize;
        while i < 256 {
            let prev = t[s - 1][i];
            t[s][i] = (prev >> 8) ^ t[0][(prev & 0xff) as usize];
            i += 1;
        }
        s += 1;
    }
    t
}

static CRC32C_TABLES: [[u32; 256]; 8] = crc32c_tables();

struct Crc32c {
    state: u32,
}

impl Crc32c {
    fn new() -> Self {
        Crc32c { state: 0xffff_ffff }
    }

    fn update(&mut self, data: &[u8]) {
        let t = &CRC32C_TABLES;
        let mut c = self.state;
        let mut chunks = data.chunks_exact(8);
        for b in &mut chunks {
            let one = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) ^ c;
            let two = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
            c = t[7][(one & 0xff) as usize]
                ^ t[6][((one >> 8) & 0xff) as usize]
                ^ t[5][((one >> 16) & 0xff) as usize]
                ^ t[4][((one >> 24) & 0xff) as usize]
                ^ t[3][(two & 0xff) as usize]
                ^ t[2][((two >> 8) & 0xff) as usize]
                ^ t[1][((two >> 16) & 0xff) as usize]
                ^ t[0][((two >> 24) & 0xff) as usize];
        }
        for &b in chunks.remainder() {
            c = t[0][((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
        }
        self.state = c;
    }

    fn finish(&self) -> u32 {
        !self.state
    }
}

// ---------------------------------------------------------------------------
// kernel I/O helpers
// ---------------------------------------------------------------------------

fn read_full(fd: usize, buf: &mut [u8]) -> bool {
    let mut off = 0usize;
    while off < buf.len() {
        let r = read(fd, &mut buf[off..]);
        if r == EINTR {
            continue;
        }
        if r <= 0 {
            return false;
        }
        off += r as usize;
    }
    true
}

fn write_full(fd: usize, buf: &[u8]) -> bool {
    write_all(fd, buf) == buf.len()
}

fn path_exists(path: &[u8]) -> bool {
    let mut st = FsStat {
        size: 0,
        kind: 2,
        _pad: 0,
    };
    stat_ex(path, &mut st) >= 0
}

fn path_is_dir(path: &[u8]) -> bool {
    let mut st = FsStat {
        size: 0,
        kind: 2,
        _pad: 0,
    };
    stat_ex(path, &mut st) >= 0 && st.kind == 1
}

/// readlink succeeds only for symbolic links.  It is the native ABI's only
/// no-follow probe, so every parent component of an installed path is checked
/// before a write/delete.  This is a userland TOCTOU-hardened check, not an
/// openat/O_NOFOLLOW guarantee (that syscall does not exist yet).
fn is_symlink(path: &[u8]) -> bool {
    let mut tmp = [0u8; 256];
    readlink(path, &mut tmp) >= 0
}

/// Check every existing prefix of an absolute path for a symlink component.
fn no_symlink_components(path: &[u8]) -> Result<(), &'static str> {
    if path.is_empty() || path[0] != b'/' {
        return Err("not an absolute path");
    }
    let mut p = Path::new();
    let mut i = 1usize;
    while i <= path.len() {
        if i == path.len() || path[i] == b'/' {
            if p.n > 0 && is_symlink(p.as_bytes()) {
                return Err("path component is a symbolic link");
            }
        }
        if i < path.len() {
            if p.n == 0 {
                p.push(b"/");
            }
            p.push_byte(path[i]);
        }
        i += 1;
    }
    Ok(())
}

fn err_text(e: isize) -> &'static str {
    match e {
        ENOENT => "not found",
        EEXIST => "already exists",
        ENOTDIR => "not a directory",
        EISDIR => "is a directory",
        ENOSPC => "no space left on device",
        EROFS => "read-only filesystem",
        ENAMETOOLONG_LOCAL => "name too long",
        EACCES_LOCAL => "permission denied",
        ELOOP => "symbolic link in path",
        EBUSY => "busy",
        _ => "I/O error",
    }
}

fn eprint_path(prefix: &[u8], path: &[u8], suffix: &[u8]) {
    write_all(2, prefix);
    write_all(2, path);
    write_all(2, suffix);
}

// ---------------------------------------------------------------------------
// bounded package reader / parser
// ---------------------------------------------------------------------------

struct Reader {
    fd: usize,
    remaining: u64,
    bad: bool,
}

impl Reader {
    fn take(&mut self, out: &mut [u8]) -> bool {
        let n = out.len() as u64;
        if self.bad || n > self.remaining {
            self.bad = true;
            return false;
        }
        if !read_full(self.fd, out) {
            self.bad = true;
            return false;
        }
        self.remaining -= n;
        true
    }

    fn u32(&mut self) -> Result<u32, &'static str> {
        let mut b = [0u8; 4];
        if !self.take(&mut b) {
            return Err("truncated package");
        }
        Ok(u32::from_le_bytes(b))
    }

    fn u64(&mut self) -> Result<u64, &'static str> {
        let mut b = [0u8; 8];
        if !self.take(&mut b) {
            return Err("truncated package");
        }
        Ok(u64::from_le_bytes(b))
    }

    /// Read a length-prefixed byte string.  The length is checked against the
    /// caller's format limit and the bytes remaining in the file before any
    /// stack buffer is touched.
    fn bytes(&mut self, max: usize, out: &mut [u8]) -> Result<usize, &'static str> {
        let n = self.u32()? as usize;
        if n > max || n > out.len() {
            return Err("field length exceeds format limit");
        }
        if n as u64 > self.remaining {
            return Err("truncated package");
        }
        if !self.take(&mut out[..n]) {
            return Err("truncated package");
        }
        Ok(n)
    }

    /// Copy/check one payload.  `stage` is `-1` during the validation pass.
    fn payload(
        &mut self,
        size: u64,
        crc: u32,
        stage: isize,
        stage_path: &[u8],
    ) -> Result<(), &'static str> {
        if size > self.remaining {
            return Err("truncated package payload");
        }
        let sfd = if stage >= 0 {
            let fd = open(stage_path, O_WRONLY | O_CREAT | O_TRUNC);
            if fd < 0 {
                eprint_path(b"pkg: cannot create staging file ", stage_path, b"\n");
                return Err("staging write failed");
            }
            fd as usize
        } else {
            usize::MAX
        };
        let mut left = size;
        let mut crc_state = Crc32c::new();
        // FFS2 commits one COW metadata transaction per write.  A 4 MiB
        // staging chunk keeps the 124 MiB base package at ~31 commits
        // instead of ~2,000; the buffer lives in .bss because the user stack
        // is 2 MiB.
        static mut PAYLOAD_BUF: [u8; 4 * 1024 * 1024] =
            [0u8; 4 * 1024 * 1024];
        let buf: &mut [u8] = unsafe { &mut *core::ptr::addr_of_mut!(PAYLOAD_BUF) };
        while left > 0 {
            let take = core::cmp::min(left, buf.len() as u64) as usize;
            if !self.take(&mut buf[..take]) {
                if sfd != usize::MAX {
                    close(sfd);
                }
                return Err("truncated package payload");
            }
            crc_state.update(&buf[..take]);
            if sfd != usize::MAX && !write_full(sfd, &buf[..take]) {
                close(sfd);
                return Err("staging write failed");
            }
            left -= take as u64;
        }
        if sfd != usize::MAX && close(sfd) < 0 {
            return Err("staging close failed");
        }
        if crc_state.finish() != crc {
            return Err("payload CRC32C mismatch");
        }
        Ok(())
    }
}

fn parse_package(
    file: &[u8],
    pkg: &mut Pkg,
    stage_dir: Option<&[u8]>,
    pid: usize,
) -> Result<(), &'static str> {
    pkg.name_len = 0;
    pkg.version_len = 0;
    pkg.desc_len = 0;
    pkg.dep_count = 0;
    pkg.provide_count = 0;
    pkg.conflict_count = 0;
    pkg.replace_count = 0;
    pkg.entry_count = 0;
    pkg.dir_count = 0;
    pkg.total_size = 0;
    let fd = open(file, O_RDONLY);
    if fd < 0 {
        return Err("cannot open package");
    }
    let fd = fd as usize;
    let mut st = FsStat {
        size: 0,
        kind: 2,
        _pad: 0,
    };
    if fstat(fd, &mut st) < 0 {
        close(fd);
        return Err("cannot stat package");
    }
    if st.kind != 0 || st.size < 32 || st.size > MAX_PACKAGE_FILE {
        close(fd);
        return Err("package size out of bounds");
    }
    let mut rd = Reader {
        fd,
        remaining: st.size,
        bad: false,
    };

    let mut magic = [0u8; 8];
    if !rd.take(&mut magic) {
        close(fd);
        return Err("bad package magic");
    }
    let (format, max_entries, max_component, max_entry_size, max_total, max_file) =
        if magic == *PKG_MAGIC {
            if rd.u32()? != 1 {
                close(fd);
                return Err("unsupported package format version");
            }
            (
                1u32,
                V1_MAX_ENTRIES,
                V1_MAX_COMPONENT,
                V1_MAX_ENTRY_SIZE,
                V1_MAX_TOTAL_SIZE,
                V1_MAX_PACKAGE_FILE,
            )
        } else if magic == *PKG_MAGIC2 {
            if rd.u32()? != 2 {
                close(fd);
                return Err("unsupported package format version");
            }
            (
                2u32,
                MAX_ENTRIES,
                MAX_COMPONENT,
                V2_MAX_ENTRY_SIZE,
                V2_MAX_TOTAL_SIZE,
                V2_MAX_PACKAGE_FILE,
            )
        } else {
            close(fd);
            return Err("bad package magic");
        };
    if st.size > max_file {
        close(fd);
        return Err("package size out of bounds");
    }
    if rd.u32()? != 0 {
        close(fd);
        return Err("unsupported package flags");
    }
    pkg.format = format;

    pkg.name_len = rd.bytes(MAX_NAME, &mut pkg.name)?;
    if !valid_pkg_name(&pkg.name[..pkg.name_len]) {
        close(fd);
        return Err("invalid package name");
    }
    pkg.version_len = rd.bytes(MAX_VERSION, &mut pkg.version)?;
    if !valid_version(&pkg.version[..pkg.version_len]) {
        close(fd);
        return Err("invalid package version");
    }
    pkg.desc_len = rd.bytes(MAX_DESC, &mut pkg.desc)?;
    if !valid_desc(&pkg.desc[..pkg.desc_len]) {
        close(fd);
        return Err("invalid package description");
    }

    pkg.dep_count = rd.u32()? as usize;
    if pkg.dep_count > MAX_DEPS {
        close(fd);
        return Err("too many dependencies");
    }
    for i in 0..pkg.dep_count {
        let mut rel = REL_EMPTY;
        let n = rd.bytes(MAX_NAME, &mut rel.name)?;
        if !valid_pkg_name(&rel.name[..n]) {
            close(fd);
            return Err("invalid dependency name");
        }
        rel.name_len = n;
        pkg.deps[i] = rel;
    }

    pkg.entry_count = rd.u32()? as usize;
    if pkg.entry_count > max_entries {
        close(fd);
        return Err("too many entries");
    }
    pkg.total_size = 0;
    for i in 0..pkg.entry_count {
        let mut pathbuf = [0u8; MAX_PATH];
        let plen = rd.bytes(MAX_PATH, &mut pathbuf)?;
        if !valid_rel_path_limit(&pathbuf[..plen], max_component) {
            close(fd);
            return Err("unsafe or invalid entry path");
        }
        if reserved_rel_path(&pathbuf[..plen]) {
            close(fd);
            return Err("entry path is inside the package database");
        }
        for j in 0..i {
            if pkg.entries[j].path_len == plen
                && pkg.entries[j].path[..plen] == pathbuf[..plen]
            {
                close(fd);
                return Err("duplicate entry path");
            }
        }
        let mode = rd.u32()?;
        if mode > 0o777 {
            close(fd);
            return Err("mode has non-permission bits");
        }
        let size = rd.u64()?;
        if size > max_entry_size {
            close(fd);
            return Err("entry size exceeds limit");
        }
        pkg.total_size = match pkg.total_size.checked_add(size) {
            Some(v) if v <= max_total => v,
            _ => {
                close(fd);
                return Err("total package payload exceeds limit");
            }
        };
        let crc = rd.u32()?;
        let existed = pkg.entries[i].existed;
        pkg.entries[i] = Entry {
            path: pathbuf,
            path_len: plen,
            mode,
            size,
            crc,
            existed,
        };

        let mut stage_path = Path::new();
        if let Some(dir) = stage_dir {
            stage_path = Path::from_bytes(dir).ok_or("staging path too long")?;
            if !stage_path.push(b"/f") || !stage_path.push_dec(i as u64) {
                close(fd);
                return Err("staging path too long");
            }
        }
        let _ = pid;
        if let Err(e) = rd.payload(
            size,
            crc,
            if stage_dir.is_some() { 0 } else { -1 },
            stage_path.as_bytes(),
        ) {
            close(fd);
            return Err(e);
        }
    }

    let mut trailer = [0u8; 4];
    if !rd.take(&mut trailer) || trailer != *PKG_TRAILER {
        close(fd);
        return Err("missing package trailer");
    }
    if rd.remaining != 0 {
        close(fd);
        return Err("trailing bytes after package trailer");
    }
    close(fd);
    Ok(())
}

// ---------------------------------------------------------------------------
// manifest read/write
// ---------------------------------------------------------------------------

fn db_dir(root: &Path, out: &mut Path) -> bool {
    join_path(root, b"var/lib/pkg", out)
}

fn manifest_path(root: &Path, name: &[u8], out: &mut Path) -> bool {
    let mut db = Path::new();
    if !db_dir(root, &mut db) || !join_path(&db, name, out) {
        return false;
    }
    out.push(b".manifest")
}

/// One install/remove transaction lives in `<root>/var/lib/pkg/.txn-<pid>/`.
/// `f<N>` are staged new payloads, `b<N>` backups of replaced new entries,
/// `o<N>` backups of obsolete old entries, `manifest` is the pending new
/// manifest and `old.manifest` is a copy of the manifest being replaced.
fn txn_dir_path(root: &Path, pid: usize, out: &mut Path) -> bool {
    let mut db = Path::new();
    if !db_dir(root, &mut db) {
        return false;
    }
    out.clear();
    out.push(db.as_bytes()) && out.push(b"/.txn-") && out.push_dec(pid as u64)
}

fn txn_path(txn: &Path, prefix: &[u8], idx: usize, out: &mut Path) -> bool {
    out.clear();
    out.push(txn.as_bytes())
        && out.push(b"/")
        && out.push(prefix)
        && out.push_dec(idx as u64)
}

fn txn_named(txn: &Path, name: &[u8], out: &mut Path) -> bool {
    out.clear();
    out.push(txn.as_bytes()) && out.push(b"/") && out.push(name)
}

// ---------------------------------------------------------------------------
// manifest text buffer
// ---------------------------------------------------------------------------

struct Buf<'a> {
    d: &'a mut [u8],
    n: usize,
    full: bool,
}

impl<'a> Buf<'a> {
    fn new(d: &'a mut [u8]) -> Self {
        Buf { d, n: 0, full: false }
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
            let d = (x & 0xf) as u8;
            tmp[i] = if d < 10 { b'0' + d } else { b'a' + (d - 10) };
            x >>= 4;
        }
        self.push(&tmp);
    }
}

fn write_buf_file(path: &[u8], data: &[u8]) -> Result<(), &'static str> {
    let fd = open(path, O_WRONLY | O_CREAT | O_TRUNC);
    if fd < 0 {
        return Err("cannot create manifest");
    }
    let fd = fd as usize;
    if !write_full(fd, data) {
        close(fd);
        return Err("cannot write manifest");
    }
    if close(fd) < 0 {
        return Err("cannot close manifest");
    }
    Ok(())
}

fn write_rel_line(b: &mut Buf, prefix: &[u8], rel: &Rel) {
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

fn write_manifest(pkg: &Pkg, path: &[u8]) -> Result<(), &'static str> {
    let cap = if pkg.format >= 2 { V2_MANIFEST_MAX } else { V1_MANIFEST_MAX };
    let mut b = Buf::new(arena_bytes(cap));
    b.push(MANIFEST_MAGIC);
    b.byte(b'\n');
    if pkg.format >= 2 {
        b.push(b"format 2\n");
    }
    b.push(b"name ");
    b.push(pkg.name_bytes());
    b.byte(b'\n');
    b.push(b"version ");
    b.push(pkg.version_bytes());
    b.byte(b'\n');
    b.push(b"description ");
    b.push(pkg.desc_bytes());
    b.byte(b'\n');
    b.push(b"files ");
    b.dec(pkg.entry_count as u64);
    b.byte(b'\n');
    b.push(b"dirs ");
    b.dec(pkg.dir_count as u64);
    b.byte(b'\n');
    b.push(b"deps ");
    b.dec(pkg.dep_count as u64);
    b.byte(b'\n');
    for i in 0..pkg.dep_count {
        write_rel_line(&mut b, b"dep ", &pkg.deps[i]);
    }
    if pkg.provide_count > 0 {
        b.push(b"provides ");
        b.dec(pkg.provide_count as u64);
        b.byte(b'\n');
        for i in 0..pkg.provide_count {
            write_rel_line(&mut b, b"provide ", &pkg.provides[i]);
        }
    }
    if pkg.conflict_count > 0 {
        b.push(b"conflicts ");
        b.dec(pkg.conflict_count as u64);
        b.byte(b'\n');
        for i in 0..pkg.conflict_count {
            write_rel_line(&mut b, b"conflict ", &pkg.conflicts[i]);
        }
    }
    if pkg.replace_count > 0 {
        b.push(b"replaces ");
        b.dec(pkg.replace_count as u64);
        b.byte(b'\n');
        for i in 0..pkg.replace_count {
            write_rel_line(&mut b, b"replace ", &pkg.replaces[i]);
        }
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
        b.push(&e.path[..e.path_len]);
        b.byte(b'\n');
    }
    for i in 0..pkg.dir_count {
        b.push(b"dir ");
        b.push(&pkg.dirs[i].path[..pkg.dirs[i].path_len]);
        b.byte(b'\n');
    }
    if b.full {
        return Err("manifest exceeds size limit");
    }
    write_buf_file(path, &b.d[..b.n])
}

fn split_fields<'a>(line: &'a [u8], max: usize, out: &mut [&'a [u8]; 5]) -> usize {
    let mut n = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i <= line.len() {
        if i == line.len() || line[i] == b' ' {
            if n < max {
                out[n] = &line[start..i];
                n += 1;
            }
            start = i + 1;
        }
        i += 1;
    }
    n
}

fn parse_manifest_rel(f: &[&[u8]; 5], nf: usize) -> Result<Rel, &'static str> {
    if nf != 2 && nf != 4 {
        return Err("bad manifest relation");
    }
    if !valid_pkg_name(f[1]) {
        return Err("bad manifest relation name");
    }
    let mut rel = REL_EMPTY;
    rel.name_len = copy_into(&mut rel.name, f[1]);
    if nf == 4 {
        let op = parse_rel_op(f[2]).ok_or("bad manifest relation operator")?;
        if !valid_version(f[3]) {
            return Err("bad manifest relation version");
        }
        rel.op = op;
        rel.version_len = copy_into(&mut rel.version, f[3]);
    }
    Ok(rel)
}

fn read_manifest(path: &[u8], pkg: &mut Pkg) -> Result<(), &'static str> {
    pkg.name_len = 0;
    pkg.version_len = 0;
    pkg.desc_len = 0;
    pkg.dep_count = 0;
    pkg.provide_count = 0;
    pkg.conflict_count = 0;
    pkg.replace_count = 0;
    pkg.entry_count = 0;
    pkg.dir_count = 0;
    pkg.total_size = 0;
    pkg.format = 1;
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return Err("cannot open manifest");
    }
    let fd = fd as usize;
    let mut st = FsStat {
        size: 0,
        kind: 2,
        _pad: 0,
    };
    if fstat(fd, &mut st) < 0 || st.kind != 0 || st.size == 0 || st.size as usize > MANIFEST_MAX {
        close(fd);
        return Err("manifest size out of bounds");
    }
    let n = st.size as usize;
    let data = arena_bytes(n);
    if !read_full(fd, data) {
        close(fd);
        return Err("truncated manifest");
    }
    close(fd);

    let mut off = 0usize;
    let mut line_no = 0usize;
    let mut seen_magic = false;
    let mut seen_name = false;
    let mut seen_version = false;
    let mut seen_desc = false;
    let mut declared_files: Option<usize> = None;
    let mut declared_dirs: Option<usize> = None;
    let mut declared_deps: Option<usize> = None;
    let mut declared_provides: Option<usize> = None;
    let mut declared_conflicts: Option<usize> = None;
    let mut declared_replaces: Option<usize> = None;
    let mut seen_format = false;
    let mut first = true;
    pkg.total_size = 0;
    while off < n {
        let start = off;
        while off < n && data[off] != b'\n' {
            off += 1;
        }
        let mut line = &data[start..off];
        if off < n {
            off += 1;
        }
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        if first {
            first = false;
            if line != MANIFEST_MAGIC {
                return Err("bad manifest magic");
            }
            seen_magic = true;
            line_no += 1;
            continue;
        }
        if line.is_empty() {
            line_no += 1;
            continue;
        }
        let mut f = [&[][..]; 5];
        let nf = split_fields(line, 5, &mut f);
        if nf == 0 {
            line_no += 1;
            continue;
        }
        if f[0] == b"format" {
            if seen_format || nf != 2 {
                return Err("bad manifest format");
            }
            let v = parse_dec(f[1]).ok_or("bad manifest format")?;
            if v != 1 && v != 2 {
                return Err("unsupported manifest format");
            }
            pkg.format = v as u32;
            seen_format = true;
        } else if f[0] == b"name" {
            if seen_name || nf != 2 || !valid_pkg_name(f[1]) {
                return Err("bad manifest name");
            }
            pkg.name_len = copy_into(&mut pkg.name, f[1]);
            seen_name = true;
        } else if f[0] == b"version" {
            if seen_version || nf != 2 || !valid_version(f[1]) {
                return Err("bad manifest version");
            }
            pkg.version_len = copy_into(&mut pkg.version, f[1]);
            seen_version = true;
        } else if f[0] == b"description" {
            if seen_desc || nf < 2 {
                return Err("bad manifest description");
            }
            // The description can contain spaces; re-slice after the prefix.
            let desc = &line[b"description ".len()..];
            if !valid_desc(desc) {
                return Err("bad manifest description");
            }
            pkg.desc_len = copy_into(&mut pkg.desc, desc);
            seen_desc = true;
        } else if f[0] == b"files" {
            if declared_files.is_some() || nf != 2 {
                return Err("bad manifest file count");
            }
            let v = parse_dec(f[1]).ok_or("bad manifest file count")? as usize;
            if v > MAX_FILES_IN_MANIFEST {
                return Err("too many manifest files");
            }
            declared_files = Some(v);
        } else if f[0] == b"dirs" {
            if declared_dirs.is_some() || nf != 2 {
                return Err("bad manifest dir count");
            }
            let v = parse_dec(f[1]).ok_or("bad manifest dir count")? as usize;
            if v > MAX_DIRS {
                return Err("too many manifest dirs");
            }
            declared_dirs = Some(v);
        } else if f[0] == b"deps" {
            if declared_deps.is_some() || nf != 2 {
                return Err("bad manifest dep count");
            }
            let v = parse_dec(f[1]).ok_or("bad manifest dep count")? as usize;
            if v > MAX_DEPS {
                return Err("too many manifest deps");
            }
            declared_deps = Some(v);
        } else if f[0] == b"provides" {
            if declared_provides.is_some() || nf != 2 {
                return Err("bad manifest provide count");
            }
            let v = parse_dec(f[1]).ok_or("bad manifest provide count")? as usize;
            if v > MAX_RELS {
                return Err("too many manifest provides");
            }
            declared_provides = Some(v);
        } else if f[0] == b"conflicts" {
            if declared_conflicts.is_some() || nf != 2 {
                return Err("bad manifest conflict count");
            }
            let v = parse_dec(f[1]).ok_or("bad manifest conflict count")? as usize;
            if v > MAX_RELS {
                return Err("too many manifest conflicts");
            }
            declared_conflicts = Some(v);
        } else if f[0] == b"replaces" {
            if declared_replaces.is_some() || nf != 2 {
                return Err("bad manifest replace count");
            }
            let v = parse_dec(f[1]).ok_or("bad manifest replace count")? as usize;
            if v > MAX_RELS {
                return Err("too many manifest replaces");
            }
            declared_replaces = Some(v);
        } else if f[0] == b"dep" {
            if pkg.dep_count >= MAX_DEPS {
                return Err("too many manifest deps");
            }
            pkg.deps[pkg.dep_count] = parse_manifest_rel(&f, nf)?;
            pkg.dep_count += 1;
        } else if f[0] == b"provide" {
            if pkg.provide_count >= MAX_RELS {
                return Err("too many manifest provides");
            }
            pkg.provides[pkg.provide_count] = parse_manifest_rel(&f, nf)?;
            pkg.provide_count += 1;
        } else if f[0] == b"conflict" {
            if pkg.conflict_count >= MAX_RELS {
                return Err("too many manifest conflicts");
            }
            pkg.conflicts[pkg.conflict_count] = parse_manifest_rel(&f, nf)?;
            pkg.conflict_count += 1;
        } else if f[0] == b"replace" {
            if pkg.replace_count >= MAX_RELS {
                return Err("too many manifest replaces");
            }
            pkg.replaces[pkg.replace_count] = parse_manifest_rel(&f, nf)?;
            pkg.replace_count += 1;
        } else if f[0] == b"file" {
            if nf != 5 || pkg.entry_count >= MAX_ENTRIES {
                return Err("bad manifest file line");
            }
            let mode = parse_oct(f[1]).ok_or("bad manifest mode")?;
            if mode > 0o777 {
                return Err("bad manifest mode");
            }
            let size = parse_dec(f[2]).ok_or("bad manifest size")?;
            if size > MAX_ENTRY_SIZE {
                return Err("manifest entry too large");
            }
            pkg.total_size = match pkg.total_size.checked_add(size) {
                Some(v) if v <= MAX_TOTAL_SIZE => v,
                _ => return Err("manifest total too large"),
            };
            let crc = parse_hex8(f[3]).ok_or("bad manifest crc")?;
            if !valid_rel_path_limit(f[4], MAX_COMPONENT) || reserved_rel_path(f[4]) {
                return Err("unsafe manifest path");
            }
            for j in 0..pkg.entry_count {
                if pkg.entries[j].path_len == f[4].len()
                    && pkg.entries[j].path[..f[4].len()] == *f[4]
                {
                    return Err("duplicate manifest path");
                }
            }
            let mut e = ENTRY_EMPTY;
            e.path_len = copy_into(&mut e.path, f[4]);
            e.mode = mode;
            e.size = size;
            e.crc = crc;
            pkg.entries[pkg.entry_count] = e;
            pkg.entry_count += 1;
        } else if f[0] == b"dir" {
            if nf != 2 || pkg.dir_count >= MAX_DIRS {
                return Err("bad manifest dir line");
            }
            if !valid_rel_path_limit(f[1], MAX_COMPONENT) || reserved_rel_path(f[1]) {
                return Err("unsafe manifest dir path");
            }
            let mut dup = false;
            for j in 0..pkg.dir_count {
                if pkg.dirs[j].path_len == f[1].len() && pkg.dirs[j].path[..f[1].len()] == *f[1] {
                    dup = true;
                }
            }
            if dup {
                return Err("duplicate manifest dir");
            }
            let mut d = DIR_EMPTY;
            d.path_len = copy_into(&mut d.path, f[1]);
            pkg.dirs[pkg.dir_count] = d;
            pkg.dir_count += 1;
        } else {
            return Err("unknown manifest line");
        }
        line_no += 1;
    }
    let _ = line_no;
    if !seen_magic || !seen_name || !seen_version || !seen_desc {
        return Err("incomplete manifest header");
    }
    if declared_files != Some(pkg.entry_count)
        || declared_dirs != Some(pkg.dir_count)
        || declared_deps != Some(pkg.dep_count)
        || declared_provides.unwrap_or(0) != pkg.provide_count
        || declared_conflicts.unwrap_or(0) != pkg.conflict_count
        || declared_replaces.unwrap_or(0) != pkg.replace_count
    {
        return Err("manifest count mismatch");
    }
    // Legacy manifests stay held to the documented v1 bounds even though the
    // parser storage is sized for v2.  A v2 manifest raises them explicitly.
    if pkg.format == 1 {
        if pkg.entry_count > V1_MAX_ENTRIES {
            return Err("too many manifest files (v1 limit 128)");
        }
        if pkg.dir_count > V1_MAX_DIRS {
            return Err("too many manifest dirs (v1 limit 128)");
        }
        if pkg.total_size > V1_MAX_TOTAL_SIZE {
            return Err("manifest total too large (v1 limit 32 MiB)");
        }
        for i in 0..pkg.entry_count {
            if pkg.entries[i].size > V1_MAX_ENTRY_SIZE {
                return Err("manifest entry too large (v1 limit 8 MiB)");
            }
            if !valid_rel_path_limit(pkg.entry_path(i), V1_MAX_COMPONENT) {
                return Err("manifest entry path exceeds the v1 component limit");
            }
        }
        for i in 0..pkg.dir_count {
            if !valid_rel_path_limit(pkg.dir_path(i), V1_MAX_COMPONENT) {
                return Err("manifest dir path exceeds the v1 component limit");
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// package database enumeration
// ---------------------------------------------------------------------------

struct Names {
    n: [[u8; 64]; MAX_PACKAGES],
    len: [usize; MAX_PACKAGES],
    count: usize,
    truncated: bool,
}

impl Names {
    fn empty() -> Self {
        Names {
            n: [[0; 64]; MAX_PACKAGES],
            len: [0; MAX_PACKAGES],
            count: 0,
            truncated: false,
        }
    }

    fn add(&mut self, name: &[u8]) -> bool {
        if self.count >= MAX_PACKAGES {
            self.truncated = true;
            return false;
        }
        let len = name.len().min(63);
        self.n[self.count][..len].copy_from_slice(&name[..len]);
        self.len[self.count] = len;
        self.count += 1;
        true
    }

    fn name(&self, i: usize) -> &[u8] {
        &self.n[i][..self.len[i]]
    }

    fn sort(&mut self) {
        let mut i = 1;
        while i < self.count {
            let mut j = i;
            while j > 0 {
                let a = &self.n[j - 1][..self.len[j - 1]];
                let b = &self.n[j][..self.len[j]];
                if a <= b {
                    break;
                }
                let tmp = self.n[j - 1];
                self.n[j - 1] = self.n[j];
                self.n[j] = tmp;
                let tl = self.len[j - 1];
                self.len[j - 1] = self.len[j];
                self.len[j] = tl;
                j -= 1;
            }
            i += 1;
        }
    }
}

fn list_manifests(root: &Path) -> Result<Names, &'static str> {
    let mut names = Names::empty();
    let mut db = Path::new();
    if !db_dir(root, &mut db) {
        return Err("database path too long");
    }
    let mut entries = [Dirent::zeroed(); MANIFEST_ENTRIES];
    let r = readdir(db.as_bytes(), &mut entries);
    if r < 0 {
        if r == ENOENT {
            return Ok(names);
        }
        return Err("cannot read package database");
    }
    let r = r as usize;
    for i in 0..r.min(MANIFEST_ENTRIES) {
        let name = entries[i].name_bytes();
        if name == b"." || name == b".." || !name.ends_with(b".manifest") {
            continue;
        }
        let stem = &name[..name.len() - b".manifest".len()];
        if !valid_pkg_name(stem) {
            continue;
        }
        names.add(stem);
    }
    if r >= MANIFEST_ENTRIES {
        names.truncated = true;
    }
    names.sort();
    Ok(names)
}

fn read_manifest_by_name(root: &Path, name: &[u8], pkg: &mut Pkg) -> Result<(), &'static str> {
    let mut p = Path::new();
    if !manifest_path(root, name, &mut p) {
        return Err("manifest path too long");
    }
    read_manifest(p.as_bytes(), pkg)
}

/// Distinguish "no such package" (6) from "the manifest exists but is
/// unreadable/corrupt" (5) for info/verify/remove.
fn manifest_failure_code(root: &Path, name: &[u8]) -> i32 {
    let mut p = Path::new();
    if manifest_path(root, name, &mut p) && path_exists(p.as_bytes()) {
        EXIT_DB
    } else {
        EXIT_NOT_INSTALLED
    }
}

fn dependent_of(root: &Path, target: &[u8], out: &mut [u8; 64]) -> Result<Option<usize>, &'static str> {
    let _mark = ArenaMark::new();
    let pkg = new_pkg();
    if !db_pkg(root, target, pkg)? {
        return Ok(None);
    }
    db_dependents(root, pkg, out)
}

/// Longest mounted filesystem whose mount point is a path prefix of `root`.
/// The native mount table already carries the filesystem's free-byte count;
/// this is the free-space precheck input, not a separate statfs syscall.
fn root_free_bytes(root: &Path) -> Option<u64> {
    const EMPTY: MountInfo = MountInfo {
        point: [0; 64],
        source: [0; 24],
        kind: 0,
        rw: 0,
        _pad: [0; 2],
        refs: 0,
        free_bytes: 0,
        total_bytes: 0,
    };
    let mut mounts_buf = [EMPTY; 16];
    let n = mounts(&mut mounts_buf);
    if n <= 0 {
        return None;
    }
    let rb = root.as_bytes();
    let mut best: Option<(usize, u64)> = None;
    for m in &mounts_buf[..(n as usize).min(mounts_buf.len())] {
        let mp = m.point_str();
        if mp.is_empty() || !bstarts(rb, mp) {
            continue;
        }
        if mp.len() != rb.len() && rb.get(mp.len()) != Some(&b'/') && mp != b"/" {
            continue;
        }
        let better = match best {
            Some((len, _)) => mp.len() >= len,
            None => true,
        };
        if better {
            best = Some((mp.len(), m.free_bytes));
        }
    }
    best.map(|(_, free)| free)
}

fn contains_ci(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > hay.len() {
        return false;
    }
    for i in 0..=hay.len() - needle.len() {
        let mut ok = true;
        for j in 0..needle.len() {
            if hay[i + j].to_ascii_lowercase() != needle[j].to_ascii_lowercase() {
                ok = false;
                break;
            }
        }
        if ok {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// install helpers
// ---------------------------------------------------------------------------

fn record_dir(pkg: &mut Pkg, rel: &[u8]) -> bool {
    for i in 0..pkg.dir_count {
        if pkg.dir_path(i) == rel {
            return true;
        }
    }
    if pkg.dir_count >= MAX_DIRS || rel.len() > MAX_PATH {
        return false;
    }
    let mut d = DIR_EMPTY;
    d.path_len = rel.len();
    d.path[..rel.len()].copy_from_slice(rel);
    pkg.dirs[pkg.dir_count] = d;
    pkg.dir_count += 1;
    true
}

/// Create every missing parent directory of `rel` below `root`, refusing a
/// symbolic link or a non-directory component.  Directories created here are
/// recorded so `pkg remove` only removes directories the install created.
fn ensure_parent_dirs(root: &Path, rel: &[u8], pkg: &mut Pkg) -> Result<(), &'static str> {
    let mut rel_prefix = Path::new();
    let comps: usize = rel.iter().filter(|&&c| c == b'/').count();
    let mut comp_idx = 0usize;
    let mut start = 0usize;
    for i in 0..=rel.len() {
        if i == rel.len() || rel[i] == b'/' {
            if comp_idx >= comps {
                break;
            }
            if rel_prefix.n > 0 && !rel_prefix.push(b"/") {
                return Err("path too long");
            }
            if !rel_prefix.push(&rel[start..i]) {
                return Err("path too long");
            }
            let mut full = Path::new();
            if !join_path(root, rel_prefix.as_bytes(), &mut full) {
                return Err("path too long");
            }
            if is_symlink(full.as_bytes()) {
                return Err("parent path contains a symbolic link");
            }
            let mut st = FsStat {
                size: 0,
                kind: 2,
                _pad: 0,
            };
            let r = stat_ex(full.as_bytes(), &mut st);
            if r == 0 {
                if st.kind != 1 {
                    return Err("parent path is not a directory");
                }
            } else if r == ENOENT {
                if pkg.dir_count >= MAX_DIRS {
                    return Err("too many directories");
                }
                let m = mkdir(full.as_bytes());
                if m < 0 && m != EEXIST {
                    eprint_path(b"pkg: cannot create directory ", full.as_bytes(), b"\n");
                    return Err("cannot create parent directory");
                }
                if !record_dir(pkg, rel_prefix.as_bytes()) {
                    rmdir(full.as_bytes());
                    return Err("too many directories");
                }
            } else {
                return Err("cannot stat parent directory");
            }
            comp_idx += 1;
            start = i + 1;
        }
    }
    Ok(())
}

/// Copy a regular file in bounded chunks.  Used for transaction backups and
/// for the old manifest; callers keep the source in place, so an interrupted
/// backup never loses the installed file.
fn copy_file(src: &[u8], dst: &[u8]) -> Result<(), &'static str> {
    let s = open(src, O_RDONLY);
    if s < 0 {
        return Err("cannot open backup source");
    }
    let s = s as usize;
    let d = open(dst, O_WRONLY | O_CREAT | O_TRUNC);
    if d < 0 {
        close(s);
        return Err("cannot create backup");
    }
    let d = d as usize;
    let mut buf = [0u8; 4096];
    loop {
        let r = read(s, &mut buf);
        if r == EINTR {
            continue;
        }
        if r < 0 {
            close(s);
            close(d);
            return Err("cannot read backup source");
        }
        if r == 0 {
            break;
        }
        if !write_full(d, &buf[..r as usize]) {
            close(s);
            close(d);
            return Err("cannot write backup");
        }
    }
    close(s);
    if close(d) < 0 {
        return Err("cannot close backup");
    }
    Ok(())
}

/// Remove a transaction directory and every name this package manager can
/// have created in it.  Missing names are expected and ignored.
fn cleanup_txn(txn: &Path, new_entries: usize, old_entries: usize) {
    let mut n = 0usize;
    while n < new_entries && n < MAX_ENTRIES {
        let mut p = Path::new();
        if txn_path(txn, b"f", n, &mut p) {
            unlink(p.as_bytes());
        }
        if txn_path(txn, b"b", n, &mut p) {
            unlink(p.as_bytes());
        }
        n += 1;
    }
    let mut o = 0usize;
    while o < old_entries && o < MAX_ENTRIES {
        let mut p = Path::new();
        if txn_path(txn, b"o", o, &mut p) {
            unlink(p.as_bytes());
        }
        o += 1;
    }
    for name in [&b"manifest"[..], &b"old.manifest"[..]] {
        let mut p = Path::new();
        if txn_named(txn, name, &mut p) {
            unlink(p.as_bytes());
        }
    }
    rmdir(txn.as_bytes());
}

/// Restore one backed-up regular file over its final path.  `rename` replaces
/// an existing destination on FerrumFS/FFS2; the memfs fallback unlinks first
/// (the same non-atomic edge documented for --force).
fn restore_backup(backup: &Path, dst: &Path, mode: u32) -> bool {
    let mut r = rename(backup.as_bytes(), dst.as_bytes());
    if r < 0 && path_exists(dst.as_bytes()) {
        unlink(dst.as_bytes());
        r = rename(backup.as_bytes(), dst.as_bytes());
    }
    if r < 0 {
        return false;
    }
    if mode != 0 && chmod(dst.as_bytes(), mode) < 0 {
        return false;
    }
    true
}

fn entry_in_pkg(pkg: &Pkg, rel: &[u8]) -> bool {
    (0..pkg.entry_count).any(|i| pkg.entry_path(i) == rel)
}

fn dir_in_pkg(pkg: &Pkg, rel: &[u8]) -> bool {
    (0..pkg.dir_count).any(|i| pkg.dir_path(i) == rel)
}

/// True when `rel` is a strict path prefix of some directory or file in the
/// new package, i.e. the old directory must stay because the new version
/// still installs something below it.
fn dir_needed_by(pkg: &Pkg, rel: &[u8]) -> bool {
    let mut pref = [0u8; MAX_PATH + 1];
    if rel.len() + 1 > pref.len() {
        return false;
    }
    pref[..rel.len()].copy_from_slice(rel);
    pref[rel.len()] = b'/';
    let p = &pref[..rel.len() + 1];
    for i in 0..pkg.entry_count {
        let path = pkg.entry_path(i);
        if path.len() > p.len() && &path[..p.len()] == p {
            return true;
        }
    }
    for i in 0..pkg.dir_count {
        let path = pkg.dir_path(i);
        if path.len() > p.len() && &path[..p.len()] == p {
            return true;
        }
    }
    false
}

fn preflight_entry(
    db: &DbCache,
    root: &Path,
    rel: &[u8],
    force: bool,
    self_name: &[u8],
    e: &mut Entry,
) -> Result<(), i32> {
    let mut full = Path::new();
    if !join_path(root, rel, &mut full) {
        eprintln!("pkg: target path too long: {}", as_str(rel));
        return Err(EXIT_BAD_PKG);
    }
    let mut parent = Path::new();
    if !parent_path(&full, &mut parent) || no_symlink_components(parent.as_bytes()).is_err() {
        eprintln!("pkg: refusing path with a symbolic-link parent: {}", as_str(rel));
        return Err(EXIT_CONFLICT);
    }
    if is_symlink(full.as_bytes()) {
        eprintln!("pkg: refusing to replace symbolic link {}", as_str(rel));
        return Err(EXIT_CONFLICT);
    }

    let mut owner = [0u8; 64];
    let owner_len = match db.owner(rel, &mut owner) {
        Ok(v) => v,
        Err(_) => {
            eprintln!("pkg: installed package database is corrupt");
            return Err(EXIT_DB);
        }
    };
    if let Some(n) = owner_len {
        let owned = &owner[..n];
        if owned != self_name {
            eprintln!(
                "pkg: {} is already owned by package {}",
                as_str(rel),
                core::str::from_utf8(owned).unwrap_or("?")
            );
            return Err(EXIT_CONFLICT);
        }
        // A file owned by the package being upgraded/reinstalled is a
        // legitimate replacement target; it is backed up before the
        // transaction commits.
        e.existed = true;
        let mut st = FsStat {
            size: 0,
            kind: 2,
            _pad: 0,
        };
        if stat_ex(full.as_bytes(), &mut st) < 0 || st.kind != 0 {
            eprintln!("pkg: tracked path {} is not a regular file", as_str(rel));
            return Err(EXIT_DB);
        }
        return Ok(());
    }

    let mut st = FsStat {
        size: 0,
        kind: 2,
        _pad: 0,
    };
    let r = stat_ex(full.as_bytes(), &mut st);
    if r == 0 {
        if st.kind == 1 {
            eprintln!("pkg: {} is an existing directory", as_str(rel));
            return Err(EXIT_CONFLICT);
        }
        e.existed = true;
        if !force {
            eprintln!(
                "pkg: refusing to overwrite untracked file {} (use --force)",
                as_str(rel)
            );
            return Err(EXIT_CONFLICT);
        }
    } else if r != ENOENT {
        eprintln!("pkg: cannot inspect {}: {}", as_str(rel), err_text(r));
        return Err(EXIT_BAD_PKG);
    }
    Ok(())
}

fn old_mode_for(old: &Pkg, rel: &[u8]) -> u32 {
    for i in 0..old.entry_count {
        if old.entry_path(i) == rel {
            return old.entries[i].mode;
        }
    }
    0
}

/// Undo a half-committed install/upgrade.  Every replaced file has a byte
/// backup in the transaction directory; newly created files are unlinked.
/// Directories created by this transaction are removed deepest-first.
fn install_rollback(
    root: &Path,
    txn: &Path,
    pkg: &Pkg,
    old: &Pkg,
    backed: &[bool; MAX_ENTRIES],
    old_backed: &[bool; MAX_ENTRIES],
    old_removed: &[bool; MAX_ENTRIES],
    committed: usize,
    dirs_start: usize,
) {
    for i in 0..pkg.entry_count {
        let mut dst = Path::new();
        if !join_path(root, pkg.entry_path(i), &mut dst) {
            continue;
        }
        if backed[i] {
            let mut b = Path::new();
            if txn_path(txn, b"b", i, &mut b) {
                let mode = old_mode_for(old, pkg.entry_path(i));
                if !restore_backup(&b, &dst, mode) {
                    eprintln!(
                        "pkg: rollback could not restore {}",
                        as_str(pkg.entry_path(i))
                    );
                }
            }
        } else if i < committed {
            unlink(dst.as_bytes());
        }
    }
    for j in 0..old.entry_count {
        if !old_removed[j] || !old_backed[j] {
            continue;
        }
        let mut dst = Path::new();
        if !join_path(root, old.entry_path(j), &mut dst) {
            continue;
        }
        let mut b = Path::new();
        if txn_path(txn, b"o", j, &mut b) && !restore_backup(&b, &dst, old.entries[j].mode) {
            eprintln!(
                "pkg: rollback could not restore {}",
                as_str(old.entry_path(j))
            );
        }
    }
    let mut d = pkg.dir_count;
    while d > dirs_start {
        d -= 1;
        let mut full = Path::new();
        if join_path(root, pkg.dir_path(d), &mut full) {
            rmdir(full.as_bytes());
        }
    }
}

fn restore_old_manifest(root: &Path, txn: &Path, mpath: &Path) -> Result<(), ()> {
    let _ = root;
    let mut saved = Path::new();
    if !txn_named(txn, b"old.manifest", &mut saved) {
        return Err(());
    }
    // A direct copy keeps the directory entry (and its readdir visibility)
    // intact on FFS2 even when the new manifest write failed midway.
    if copy_file(saved.as_bytes(), mpath.as_bytes()).is_ok() {
        return Ok(());
    }
    let mut r = rename(saved.as_bytes(), mpath.as_bytes());
    if r < 0 && path_exists(mpath.as_bytes()) {
        unlink(mpath.as_bytes());
        r = rename(saved.as_bytes(), mpath.as_bytes());
    }
    if r < 0 {
        return Err(());
    }
    Ok(())
}

/// One package mutation as a single grouped-commit FFS2 transaction.
///
/// `pkg` performs many small file creates, writes, renames, backups and
/// rollback unlinks.  Without a batch each one published its own COW
/// superblock; a 5 MiB package with 15 files took minutes under TCG.
/// `begin` asks the kernel for a batch on the writable FFS2 mount; if the
/// root is not FFS2 (tests install into a memfs root) the helper returns a
/// negative errno and every operation keeps its normal durable behavior.
struct TxnBatch {
    active: bool,
}

impl TxnBatch {
    fn begin(root: &Path) -> Self {
        let r = root.as_bytes();
        // The kernel selects the writable FerrumFS2 mount, which is /disk on
        // the shipped image.  Do not bracket a different root (or a path that
        // merely starts with the same letters) against that mount.
        let batchable = r == b"/disk" || r.starts_with(b"/disk/");
        TxnBatch {
            active: batchable && fs_txn_begin() == 0,
        }
    }
}

impl Drop for TxnBatch {
    fn drop(&mut self) {
        if self.active {
            let _ = fs_txn_end();
        }
    }
}

fn install_package(
    root: &Path,
    file: &[u8],
    force: bool,
    requested: Op,
    fault: Fault,
    pid: usize,
    cand: Option<&Cand>,
) -> i32 {
    let _mark = ArenaMark::new();
    let pkg = new_pkg();
    if let Err(e) = parse_package(file, pkg, None, pid) {
        eprintln!("pkg: rejected {}: {}", as_str(file), e);
        return EXIT_BAD_PKG;
    }
    if let Some(c) = cand {
        if let Err(e) = apply_candidate(pkg, c) {
            eprintln!("pkg: rejected {}: {}", as_str(file), e);
            return EXIT_BAD_PKG;
        }
    }
    // Migrate a manifest-only database before dependency/ownership checks.
    // This does not create the root; a fresh --root is still untouched until
    // every check has passed.
    if let Err(e) = db_ensure(root) {
        eprintln!("pkg: {}", e);
        return EXIT_DB;
    }
    let mut name = [0u8; MAX_NAME];
    name[..pkg.name_len].copy_from_slice(&pkg.name[..pkg.name_len]);
    let name_bytes = &name[..pkg.name_len];

    let mut mpath = Path::new();
    if !manifest_path(root, name_bytes, &mut mpath) {
        eprintln!("pkg: manifest path too long");
        return EXIT_BAD_PKG;
    }
    let old = new_pkg();
    let installed = path_exists(mpath.as_bytes());
    let mut old_version = [0u8; MAX_VERSION];
    let mut old_version_len = 0usize;
    let op;
    if installed {
        match read_manifest(mpath.as_bytes(), old) {
            Ok(()) => {}
            Err(e) => {
                eprintln!("pkg: cannot read installed manifest: {}", e);
                return EXIT_DB;
            }
        }
        if old.name_bytes() != name_bytes {
            eprintln!("pkg: installed manifest name does not match {}", as_str(name_bytes));
            return EXIT_DB;
        }
        old_version_len = old.version_len;
        old_version[..old_version_len].copy_from_slice(&old.version[..old_version_len]);
        let cmp = version_cmp(pkg.version_bytes(), old.version_bytes());
        match requested {
            Op::Fresh => {
                eprintln!(
                    "pkg: {} {} is already installed (use --upgrade, --reinstall or --downgrade)",
                    as_str(name_bytes),
                    as_str(pkg.version_bytes())
                );
                return EXIT_CONFLICT;
            }
            Op::Upgrade => match cmp {
                core::cmp::Ordering::Greater => op = Op::Upgrade,
                core::cmp::Ordering::Equal => {
                    eprintln!(
                        "pkg: {} {} is already installed (use --reinstall)",
                        as_str(name_bytes),
                        as_str(pkg.version_bytes())
                    );
                    return EXIT_CONFLICT;
                }
                core::cmp::Ordering::Less => {
                    eprintln!(
                        "pkg: refusing to downgrade {} from {} to {} (use --downgrade)",
                        as_str(name_bytes),
                        as_str(old.version_bytes()),
                        as_str(pkg.version_bytes())
                    );
                    return EXIT_CONFLICT;
                }
            },
            Op::Reinstall => {
                if cmp != core::cmp::Ordering::Equal {
                    eprintln!(
                        "pkg: --reinstall requires the installed version {} (candidate is {})",
                        as_str(old.version_bytes()),
                        as_str(pkg.version_bytes())
                    );
                    return EXIT_CONFLICT;
                }
                op = Op::Reinstall;
            }
            Op::Downgrade => match cmp {
                core::cmp::Ordering::Less => op = Op::Downgrade,
                core::cmp::Ordering::Equal => {
                    eprintln!(
                        "pkg: {} {} is already installed (use --reinstall)",
                        as_str(name_bytes),
                        as_str(pkg.version_bytes())
                    );
                    return EXIT_CONFLICT;
                }
                core::cmp::Ordering::Greater => {
                    eprintln!(
                        "pkg: refusing to downgrade upward from {} to {} (use --upgrade)",
                        as_str(old.version_bytes()),
                        as_str(pkg.version_bytes())
                    );
                    return EXIT_CONFLICT;
                }
            },
        }
    } else {
        match requested {
            Op::Reinstall | Op::Downgrade => {
                eprintln!(
                    "pkg: {} is not installed (use install)",
                    as_str(name_bytes)
                );
                return EXIT_NOT_INSTALLED;
            }
            Op::Fresh | Op::Upgrade => op = Op::Fresh,
        }
    }

    if !installed {
        match db_stats(root) {
            Ok((count, _, _)) if count >= 128 => {
                eprintln!("pkg: installed database package limit reached (128)");
                return EXIT_DB;
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("pkg: {}", e);
                return EXIT_DB;
            }
        }
    }

    // Dependency relations for the candidate.  The v1 payload carries names;
    // a repository install overlays the index's version constraints above.
    for d in 0..pkg.dep_count {
        let rel = &pkg.deps[d];
        let dep = rel.name_bytes();
        if dep == name_bytes {
            if installed {
                continue;
            }
        }
        match dependency_satisfied(root, rel) {
            Ok(true) => {}
            Ok(false) => {
                eprintln!("pkg: missing dependency {}", as_str(dep));
                write_all(2, b"pkg:   required ");
                print_rel(rel);
                write_all(2, b"\n");
                return EXIT_DEP;
            }
            Err(_) => {
                eprintln!("pkg: installed package database is corrupt");
                return EXIT_DB;
            }
        }
    }

    // An upgrade must not break an installed dependent's constraint.
    if installed {
        match reverse_dep_conflict(root, &pkg) {
            Ok(Some(n)) => {
                eprintln!(
                    "pkg: refusing upgrade: installed package {} requires a compatible version of {}",
                    as_str(&n[..n.iter().position(|&b| b == 0).unwrap_or(n.len())]),
                    as_str(name_bytes)
                );
                return EXIT_DEP;
            }
            Ok(None) => {}
            Err(_) => {
                eprintln!("pkg: installed package database is corrupt");
                return EXIT_DB;
            }
        }
    }

    // All path/conflict checks happen before the root or any files are
    // touched, so a rejected package leaves no partial install.  Load the
    // installed database once: scanning it per entry made a 400-file package
    // read a growing multi-hundred-KiB file 800 times.
    let db_cache = match DbCache::load(root) {
        Ok(c) => c,
        Err(_) => {
            eprintln!("pkg: installed package database is corrupt");
            return EXIT_DB;
        }
    };
    for i in 0..pkg.entry_count {
        let mut rel = [0u8; MAX_PATH];
        let rel_len = pkg.entries[i].path_len;
        rel[..rel_len].copy_from_slice(&pkg.entries[i].path[..rel_len]);
        if let Err(code) = preflight_entry(
            &db_cache,
            root,
            &rel[..rel_len],
            force,
            name_bytes,
            &mut pkg.entries[i],
        ) {
            return code;
        }
    }

    // Files that the old version owned but the new version does not must be
    // removable: still owned by this package, not a symlink, not a directory
    // that somebody else put in its place.
    for j in 0..old.entry_count {
        if entry_in_pkg(&pkg, old.entry_path(j)) {
            continue;
        }
        let mut full = Path::new();
        if !join_path(root, old.entry_path(j), &mut full) {
            eprintln!("pkg: obsolete path too long");
            return EXIT_DB;
        }
        let mut owner = [0u8; 64];
        match db_cache.owner(old.entry_path(j), &mut owner) {
            Ok(Some(n)) if &owner[..n] == name_bytes => {}
            Ok(Some(_)) => {
                eprintln!(
                    "pkg: obsolete path {} is owned by another package",
                    as_str(old.entry_path(j))
                );
                return EXIT_DB;
            }
            Ok(None) => {
                eprintln!(
                    "pkg: obsolete path {} is no longer tracked",
                    as_str(old.entry_path(j))
                );
                return EXIT_DB;
            }
            Err(_) => {
                eprintln!("pkg: installed package database is corrupt");
                return EXIT_DB;
            }
        }
        let mut parent = Path::new();
        if !parent_path(&full, &mut parent) || no_symlink_components(parent.as_bytes()).is_err() {
            eprintln!(
                "pkg: refusing to remove {} through a symbolic-link parent",
                as_str(old.entry_path(j))
            );
            return EXIT_CONFLICT;
        }
        if is_symlink(full.as_bytes()) {
            eprintln!(
                "pkg: refusing to replace symbolic link {}",
                as_str(old.entry_path(j))
            );
            return EXIT_CONFLICT;
        }
        let mut st = FsStat {
            size: 0,
            kind: 2,
            _pad: 0,
        };
        let r = stat_ex(full.as_bytes(), &mut st);
        if r == 0 && st.kind != 0 {
            eprintln!(
                "pkg: obsolete path {} is now a directory",
                as_str(old.entry_path(j))
            );
            return EXIT_CONFLICT;
        }
        if r < 0 && r != ENOENT {
            eprintln!(
                "pkg: cannot inspect {}: {}",
                as_str(old.entry_path(j)),
                err_text(r)
            );
            return EXIT_DB;
        }
    }

    // Free-space precheck.  The transaction needs the new payload plus a
    // byte backup of every replaced/obsolete old file, the manifest, the
    // database rewrite and 10% headroom.  A missing mount-table entry skips
    // the estimate rather than inventing a number; ENOSPC still rolls back.
    let mut need = pkg.total_size.saturating_add(old.total_size);
    need = need.saturating_add(256 * 1024);
    need = need.saturating_add(need / 10);
    if let Some(free) = root_free_bytes(root) {
        if free < need {
            eprintln!(
                "pkg: insufficient free space: need {} bytes, {} available",
                Dec(need as i64),
                Dec(free as i64)
            );
            return EXIT_DB;
        }
    }

    let rootb = root.as_bytes();
    if no_symlink_components(rootb).is_err() {
        eprintln!("pkg: root path contains a symbolic link");
        return EXIT_CONFLICT;
    }
    if !path_exists(rootb) {
        if mkdir_p(root).is_err() {
            eprintln!("pkg: cannot create root {}", as_str(rootb));
            return EXIT_BAD_PKG;
        }
    }
    if !path_is_dir(rootb) {
        eprintln!("pkg: root is not a directory: {}", as_str(rootb));
        return EXIT_BAD_PKG;
    }

    let mut db = Path::new();
    if !db_dir(root, &mut db) {
        eprintln!("pkg: database path too long");
        return EXIT_BAD_PKG;
    }
    if no_symlink_components(db.as_bytes()).is_err() {
        eprintln!("pkg: package database contains a symbolic link");
        return EXIT_CONFLICT;
    }
    if mkdir_p(&db).is_err() {
        eprintln!("pkg: cannot create package database");
        return EXIT_BAD_PKG;
    }
    let _lock = match lock_acquire(root) {
        Ok(g) => g,
        Err(code) => return code,
    };
    if let Err(e) = db_ensure(root) {
        eprintln!("pkg: {}", e);
        return EXIT_DB;
    }
    // Re-run the ownership preflight under the lock: another installer may
    // have committed between the unlocked preflight and this transaction.
    let db_cache = match DbCache::load(root) {
        Ok(c) => c,
        Err(_) => {
            eprintln!("pkg: installed package database is corrupt");
            return EXIT_DB;
        }
    };
    for i in 0..pkg.entry_count {
        let mut rel = [0u8; MAX_PATH];
        let rel_len = pkg.entries[i].path_len;
        rel[..rel_len].copy_from_slice(&pkg.entries[i].path[..rel_len]);
        if let Err(code) = preflight_entry(
            &db_cache,
            root,
            &rel[..rel_len],
            force,
            name_bytes,
            &mut pkg.entries[i],
        ) {
            return code;
        }
    }

    let mut txn = Path::new();
    if !txn_dir_path(root, pid, &mut txn) {
        eprintln!("pkg: transaction path too long");
        return EXIT_BAD_PKG;
    }
    // From here to the function's final return, every staged write, rename,
    // backup restore and rollback unlink belongs to one FFS2 transaction.
    // The guard's Drop publishes it once; dropping it on an error path also
    // commits the rollback, so the visible filesystem is the clean old state.
    let _batch = TxnBatch::begin(root);
    if path_is_dir(txn.as_bytes()) {
        cleanup_txn(&txn, pkg.entry_count, old.entry_count);
    }
    if mkdir(txn.as_bytes()) < 0 {
        eprintln!("pkg: cannot create transaction directory");
        return EXIT_BAD_PKG;
    }

    if let Err(e) = parse_package(file, pkg, Some(txn.as_bytes()), pid) {
        cleanup_txn(&txn, pkg.entry_count, old.entry_count);
        eprintln!("pkg: rejected {}: {}", as_str(file), e);
        return EXIT_BAD_PKG;
    }
    // The staging pass re-reads the v1 payload, which carries names only.
    // Re-overlay the index relations so the manifest and installed.db keep
    // the version constraints/provides/conflicts/replaces.
    if let Some(c) = cand {
        if let Err(e) = apply_candidate(pkg, c) {
            cleanup_txn(&txn, pkg.entry_count, old.entry_count);
            eprintln!("pkg: rejected {}: {}", as_str(file), e);
            return EXIT_BAD_PKG;
        }
    }

    if installed {
        let mut saved = Path::new();
        let mut src = Path::new();
        if !txn_named(&txn, b"old.manifest", &mut saved) || !src.push(mpath.as_bytes()) {
            cleanup_txn(&txn, pkg.entry_count, old.entry_count);
            eprintln!("pkg: transaction path too long");
            return EXIT_BAD_PKG;
        }
        if let Err(e) = copy_file(src.as_bytes(), saved.as_bytes()) {
            cleanup_txn(&txn, pkg.entry_count, old.entry_count);
            eprintln!("pkg: cannot save old manifest: {}", e);
            return EXIT_BAD_PKG;
        }
    }

    // Carry forward directories the old version created when the new version
    // still installs files below them, so a later remove can clean them up.
    for j in 0..old.dir_count {
        let rel = old.dir_path(j);
        if !dir_needed_by(&pkg, rel) {
            continue;
        }
        let mut full = Path::new();
        if join_path(root, rel, &mut full) && path_is_dir(full.as_bytes()) {
            record_dir(pkg, rel);
        }
    }
    let dirs_start = pkg.dir_count;

    let mut backed = [false; MAX_ENTRIES];
    let mut old_backed = [false; MAX_ENTRIES];
    let mut old_removed = [false; MAX_ENTRIES];
    let mut backup_count = 0usize;

    for i in 0..pkg.entry_count {
        if !pkg.entries[i].existed {
            continue;
        }
        let mut dst = Path::new();
        let mut bpath = Path::new();
        if !join_path(root, pkg.entry_path(i), &mut dst)
            || !txn_path(&txn, b"b", i, &mut bpath)
        {
            cleanup_txn(&txn, pkg.entry_count, old.entry_count);
            eprintln!("pkg: transaction path too long");
            return EXIT_BAD_PKG;
        }
        if let Err(e) = copy_file(dst.as_bytes(), bpath.as_bytes()) {
            cleanup_txn(&txn, pkg.entry_count, old.entry_count);
            eprintln!("pkg: cannot back up {}: {}", as_str(pkg.entry_path(i)), e);
            return EXIT_BAD_PKG;
        }
        backed[i] = true;
        backup_count += 1;
        if fault_hit(fault, Fault::Backup(backup_count), backup_count) {
            cleanup_txn(&txn, pkg.entry_count, old.entry_count);
            eprintln!("pkg: injected test fault after {} backup(s)", backup_count);
            return EXIT_BAD_PKG;
        }
    }

    for j in 0..old.entry_count {
        if entry_in_pkg(&pkg, old.entry_path(j)) {
            continue;
        }
        let mut dst = Path::new();
        let mut bpath = Path::new();
        if !join_path(root, old.entry_path(j), &mut dst)
            || !txn_path(&txn, b"o", j, &mut bpath)
        {
            cleanup_txn(&txn, pkg.entry_count, old.entry_count);
            eprintln!("pkg: transaction path too long");
            return EXIT_BAD_PKG;
        }
        if !path_exists(dst.as_bytes()) {
            continue;
        }
        if let Err(e) = copy_file(dst.as_bytes(), bpath.as_bytes()) {
            cleanup_txn(&txn, pkg.entry_count, old.entry_count);
            eprintln!("pkg: cannot back up obsolete {}: {}", as_str(old.entry_path(j)), e);
            return EXIT_BAD_PKG;
        }
        old_backed[j] = true;
    }

    let mut committed = 0usize;
    for i in 0..pkg.entry_count {
        let mut rel = [0u8; MAX_PATH];
        let rel_len = pkg.entries[i].path_len;
        rel[..rel_len].copy_from_slice(&pkg.entries[i].path[..rel_len]);
        if let Err(e) = ensure_parent_dirs(root, &rel[..rel_len], pkg) {
            eprintln!("pkg: {}: {}", as_str(&rel[..rel_len]), e);
            install_rollback(
                root, &txn, &pkg, &old, &backed, &old_backed, &old_removed, committed,
                dirs_start,
            );
            cleanup_txn(&txn, pkg.entry_count, old.entry_count);
            return EXIT_CONFLICT;
        }
        let mut src = Path::new();
        if !txn_path(&txn, b"f", i, &mut src) {
            eprintln!("pkg: transaction path too long");
            install_rollback(
                root, &txn, &pkg, &old, &backed, &old_backed, &old_removed, committed,
                dirs_start,
            );
            cleanup_txn(&txn, pkg.entry_count, old.entry_count);
            return EXIT_BAD_PKG;
        }
        let mut dst = Path::new();
        if !join_path(root, pkg.entry_path(i), &mut dst) {
            eprintln!("pkg: target path too long");
            install_rollback(
                root, &txn, &pkg, &old, &backed, &old_backed, &old_removed, committed,
                dirs_start,
            );
            cleanup_txn(&txn, pkg.entry_count, old.entry_count);
            return EXIT_BAD_PKG;
        }
        let mut r = rename(src.as_bytes(), dst.as_bytes());
        if r < 0 && force && pkg.entries[i].existed {
            // FerrumFS rename replaces an existing file; memfs-only roots
            // reject that.  Fall back to unlink+rename, which is documented
            // as the non-atomic edge under --force.
            unlink(dst.as_bytes());
            r = rename(src.as_bytes(), dst.as_bytes());
        }
        if r < 0 {
            eprintln!(
                "pkg: cannot install {}: {}",
                as_str(pkg.entry_path(i)),
                err_text(r)
            );
            install_rollback(
                root, &txn, &pkg, &old, &backed, &old_backed, &old_removed, committed,
                dirs_start,
            );
            cleanup_txn(&txn, pkg.entry_count, old.entry_count);
            return EXIT_BAD_PKG;
        }
        if pkg.entries[i].mode != 0 {
            // Creation leaves a regular file at 0644 & ~umask.  Most package
            // entries (headers, sources, libraries) need exactly 0644, and an
            // unconditional chmod is a separate FFS2 COW metadata commit per
            // file.  Read the current mode and only chmod when it differs;
            // this preserves policy under a non-default umask while removing
            // thousands of redundant commits from a toolchain install.
            let mut meta = FsMeta::zeroed();
            let already = stat_meta(dst.as_bytes(), &mut meta) >= 0
                && (meta.mode & 0o777) == pkg.entries[i].mode;
            let c = if already { 0 } else { chmod(dst.as_bytes(), pkg.entries[i].mode) };
            if c < 0 {
                eprintln!(
                    "pkg: cannot set mode on {}: {}",
                    as_str(pkg.entry_path(i)),
                    err_text(c)
                );
                unlink(dst.as_bytes());
                install_rollback(
                    root, &txn, &pkg, &old, &backed, &old_backed, &old_removed, committed,
                    dirs_start,
                );
                cleanup_txn(&txn, pkg.entry_count, old.entry_count);
                return EXIT_BAD_PKG;
            }
        }
        committed = i + 1;
        if fault_hit(fault, Fault::Install(committed), committed) {
            eprintln!("pkg: injected test fault after {} installed file(s)", committed);
            install_rollback(
                root, &txn, &pkg, &old, &backed, &old_backed, &old_removed, committed,
                dirs_start,
            );
            cleanup_txn(&txn, pkg.entry_count, old.entry_count);
            return EXIT_BAD_PKG;
        }
    }

    // Remove files that only the old version shipped.  Their bytes are in
    // the transaction backup until the manifest commit succeeds.
    for j in 0..old.entry_count {
        if entry_in_pkg(&pkg, old.entry_path(j)) || !old_backed[j] {
            continue;
        }
        let mut dst = Path::new();
        if !join_path(root, old.entry_path(j), &mut dst) {
            continue;
        }
        let u = unlink(dst.as_bytes());
        if u < 0 && u != ENOENT {
            eprintln!(
                "pkg: cannot remove obsolete {}: {}",
                as_str(old.entry_path(j)),
                err_text(u)
            );
            install_rollback(
                root, &txn, &pkg, &old, &backed, &old_backed, &old_removed, committed,
                dirs_start,
            );
            cleanup_txn(&txn, pkg.entry_count, old.entry_count);
            return EXIT_BAD_PKG;
        }
        old_removed[j] = true;
    }

    if fault_hit(fault, Fault::Manifest, 0) {
        eprintln!("pkg: injected test fault before manifest commit");
        install_rollback(
            root, &txn, &pkg, &old, &backed, &old_backed, &old_removed, committed,
            dirs_start,
        );
        cleanup_txn(&txn, pkg.entry_count, old.entry_count);
        return EXIT_BAD_PKG;
    }
    // The manifest is written directly to its final name.  FFS2's VFS
    // readdir does not expose a name created by rename until the volume is
    // remounted, so a temp+rename commit would make `pkg list` and ownership
    // scans blind to the package in the same boot.  The old manifest has
    // already been copied to old.manifest, so a failed/partial write is
    // restored and a crash is caught by `pkg check`.
    if let Err(e) = write_manifest(&pkg, mpath.as_bytes()) {
        eprintln!("pkg: cannot write manifest: {}", e);
        if installed {
            if restore_old_manifest(root, &txn, &mpath).is_err() {
                eprintln!("pkg: rollback could not restore the old manifest");
            }
        } else {
            unlink(mpath.as_bytes());
        }
        install_rollback(
            root, &txn, &pkg, &old, &backed, &old_backed, &old_removed, committed,
            dirs_start,
        );
        cleanup_txn(&txn, pkg.entry_count, old.entry_count);
        return EXIT_BAD_PKG;
    }

    // Commit the single installed-package database (temp + rename) while the
    // transaction still holds byte backups.  A database failure rolls the
    // package back instead of leaving the tree installed but untracked.
    if let Err(e) = db_update_install(root, &pkg) {
        eprintln!("pkg: cannot commit installed database: {}", e);
        if installed {
            if restore_old_manifest(root, &txn, &mpath).is_err() {
                eprintln!("pkg: rollback could not restore the old manifest");
            }
        } else {
            unlink(mpath.as_bytes());
        }
        install_rollback(
            root, &txn, &pkg, &old, &backed, &old_backed, &old_removed, committed,
            dirs_start,
        );
        cleanup_txn(&txn, pkg.entry_count, old.entry_count);
        return EXIT_DB;
    }

    // Directories the old version owned that the new manifest no longer
    // needs are removed only after the commit; a non-empty directory is left
    // in place (the user put something there).
    if installed {
        let mut d = old.dir_count;
        while d > 0 {
            d -= 1;
            let rel = old.dir_path(d);
            if dir_in_pkg(&pkg, rel) || dir_needed_by(&pkg, rel) {
                continue;
            }
            let mut full = Path::new();
            if join_path(root, rel, &mut full) {
                rmdir(full.as_bytes());
            }
        }
    }

    cleanup_txn(&txn, pkg.entry_count, old.entry_count);

    match op {
        Op::Fresh => println!(
            "pkg: installed {} {} ({} files, {} bytes)",
            as_str(pkg.name_bytes()),
            as_str(pkg.version_bytes()),
            Dec(pkg.entry_count as i64),
            Dec(pkg.total_size as i64)
        ),
        Op::Upgrade => println!(
            "pkg: upgraded {} {} -> {} ({} files, {} bytes)",
            as_str(pkg.name_bytes()),
            as_str(&old_version[..old_version_len]),
            as_str(pkg.version_bytes()),
            Dec(pkg.entry_count as i64),
            Dec(pkg.total_size as i64)
        ),
        Op::Reinstall => println!(
            "pkg: reinstalled {} {} ({} files, {} bytes)",
            as_str(pkg.name_bytes()),
            as_str(pkg.version_bytes()),
            Dec(pkg.entry_count as i64),
            Dec(pkg.total_size as i64)
        ),
        Op::Downgrade => println!(
            "pkg: downgraded {} {} -> {} ({} files, {} bytes)",
            as_str(pkg.name_bytes()),
            as_str(&old_version[..old_version_len]),
            as_str(pkg.version_bytes()),
            Dec(pkg.entry_count as i64),
            Dec(pkg.total_size as i64)
        ),
    }
    EXIT_OK
}

// ---------------------------------------------------------------------------
// remove / verify / info / list
// ---------------------------------------------------------------------------

fn remove_package(
    root: &Path,
    name: &[u8],
    fault: Fault,
    pid: usize,
    skip_owner: Option<&[u8]>,
) -> i32 {
    let _mark = ArenaMark::new();
    let pkg = new_pkg();
    match db_pkg(root, name, pkg) {
        Ok(true) => {}
        Ok(false) => {
            eprintln!("pkg: {} is not installed", as_str(name));
            return EXIT_NOT_INSTALLED;
        }
        Err(e) => {
            eprintln!("pkg: {}: {}", as_str(name), e);
            return EXIT_DB;
        }
    }
    if pkg.name_bytes() != name {
        eprintln!("pkg: manifest name does not match {}", as_str(name));
        return EXIT_DB;
    }

    let mut dep = [0u8; 64];
    match dependent_of(root, name, &mut dep) {
        Ok(Some(n)) => {
            eprintln!(
                "pkg: refusing to remove {}: required by {}",
                as_str(name),
                core::str::from_utf8(&dep[..n]).unwrap_or("?")
            );
            return EXIT_DB;
        }
        Ok(None) => {}
        Err(_) => {
            eprintln!("pkg: installed package database is corrupt");
            return EXIT_DB;
        }
    }

    // Validate every manifest entry before touching anything.
    let mut present = [false; MAX_ENTRIES];
    let mut missing = 0usize;
    for i in 0..pkg.entry_count {
        if let Some(skip) = skip_owner {
            let mut owner = [0u8; 64];
            if let Ok(Some(n)) = db_owner(root, pkg.entry_path(i), &mut owner) {
                if &owner[..n] == skip {
                    continue;
                }
            }
        }
        let mut full = Path::new();
        if !join_path(root, pkg.entry_path(i), &mut full) {
            eprintln!("pkg: manifest path too long");
            return EXIT_DB;
        }
        let mut parent = Path::new();
        if !parent_path(&full, &mut parent) || no_symlink_components(parent.as_bytes()).is_err() {
            eprintln!(
                "pkg: refusing to remove {} through a symbolic-link parent",
                as_str(pkg.entry_path(i))
            );
            return EXIT_DB;
        }
        if is_symlink(full.as_bytes()) {
            eprintln!(
                "pkg: refusing to remove symbolic link {}",
                as_str(pkg.entry_path(i))
            );
            return EXIT_DB;
        }
        let mut st = FsStat {
            size: 0,
            kind: 2,
            _pad: 0,
        };
        let r = stat_ex(full.as_bytes(), &mut st);
        if r == ENOENT {
            missing += 1;
            continue;
        }
        if r < 0 {
            eprintln!(
                "pkg: cannot inspect {}: {}",
                as_str(pkg.entry_path(i)),
                err_text(r)
            );
            return EXIT_BAD_PKG;
        }
        if st.kind == 1 {
            eprintln!(
                "pkg: warning: {} is now a directory; left in place",
                as_str(pkg.entry_path(i))
            );
            missing += 1;
            continue;
        }
        present[i] = true;
    }

    let mut db = Path::new();
    if !db_dir(root, &mut db) {
        eprintln!("pkg: database path too long");
        return EXIT_DB;
    }
    let mut txn = Path::new();
    if !txn_dir_path(root, pid, &mut txn) {
        eprintln!("pkg: transaction path too long");
        return EXIT_DB;
    }
    let _batch = TxnBatch::begin(root);
    cleanup_txn(&txn, pkg.entry_count, 0);
    if mkdir(txn.as_bytes()) < 0 {
        eprintln!("pkg: cannot create transaction directory");
        return EXIT_BAD_PKG;
    }

    // Copy every file into the transaction before unlinking the first one.
    // The installed tree is therefore never modified by a failed backup.
    let mut backed = [false; MAX_ENTRIES];
    let mut backup_count = 0usize;
    for i in 0..pkg.entry_count {
        if !present[i] {
            continue;
        }
        let mut full = Path::new();
        let mut bpath = Path::new();
        if !join_path(root, pkg.entry_path(i), &mut full)
            || !txn_path(&txn, b"b", i, &mut bpath)
        {
            cleanup_txn(&txn, pkg.entry_count, 0);
            eprintln!("pkg: transaction path too long");
            return EXIT_BAD_PKG;
        }
        if let Err(e) = copy_file(full.as_bytes(), bpath.as_bytes()) {
            cleanup_txn(&txn, pkg.entry_count, 0);
            eprintln!("pkg: cannot back up {}: {}", as_str(pkg.entry_path(i)), e);
            return EXIT_BAD_PKG;
        }
        backed[i] = true;
        backup_count += 1;
        if fault_hit(fault, Fault::Backup(backup_count), backup_count) {
            cleanup_txn(&txn, pkg.entry_count, 0);
            eprintln!("pkg: injected test fault after {} remove backup(s)", backup_count);
            return EXIT_BAD_PKG;
        }
    }

    let mut removed = 0usize;
    let mut unlinked = [false; MAX_ENTRIES];
    for i in 0..pkg.entry_count {
        if !backed[i] {
            continue;
        }
        let mut full = Path::new();
        if !join_path(root, pkg.entry_path(i), &mut full) {
            continue;
        }
        let u = unlink(full.as_bytes());
        if u < 0 && u != ENOENT {
            eprintln!(
                "pkg: cannot remove {}: {}",
                as_str(pkg.entry_path(i)),
                err_text(u)
            );
            for j in 0..pkg.entry_count {
                if !unlinked[j] {
                    continue;
                }
                let mut dst = Path::new();
                let mut b = Path::new();
                if join_path(root, pkg.entry_path(j), &mut dst)
                    && txn_path(&txn, b"b", j, &mut b)
                {
                    if !restore_backup(&b, &dst, pkg.entries[j].mode) {
                        eprintln!(
                            "pkg: rollback could not restore {}",
                            as_str(pkg.entry_path(j))
                        );
                    }
                }
            }
            cleanup_txn(&txn, pkg.entry_count, 0);
            return EXIT_BAD_PKG;
        }
        unlinked[i] = true;
        removed += 1;
        if fault_hit(fault, Fault::Unlink(removed), removed) {
            eprintln!("pkg: injected test fault after {} removed file(s)", removed);
            for j in 0..pkg.entry_count {
                if !unlinked[j] {
                    continue;
                }
                let mut dst = Path::new();
                let mut b = Path::new();
                if join_path(root, pkg.entry_path(j), &mut dst)
                    && txn_path(&txn, b"b", j, &mut b)
                {
                    if !restore_backup(&b, &dst, pkg.entries[j].mode) {
                        eprintln!(
                            "pkg: rollback could not restore {}",
                            as_str(pkg.entry_path(j))
                        );
                    }
                }
            }
            cleanup_txn(&txn, pkg.entry_count, 0);
            return EXIT_BAD_PKG;
        }
    }

    // Remove the manifest only after every payload is gone.  If this fails,
    // restore the files from the transaction backups and leave the package
    // installed and retryable.
    let mut mpath = Path::new();
    if !manifest_path(root, name, &mut mpath) {
        eprintln!("pkg: manifest path too long");
        return EXIT_DB;
    }
    if fault_hit(fault, Fault::RemoveManifest, 0) {
        eprintln!("pkg: injected test fault before manifest removal");
        for i in 0..pkg.entry_count {
            if !unlinked[i] {
                continue;
            }
            let mut dst = Path::new();
            let mut b = Path::new();
            if join_path(root, pkg.entry_path(i), &mut dst)
                && txn_path(&txn, b"b", i, &mut b)
                && !restore_backup(&b, &dst, pkg.entries[i].mode)
            {
                eprintln!("pkg: rollback could not restore {}", as_str(pkg.entry_path(i)));
            }
        }
        cleanup_txn(&txn, pkg.entry_count, 0);
        return EXIT_BAD_PKG;
    }
    let u = unlink(mpath.as_bytes());
    if u < 0 {
        eprintln!("pkg: cannot remove manifest: {}", err_text(u));
        for i in 0..pkg.entry_count {
            if !unlinked[i] {
                continue;
            }
            let mut dst = Path::new();
            let mut b = Path::new();
            if join_path(root, pkg.entry_path(i), &mut dst)
                && txn_path(&txn, b"b", i, &mut b)
                && !restore_backup(&b, &dst, pkg.entries[i].mode)
            {
                eprintln!("pkg: rollback could not restore {}", as_str(pkg.entry_path(i)));
            }
        }
        cleanup_txn(&txn, pkg.entry_count, 0);
        return EXIT_BAD_PKG;
    }

    if let Err(e) = db_update_remove(root, name) {
        eprintln!("pkg: cannot commit installed database: {}", e);
        // Put the package back: files are still in the transaction backups,
        // and the manifest can be regenerated from the in-memory record.
        for i in 0..pkg.entry_count {
            if !unlinked[i] {
                continue;
            }
            let mut dst = Path::new();
            let mut b = Path::new();
            if join_path(root, pkg.entry_path(i), &mut dst)
                && txn_path(&txn, b"b", i, &mut b)
                && !restore_backup(&b, &dst, pkg.entries[i].mode)
            {
                eprintln!("pkg: rollback could not restore {}", as_str(pkg.entry_path(i)));
            }
        }
        if let Err(e) = write_manifest(&pkg, mpath.as_bytes()) {
            eprintln!("pkg: rollback could not restore the manifest: {}", e);
        }
        cleanup_txn(&txn, pkg.entry_count, 0);
        return EXIT_DB;
    }

    // Remove only directories this package created, deepest first (the
    // manifest records them in creation order).  ENOTEMPTY is expected when
    // the user put something else there.
    let mut d = pkg.dir_count;
    while d > 0 {
        d -= 1;
        let mut full = Path::new();
        if !join_path(root, pkg.dir_path(d), &mut full) {
            continue;
        }
        let mut parent = Path::new();
        if parent_path(&full, &mut parent) && no_symlink_components(parent.as_bytes()).is_ok() {
            rmdir(full.as_bytes());
        }
    }
    cleanup_txn(&txn, pkg.entry_count, 0);

    println!(
        "pkg: removed {} {} ({} files{})",
        as_str(pkg.name_bytes()),
        as_str(pkg.version_bytes()),
        Dec(removed as i64),
        if missing > 0 {
            " + missing files skipped"
        } else {
            ""
        }
    );
    EXIT_OK
}

/// Bulk verification read size.  `O_DIRECT` bypasses the page cache, so one
/// 1 MiB request reaches FFS2 as contiguous blocked runs instead of 256
/// separate 4 KiB page fills.
const CHECK_CHUNK: usize = 1024 * 1024;
/// Initial capacity of the flat file index.  It grows by doubling, so a
/// typical 26-package tree allocates ~2 MiB instead of reserving the
/// theoretical 512-entry-per-package maximum.
const CHECK_INDEX_INIT: usize = 1024;

/// One installed file in the flat check index.  Paths are inline (the format
/// limit is 200 bytes) and the package id is retained only for the duplicate
/// ownership diagnostic.
#[repr(C)]
#[derive(Clone, Copy)]
struct CheckRec {
    path: [u8; MAX_PATH],
    path_len: u16,
    pkg: u16,
    size: u64,
    crc: u32,
    _pad: u32,
}

const CHECK_REC_EMPTY: CheckRec = CheckRec {
    path: [0; MAX_PATH],
    path_len: 0,
    pkg: 0,
    size: 0,
    crc: 0,
    _pad: 0,
};

impl CheckRec {
    fn path_bytes(&self) -> &[u8] {
        &self.path[..self.path_len as usize]
    }
}

/// Flat manifest index allocated in the native mmap arena.  Keeping it off
/// the 2 MiB user stack lets `pkg check` hold every installed file record at
/// once, so duplicate ownership is one hash pass and payloads are verified in
/// a second sequential pass instead of re-reading manifests O(n²).
struct CheckIndex {
    ptr: *mut CheckRec,
    cap: usize,
    count: usize,
}

impl CheckIndex {
    fn new() -> Option<Self> {
        let bytes = CHECK_INDEX_INIT * core::mem::size_of::<CheckRec>();
        let p = mmap(bytes, PROT_READ | PROT_WRITE);
        if p < 0 {
            return None;
        }
        Some(CheckIndex {
            ptr: p as *mut CheckRec,
            cap: CHECK_INDEX_INIT,
            count: 0,
        })
    }

    fn rec(&self, i: usize) -> &CheckRec {
        unsafe { &*self.ptr.add(i) }
    }

    fn grow(&mut self) -> bool {
        let new_cap = self.cap.saturating_mul(2);
        if new_cap <= self.cap {
            return false;
        }
        let bytes = new_cap
            .checked_mul(core::mem::size_of::<CheckRec>())
            .unwrap_or(0);
        if bytes == 0 {
            return false;
        }
        let p = mmap(bytes, PROT_READ | PROT_WRITE);
        if p < 0 {
            return false;
        }
        unsafe {
            core::ptr::copy_nonoverlapping(
                self.ptr as *const u8,
                p as *mut u8,
                self.count * core::mem::size_of::<CheckRec>(),
            );
            munmap(self.ptr as usize, self.cap * core::mem::size_of::<CheckRec>());
        }
        self.ptr = p as *mut CheckRec;
        self.cap = new_cap;
        true
    }

    fn push(&mut self, path: &[u8], size: u64, crc: u32, pkg: usize) -> bool {
        if self.count == self.cap && !self.grow() {
            return false;
        }
        let r = unsafe { &mut *self.ptr.add(self.count) };
        *r = CHECK_REC_EMPTY;
        r.path[..path.len()].copy_from_slice(path);
        r.path_len = path.len() as u16;
        r.pkg = pkg as u16;
        r.size = size;
        r.crc = crc;
        self.count += 1;
        true
    }

    /// Find the first duplicate path with a collision-verified open-addressed
    /// table.  `None` means every path is owned at most once.
    fn duplicate(&self) -> Result<Option<(usize, usize)>, ()> {
        let slots = match self
            .count
            .saturating_mul(2)
            .checked_next_power_of_two()
        {
            Some(n) => n.max(256),
            None => return Err(()),
        };
        let bytes = match slots.checked_mul(core::mem::size_of::<u32>()) {
            Some(n) if n != 0 => n,
            _ => return Err(()),
        };
        let p = mmap(bytes, PROT_READ | PROT_WRITE);
        if p < 0 {
            return Err(());
        }
        let table = unsafe { core::slice::from_raw_parts_mut(p as *mut u32, slots) };
        let mask = slots - 1;
        let mut found = None;
        for i in 0..self.count {
            let path = self.rec(i).path_bytes();
            let mut slot = (path_hash(path) as usize) & mask;
            loop {
                let v = table[slot];
                if v == 0 {
                    table[slot] = (i + 1) as u32;
                    break;
                }
                let j = (v - 1) as usize;
                if self.rec(j).path_bytes() == path {
                    found = Some((j, i));
                    break;
                }
                slot = (slot + 1) & mask;
            }
            if found.is_some() {
                break;
            }
        }
        unsafe {
            munmap(p as usize, bytes);
        }
        Ok(found)
    }
}

fn path_hash(path: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in path {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VerifyFailure {
    Read,
    Size,
    Crc,
}

/// Stream one file through CRC-32C.  The descriptor is expected to carry
/// `O_DIRECT` and `O_NO_SYMLINKS`; `fstat` bounds the read and a one-byte EOF
/// probe rejects a file that grew after the manifest was written.
fn verify_file(
    fd: usize,
    expected_size: u64,
    expected_crc: u32,
    buf: &mut [u8],
) -> Result<(u64, usize), VerifyFailure> {
    let mut st = FsStat {
        size: 0,
        kind: 2,
        _pad: 0,
    };
    if fstat(fd, &mut st) < 0 || st.kind != 0 {
        return Err(VerifyFailure::Read);
    }
    if st.size != expected_size {
        return Err(VerifyFailure::Size);
    }
    let mut crc_state = Crc32c::new();
    let mut actual = 0u64;
    let mut reads = 0usize;
    while actual < expected_size {
        let want = core::cmp::min(buf.len() as u64, expected_size - actual) as usize;
        reads += 1;
        let r = read(fd, &mut buf[..want]);
        if r == EINTR {
            continue;
        }
        if r < 0 {
            return Err(VerifyFailure::Read);
        }
        if r == 0 {
            return Err(VerifyFailure::Size);
        }
        let n = r as usize;
        crc_state.update(&buf[..n]);
        actual += n as u64;
        if actual > expected_size {
            return Err(VerifyFailure::Size);
        }
    }
    // A concurrent append or a replaced file must not slip past an exact-size
    // manifest.  The probe is one syscall per file and reads at most 1 byte.
    let mut probe = [0u8; 1];
    reads += 1;
    let r = read(fd, &mut probe);
    if r > 0 {
        return Err(VerifyFailure::Size);
    }
    if r < 0 && r != EINTR {
        return Err(VerifyFailure::Read);
    }
    if crc_state.finish() != expected_crc {
        return Err(VerifyFailure::Crc);
    }
    Ok((actual, reads))
}

/// Audit the whole package database against the filesystem.  This is the
/// consistency command: it is read-only, verifies every manifest and every
/// installed payload (size + CRC-32C), rejects duplicate ownership and
/// reports leftover transaction/staging names.
///
/// Unlike the per-package walk, this builds a flat manifest index first (one
/// parse per manifest, no O(n²) re-reads) and then streams every payload with
/// `O_DIRECT` + `O_NO_SYMLINKS` in 1 MiB chunks.  A 955 MiB installed tree
/// therefore reaches FFS2 as ~1,000 large reads and one atomic path walk per
/// file, not ~250,000 page-cache fills plus readlink walks over every parent.
fn check_package(root: &Path) -> i32 {
    let started = clock_monotonic_ns();
    let names = match list_manifests(root) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("pkg: {}", e);
            return EXIT_DB;
        }
    };
    if names.truncated {
        eprintln!("pkg: check FAIL: package database is truncated at 32 entries");
        return EXIT_DB;
    }

    let mut index = match CheckIndex::new() {
        Some(i) => i,
        None => {
            eprintln!("pkg: check FAIL: index out of memory");
            return EXIT_DB;
        }
    };
    let _mark = ArenaMark::new();
    let pkg = new_pkg();
    let mut checked = 0usize;
    for i in 0..names.count {
        match read_manifest_by_name(root, names.name(i), pkg) {
            Ok(()) if pkg.name_bytes() == names.name(i) => {}
            Ok(()) => {
                eprintln!(
                    "pkg: check FAIL: manifest {} has a mismatched name",
                    as_str(names.name(i))
                );
                return EXIT_DB;
            }
            Err(e) => {
                eprintln!("pkg: check FAIL: {}: {}", as_str(names.name(i)), e);
                return EXIT_DB;
            }
        }

        for e in 0..pkg.entry_count {
            if !index.push(pkg.entry_path(e), pkg.entries[e].size, pkg.entries[e].crc, i) {
                eprintln!("pkg: check FAIL: file index out of memory");
                return EXIT_DB;
            }
        }
        for d in 0..pkg.dir_count {
            let mut full = Path::new();
            if !join_path(root, pkg.dir_path(d), &mut full) {
                eprintln!("pkg: check FAIL: manifest path too long");
                return EXIT_DB;
            }
            if !path_is_dir(full.as_bytes()) {
                eprintln!(
                    "pkg: check FAIL {}: recorded directory is missing",
                    as_str(pkg.dir_path(d))
                );
                return EXIT_DB;
            }
        }
        checked += 1;
    }

    match index.duplicate() {
        Ok(Some((a, b))) => {
            let ra = index.rec(a);
            let rb = index.rec(b);
            eprintln!(
                "pkg: check FAIL: {} is owned by both {} and {}",
                as_str(ra.path_bytes()),
                as_str(names.name(ra.pkg as usize)),
                as_str(names.name(rb.pkg as usize))
            );
            return EXIT_DB;
        }
        Ok(None) => {}
        Err(()) => {
            eprintln!("pkg: check FAIL: duplicate-owner table out of memory");
            return EXIT_DB;
        }
    }

    let buf_ptr = mmap(CHECK_CHUNK, PROT_READ | PROT_WRITE);
    if buf_ptr < 0 {
        eprintln!("pkg: check FAIL: check buffer out of memory");
        return EXIT_DB;
    }
    let buf: &mut [u8] =
        unsafe { core::slice::from_raw_parts_mut(buf_ptr as *mut u8, CHECK_CHUNK) };

    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut file_reads = 0usize;
    for i in 0..index.count {
        let rec = index.rec(i);
        let mut full = Path::new();
        if !join_path(root, rec.path_bytes(), &mut full) {
            eprintln!("pkg: check FAIL: manifest path too long");
            return EXIT_DB;
        }
        let fd = open(full.as_bytes(), O_RDONLY | O_DIRECT | O_NO_SYMLINKS);
        if fd < 0 {
            if fd == ELOOP {
                eprintln!(
                    "pkg: check FAIL {}: symbolic link in path",
                    as_str(rec.path_bytes())
                );
            } else {
                eprintln!(
                    "pkg: check FAIL {}: {}",
                    as_str(rec.path_bytes()),
                    err_text(fd)
                );
            }
            return EXIT_DB;
        }
        let result = verify_file(fd as usize, rec.size, rec.crc, buf);
        close(fd as usize);
        match result {
            Ok((n, reads)) => {
                files += 1;
                bytes += n;
                file_reads += reads;
            }
            Err(VerifyFailure::Size) => {
                eprintln!(
                    "pkg: check FAIL {}: size mismatch (expected {})",
                    as_str(rec.path_bytes()),
                    Dec(rec.size as i64)
                );
                return EXIT_DB;
            }
            Err(VerifyFailure::Crc) => {
                eprintln!(
                    "pkg: check FAIL {}: crc32c mismatch (expected {})",
                    as_str(rec.path_bytes()),
                    Hex(rec.crc as u64)
                );
                return EXIT_DB;
            }
            Err(VerifyFailure::Read) => {
                eprintln!(
                    "pkg: check FAIL {}: read failed",
                    as_str(rec.path_bytes())
                );
                return EXIT_DB;
            }
        }
    }
    unsafe {
        munmap(buf_ptr as usize, CHECK_CHUNK);
    }

    let mut db = Path::new();
    if db_dir(root, &mut db) {
        let mut entries = [Dirent::zeroed(); MANIFEST_ENTRIES];
        let r = readdir(db.as_bytes(), &mut entries);
        if r as usize >= MANIFEST_ENTRIES {
            eprintln!(
                "pkg: check FAIL: package database larger than the readdir window"
            );
            return EXIT_DB;
        }
        if r > 0 {
            for i in 0..r as usize {
                let n = entries[i].name_bytes();
                if n.starts_with(b".txn-")
                    || n.starts_with(b".stage-")
                    || n.starts_with(b".tmp-")
                {
                    eprintln!(
                        "pkg: check FAIL: stale transaction entry {}",
                        as_str(n)
                    );
                    return EXIT_DB;
                }
            }
        }
    }

    if let Err(e) = db_check_manifests(root) {
        eprintln!("pkg: check FAIL: {}", e);
        return EXIT_DB;
    }
    let elapsed_ms = clock_monotonic_ns().saturating_sub(started) / 1_000_000;
    println!(
        "pkg: check OK packages={} files={} bytes={} ms={} reads={}",
        Dec(checked as i64),
        Dec(files as i64),
        Dec(bytes as i64),
        Dec(elapsed_ms as i64),
        Dec(file_reads as i64)
    );
    EXIT_OK
}

fn verify_package(root: &Path, name: &[u8]) -> i32 {
    let _mark = ArenaMark::new();
    let pkg = new_pkg();
    match read_manifest_by_name(root, name, pkg) {
        Ok(()) => {}
        Err(e) => {
            eprintln!("pkg: {}: {}", as_str(name), e);
            return manifest_failure_code(root, name);
        }
    }
    if pkg.name_bytes() != name {
        eprintln!("pkg: manifest name does not match {}", as_str(name));
        return EXIT_DB;
    }
    let buf_ptr = mmap(CHECK_CHUNK, PROT_READ | PROT_WRITE);
    if buf_ptr < 0 {
        eprintln!("pkg: verify FAIL: check buffer out of memory");
        return EXIT_DB;
    }
    let buf: &mut [u8] =
        unsafe { core::slice::from_raw_parts_mut(buf_ptr as *mut u8, CHECK_CHUNK) };
    let mut checked = 0usize;
    let mut bytes = 0u64;
    for i in 0..pkg.entry_count {
        let e = &pkg.entries[i];
        let mut full = Path::new();
        if !join_path(root, pkg.entry_path(i), &mut full) {
            eprintln!("pkg: manifest path too long");
            return EXIT_DB;
        }
        let fd = open(full.as_bytes(), O_RDONLY | O_DIRECT | O_NO_SYMLINKS);
        if fd < 0 {
            if fd == ELOOP {
                eprintln!(
                    "pkg: verify FAIL {}: symbolic link in path",
                    as_str(pkg.entry_path(i))
                );
            } else {
                eprintln!(
                    "pkg: verify FAIL {}: {}",
                    as_str(pkg.entry_path(i)),
                    err_text(fd)
                );
            }
            return EXIT_DB;
        }
        let result = verify_file(fd as usize, e.size, e.crc, buf);
        close(fd as usize);
        match result {
            Ok((n, _)) => {
                checked += 1;
                bytes += n;
            }
            Err(VerifyFailure::Size) => {
                eprintln!(
                    "pkg: verify FAIL {}: size mismatch (expected {})",
                    as_str(pkg.entry_path(i)),
                    Dec(e.size as i64)
                );
                return EXIT_DB;
            }
            Err(VerifyFailure::Crc) => {
                eprintln!(
                    "pkg: verify FAIL {}: crc32c mismatch (expected {})",
                    as_str(pkg.entry_path(i)),
                    Hex(e.crc as u64)
                );
                return EXIT_DB;
            }
            Err(VerifyFailure::Read) => {
                eprintln!(
                    "pkg: verify FAIL {}: read failed",
                    as_str(pkg.entry_path(i))
                );
                return EXIT_DB;
            }
        }
    }
    unsafe {
        munmap(buf_ptr as usize, CHECK_CHUNK);
    }
    println!(
        "pkg: verify OK name={} files={} bytes={}",
        as_str(pkg.name_bytes()),
        Dec(checked as i64),
        Dec(bytes as i64)
    );
    EXIT_OK
}

fn info_package(root: &Path, name: &[u8]) -> i32 {
    let _mark = ArenaMark::new();
    let pkg = new_pkg();
    match read_manifest_by_name(root, name, pkg) {
        Ok(()) => {}
        Err(e) => {
            eprintln!("pkg: {}: {}", as_str(name), e);
            return manifest_failure_code(root, name);
        }
    }
    if pkg.name_bytes() != name {
        eprintln!("pkg: manifest name does not match {}", as_str(name));
        return EXIT_DB;
    }
    println!("name: {}", as_str(pkg.name_bytes()));
    println!("version: {}", as_str(pkg.version_bytes()));
    println!("description: {}", as_str(pkg.desc_bytes()));
    print!("deps:");
    for i in 0..pkg.dep_count {
        print!(" {}", as_str(pkg.deps[i].name_bytes()));
        if pkg.deps[i].op != REL_ANY {
            print!(" {} {}", as_str(rel_op_bytes(pkg.deps[i].op)), as_str(pkg.deps[i].version_bytes()));
        }
    }
    println!();
    println!("files: {}", Dec(pkg.entry_count as i64));
    println!("dirs: {}", Dec(pkg.dir_count as i64));
    for i in 0..pkg.entry_count {
        let e = &pkg.entries[i];
        println!(
            "file mode={:o} size={} crc32c={} path={}",
            e.mode,
            Dec(e.size as i64),
            Hex(e.crc as u64),
            as_str(pkg.entry_path(i))
        );
    }
    for i in 0..pkg.dir_count {
        println!("dir path={}", as_str(pkg.dir_path(i)));
    }
    EXIT_OK
}

fn list_packages(root: &Path) -> i32 {
    match db_list(root) {
        Ok((0, _)) => {
            println!("pkg: no packages installed");
            EXIT_OK
        }
        Ok(_) => EXIT_OK,
        Err(e) => {
            eprintln!("pkg: {}", e);
            EXIT_DB
        }
    }
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

fn usage() {
    println!("usage:");
    println!("  pkg install FILE|NAME [--root DIR] [--repo DIR] [--from-repo] [--force]");
    println!("  pkg upgrade FILE|NAME [--root DIR] [--repo DIR] [--from-repo] [--force]");
    println!("  pkg reinstall FILE [--root DIR] [--force]");
    println!("  pkg downgrade FILE [--root DIR] [--force]");
    println!("  pkg list [--available] [--root DIR] [--repo DIR]");
    println!("  pkg search [TERM] [--root DIR] [--repo DIR]");
    println!("  pkg repo add NAME DIR [--root DIR]");
    println!("  pkg repo list [--root DIR]");
    println!("  pkg repo remove NAME [--root DIR]");
    println!("  pkg info NAME [--root DIR]");
    println!("  pkg verify NAME [--root DIR]");
    println!("  pkg check [--root DIR]");
    println!("  pkg remove NAME [--root DIR]");
    println!("  pkg help");
    println!();
    println!("Local .fpkg files and local directory repositories only: no network fetch and no");
    println!("signature verification.  Repo installs verify the index SHA-256/size before the");
    println!("install transaction.  Default root is /disk.");
}

struct Args {
    root: Path,
    force: bool,
    op: Op,
    fault: Fault,
    repo: Option<Path>,
    from_repo: bool,
    available: bool,
    positional: Option<[u8; MAX_PATH]>,
    positional_len: usize,
    positional2: Option<[u8; MAX_PATH]>,
    positional2_len: usize,
}

fn set_mode(op: &mut Op, want: Op, explicit: &mut bool) -> Result<(), i32> {
    if *explicit && *op != want {
        eprintln!("pkg: conflicting install mode flags");
        return Err(EXIT_USAGE);
    }
    *op = want;
    *explicit = true;
    Ok(())
}

fn parse_args(
    argc: usize,
    argv: *const *const u8,
    start: usize,
    allow_force: bool,
    allow_mode: bool,
    allow_fault: bool,
    allow_repo: bool,
    allow_available: bool,
    max_pos: usize,
) -> Result<Args, i32> {
    let mut root_raw: [u8; MAX_PATH] = [0; MAX_PATH];
    let mut root_len = 5usize;
    root_raw[..5].copy_from_slice(b"/disk");
    let mut force = false;
    let mut op = Op::Fresh;
    let mut explicit_mode = false;
    let mut fault = Fault::None;
    let mut repo: Option<Path> = None;
    let mut from_repo = false;
    let mut available = false;
    let mut pos = [0u8; MAX_PATH];
    let mut pos_len = 0usize;
    let mut have_pos = false;
    let mut pos2 = [0u8; MAX_PATH];
    let mut pos2_len = 0usize;
    let mut have_pos2 = false;
    let mut i = start;
    while i < argc {
        let a = match unsafe { argv_get(argc, argv, i) } {
            Some(v) => v,
            None => {
                eprintln!("pkg: bad argument");
                return Err(EXIT_USAGE);
            }
        };
        if a == b"--root" {
            if i + 1 >= argc {
                eprintln!("pkg: --root requires a directory");
                return Err(EXIT_USAGE);
            }
            let v = match unsafe { argv_get(argc, argv, i + 1) } {
                Some(v) => v,
                None => return Err(EXIT_USAGE),
            };
            if v.len() > MAX_PATH {
                eprintln!("pkg: --root path too long");
                return Err(EXIT_USAGE);
            }
            root_len = v.len();
            root_raw[..root_len].copy_from_slice(v);
            i += 2;
        } else if allow_repo && a == b"--repo" {
            if i + 1 >= argc {
                eprintln!("pkg: --repo requires a directory");
                return Err(EXIT_USAGE);
            }
            let v = match unsafe { argv_get(argc, argv, i + 1) } {
                Some(v) => v,
                None => return Err(EXIT_USAGE),
            };
            if !valid_root_path(v) {
                eprintln!("pkg: --repo must be a clean absolute path");
                return Err(EXIT_USAGE);
            }
            let mut n = v.len();
            while n > 1 && v[n - 1] == b'/' {
                n -= 1;
            }
            repo = Path::from_bytes(&v[..n]);
            i += 2;
        } else if allow_repo && a == b"--from-repo" {
            from_repo = true;
            i += 1;
        } else if allow_available && a == b"--available" {
            available = true;
            i += 1;
        } else if allow_force && a == b"--force" {
            force = true;
            i += 1;
        } else if allow_mode && a == b"--upgrade" {
            set_mode(&mut op, Op::Upgrade, &mut explicit_mode)?;
            i += 1;
        } else if allow_mode && a == b"--reinstall" {
            set_mode(&mut op, Op::Reinstall, &mut explicit_mode)?;
            i += 1;
        } else if allow_mode && a == b"--downgrade" {
            set_mode(&mut op, Op::Downgrade, &mut explicit_mode)?;
            i += 1;
        } else if allow_fault && a == b"--fault" {
            if i + 1 >= argc {
                eprintln!("pkg: --fault requires a point");
                return Err(EXIT_USAGE);
            }
            let v = match unsafe { argv_get(argc, argv, i + 1) } {
                Some(v) => v,
                None => return Err(EXIT_USAGE),
            };
            fault = match parse_fault(v) {
                Some(f) => f,
                None => {
                    eprintln!("pkg: unknown --fault point {}", as_str(v));
                    return Err(EXIT_USAGE);
                }
            };
            i += 2;
        } else if !have_pos {
            if max_pos == 0 {
                eprintln!("pkg: unexpected argument {}", as_str(a));
                return Err(EXIT_USAGE);
            }
            if a.len() >= MAX_PATH {
                eprintln!("pkg: argument too long");
                return Err(EXIT_USAGE);
            }
            pos_len = a.len();
            pos[..pos_len].copy_from_slice(a);
            have_pos = true;
            i += 1;
        } else if max_pos >= 2 && !have_pos2 {
            if a.len() >= MAX_PATH {
                eprintln!("pkg: argument too long");
                return Err(EXIT_USAGE);
            }
            pos2_len = a.len();
            pos2[..pos2_len].copy_from_slice(a);
            have_pos2 = true;
            i += 1;
        } else {
            eprintln!("pkg: unexpected argument {}", as_str(a));
            return Err(EXIT_USAGE);
        }
    }
    if !valid_root_path(&root_raw[..root_len]) {
        eprintln!("pkg: --root must be a clean absolute path");
        return Err(EXIT_USAGE);
    }
    while root_len > 1 && root_raw[root_len - 1] == b'/' {
        root_len -= 1;
    }
    let root = Path::from_bytes(&root_raw[..root_len]).ok_or(EXIT_USAGE)?;
    Ok(Args {
        root,
        force,
        op,
        fault,
        repo,
        from_repo,
        available,
        positional: if have_pos {
            let mut p = [0u8; MAX_PATH];
            p[..pos_len].copy_from_slice(&pos[..pos_len]);
            Some(p)
        } else {
            None
        },
        positional_len: pos_len,
        positional2: if have_pos2 {
            let mut p = [0u8; MAX_PATH];
            p[..pos2_len].copy_from_slice(&pos2[..pos2_len]);
            Some(p)
        } else {
            None
        },
        positional2_len: pos2_len,
    })
}

fn positional_bytes<'a>(a: &'a Args) -> Option<&'a [u8]> {
    a.positional.as_ref().map(|p| &p[..a.positional_len])
}

fn positional2_bytes<'a>(a: &'a Args) -> Option<&'a [u8]> {
    a.positional2.as_ref().map(|p| &p[..a.positional2_len])
}

fn install_from_repo(
    root: &Path,
    name: &[u8],
    upgrade: bool,
    explicit_repo: Option<&[u8]>,
    pid: usize,
) -> i32 {
    if let Err(e) = db_ensure(root) {
        eprintln!("pkg: {}", e);
        return EXIT_DB;
    }
    let mut plan = Plan::empty();
    if let Err(code) = resolve_plan(root, explicit_repo, name, upgrade, &mut plan) {
        return code;
    }
    // Verify every package's size and SHA-256 before the first transaction.
    for i in 0..plan.count {
        if let Err(e) = verify_candidate_file(&plan.items[i]) {
            eprintln!(
                "pkg: refusing {} {}: {}",
                as_str(plan.items[i].name_bytes()),
                as_str(plan.items[i].version_bytes()),
                e
            );
            return EXIT_BAD_PKG;
        }
    }
    for i in 0..plan.count {
        let cand = &plan.items[i];
        let mut path = Path::new();
        if !candidate_path(cand, &mut path) {
            eprintln!("pkg: repository package path too long");
            return EXIT_BAD_PKG;
        }
        let op = if plan.action[i] == 1 {
            Op::Upgrade
        } else {
            Op::Fresh
        };
        let rc = install_package(root, path.as_bytes(), false, op, Fault::None, pid, Some(cand));
        if rc != 0 {
            return rc;
        }
        for j in 0..plan.replace_count[i] {
            let rn = &plan.replaced[i][j][..plan.replaced_len[i][j]];
            let _lock = match lock_acquire(root) {
                Ok(g) => g,
                Err(code) => return code,
            };
            if let Err(e) = db_ensure(root) {
                eprintln!("pkg: {}", e);
                return EXIT_DB;
            }
            let rc = remove_package(root, rn, Fault::None, pid, Some(cand.name_bytes()));
            if rc != 0 {
                eprintln!(
                    "pkg: {} was installed but replaced package {} could not be removed",
                    as_str(cand.name_bytes()),
                    as_str(rn)
                );
                return rc;
            }
        }
    }
    println!(
        "pkg: resolved {} package(s) from the repository",
        Dec(plan.count as i64)
    );
    EXIT_OK
}

fn repo_search(
    root: &Path,
    explicit_repo: Option<&[u8]>,
    term: &[u8],
) -> i32 {
    let mut repos = [REPO_EMPTY; MAX_REPOS];
    let n = match repos_for(root, explicit_repo, &mut repos) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("pkg: {}", e);
            return EXIT_DB;
        }
    };
    if n == 0 {
        eprintln!("pkg: no repositories configured (use `pkg repo add NAME DIR` or --repo DIR)");
        return EXIT_DB;
    }
    let mut shown = 0usize;
    for i in 0..n {
        let repo = &repos[i];
        let mut f = |c: &Cand| -> Result<(), &'static str> {
            if contains_ci(c.name_bytes(), term) || contains_ci(c.desc_bytes(), term) {
                println!(
                    "{} {} size={} installed={} repo={} {}",
                    as_str(c.name_bytes()),
                    as_str(c.version_bytes()),
                    Dec(c.size as i64),
                    Dec(c.installed_size as i64),
                    as_str(repo.name_bytes()),
                    as_str(c.desc_bytes())
                );
                shown += 1;
            }
            Ok(())
        };
        if let Err(e) = index_for_each(repo.dir_bytes(), &mut f) {
            eprintln!(
                "pkg: index error in {}: {}",
                as_str(repo.dir_bytes()),
                e
            );
            return EXIT_BAD_PKG;
        }
    }
    if shown == 0 {
        println!("pkg: no matching packages");
    }
    EXIT_OK
}

fn repo_command(
    argc: usize,
    argv: *const *const u8,
    sub: &[u8],
    pid: usize,
) -> i32 {
    let _ = pid;
    let max_pos = if sub == b"add" { 2 } else { 1 };
    let args = match parse_args(argc, argv, 3, false, false, false, false, false, max_pos) {
        Ok(a) => a,
        Err(c) => return c,
    };
    if sub == b"list" {
        if positional_bytes(&args).is_some() {
            eprintln!("pkg: repo list takes no arguments");
            return EXIT_USAGE;
        }
        let mut repos = [REPO_EMPTY; MAX_REPOS];
        let n = match repo_load(&args.root, &mut repos) {
            Ok(n) => n,
            Err(e) => {
                eprintln!("pkg: {}", e);
                return EXIT_DB;
            }
        };
        if n == 0 {
            println!("pkg: no repositories configured");
            return EXIT_OK;
        }
        for i in 0..n {
            println!(
                "{} {}",
                as_str(repos[i].name_bytes()),
                as_str(repos[i].dir_bytes())
            );
        }
        return EXIT_OK;
    }
    if sub == b"add" {
        let name = match positional_bytes(&args) {
            Some(v) if !v.is_empty() => v,
            _ => {
                eprintln!("pkg: repo add requires NAME DIR");
                return EXIT_USAGE;
            }
        };
        let dir = match positional2_bytes(&args) {
            Some(v) if !v.is_empty() => v,
            _ => {
                eprintln!("pkg: repo add requires NAME DIR");
                return EXIT_USAGE;
            }
        };
        if !valid_pkg_name(name) {
            eprintln!("pkg: invalid repository name {}", as_str(name));
            return EXIT_USAGE;
        }
        if !valid_root_path(dir) {
            eprintln!("pkg: repository DIR must be a clean absolute path");
            return EXIT_USAGE;
        }
        let mut d = match Path::from_bytes(dir) {
            Some(p) => p,
            None => return EXIT_USAGE,
        };
        while d.n > 1 && d.b[d.n - 1] == b'/' {
            d.n -= 1;
        }
        if !path_is_dir(d.as_bytes()) {
            eprintln!("pkg: repository directory not found: {}", as_str(d.as_bytes()));
            return EXIT_BAD_PKG;
        }
        let (version, count) = match index_validate(d.as_bytes()) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("pkg: index error: {}", e);
                return EXIT_BAD_PKG;
            }
        };
        let _lock = match lock_acquire(&args.root) {
            Ok(g) => g,
            Err(c) => return c,
        };
        match repo_add(&args.root, name, d.as_bytes()) {
            Ok(true) => println!(
                "pkg: repo updated {} {} (index v{}, {} packages)",
                as_str(name),
                as_str(d.as_bytes()),
                Dec(version as i64),
                Dec(count as i64)
            ),
            Ok(false) => println!(
                "pkg: repo added {} {} (index v{}, {} packages)",
                as_str(name),
                as_str(d.as_bytes()),
                Dec(version as i64),
                Dec(count as i64)
            ),
            Err(e) => {
                eprintln!("pkg: {}", e);
                return EXIT_DB;
            }
        }
        return EXIT_OK;
    }
    if sub == b"remove" {
        let name = match positional_bytes(&args) {
            Some(v) if !v.is_empty() => v,
            _ => {
                eprintln!("pkg: repo remove requires NAME");
                return EXIT_USAGE;
            }
        };
        if !valid_pkg_name(name) {
            eprintln!("pkg: invalid repository name {}", as_str(name));
            return EXIT_USAGE;
        }
        let _lock = match lock_acquire(&args.root) {
            Ok(g) => g,
            Err(c) => return c,
        };
        match repo_remove(&args.root, name) {
            Ok(()) => {
                println!("pkg: repo removed {}", as_str(name));
                return EXIT_OK;
            }
            Err(e) => {
                eprintln!("pkg: {}", e);
                return EXIT_NOT_INSTALLED;
            }
        }
    }
    eprintln!("pkg: unknown repo command {}", as_str(sub));
    EXIT_USAGE
}

fn is_repo_target(name: &[u8]) -> bool {
    !name.contains(&b'/') && !name.ends_with(b".fpkg")
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let cmd = match unsafe { argv_get(argc, argv, 1) } {
        Some(v) => v,
        None => {
            usage();
            return EXIT_USAGE;
        }
    };
    if cmd == b"help" || cmd == b"--help" || cmd == b"-h" {
        usage();
        return EXIT_OK;
    }
    let pid = getpid().max(0) as usize;
    if cmd == b"repo" {
        let sub = match unsafe { argv_get(argc, argv, 2) } {
            Some(v) => v,
            None => {
                eprintln!("pkg: repo requires add, list or remove");
                return EXIT_USAGE;
            }
        };
        return repo_command(argc, argv, sub, pid);
    }
    if cmd == b"search" {
        let args = match parse_args(argc, argv, 2, false, false, false, true, false, 1) {
            Ok(a) => a,
            Err(c) => return c,
        };
        let term = positional_bytes(&args).unwrap_or(b"");
        return repo_search(
            &args.root,
            args.repo.as_ref().map(|p| p.as_bytes()),
            term,
        );
    }
    if cmd == b"install"
        || cmd == b"upgrade"
        || cmd == b"reinstall"
        || cmd == b"downgrade"
    {
        let args = match parse_args(argc, argv, 2, true, true, true, true, false, 1) {
            Ok(a) => a,
            Err(c) => return c,
        };
        let mut op = args.op;
        let mode = if cmd == b"upgrade" {
            Op::Upgrade
        } else if cmd == b"reinstall" {
            Op::Reinstall
        } else if cmd == b"downgrade" {
            Op::Downgrade
        } else {
            op
        };
        if cmd != b"install" {
            if op != Op::Fresh && op != mode {
                eprintln!("pkg: {} does not accept a conflicting install mode", as_str(cmd));
                return EXIT_USAGE;
            }
            op = mode;
        }
        let target = match positional_bytes(&args) {
            Some(v) if !v.is_empty() => v,
            _ => {
                eprintln!("pkg: {} requires a FILE or package NAME", as_str(cmd));
                return EXIT_USAGE;
            }
        };
        let repo_target = is_repo_target(target);
        if repo_target {
            if args.from_repo && args.repo.is_some() {
                eprintln!("pkg: --from-repo and --repo are mutually exclusive");
                return EXIT_USAGE;
            }
            if cmd == b"reinstall" || cmd == b"downgrade" {
                eprintln!("pkg: {} from a repository is not supported (use install/upgrade)", as_str(cmd));
                return EXIT_USAGE;
            }
            if args.force || args.fault != Fault::None {
                eprintln!("pkg: --force/--fault apply to local FILE installs only");
                return EXIT_USAGE;
            }
            if cmd == b"install" && op != Op::Fresh {
                eprintln!("pkg: repository install does not accept an explicit mode flag");
                return EXIT_USAGE;
            }
            if !valid_pkg_name(target) {
                eprintln!("pkg: invalid package name {}", as_str(target));
                return EXIT_USAGE;
            }
            let upgrade = cmd == b"upgrade";
            return install_from_repo(
                &args.root,
                target,
                upgrade,
                args.repo.as_ref().map(|p| p.as_bytes()),
                pid,
            );
        }
        if args.from_repo {
            eprintln!("pkg: --from-repo requires a package NAME, not a FILE");
            return EXIT_USAGE;
        }
        if args.repo.is_some() {
            eprintln!("pkg: --repo applies to repository NAME installs, not a local FILE");
            return EXIT_USAGE;
        }
        return install_package(&args.root, target, args.force, op, args.fault, pid, None);
    }
    if cmd == b"list" || cmd == b"info" || cmd == b"verify" || cmd == b"remove" || cmd == b"check" {
        let allow_fault = cmd == b"remove";
        let allow_repo = cmd == b"list";
        let allow_available = cmd == b"list";
        let max_pos = if cmd == b"list" || cmd == b"check" { 0 } else { 1 };
        let args = match parse_args(
            argc,
            argv,
            2,
            false,
            false,
            allow_fault,
            allow_repo,
            allow_available,
            max_pos,
        ) {
            Ok(a) => a,
            Err(c) => return c,
        };
        let pos = positional_bytes(&args);
        if cmd == b"list" {
            if pos.is_some() {
                eprintln!("pkg: list takes no name");
                return EXIT_USAGE;
            }
            if args.available {
                return repo_search(
                    &args.root,
                    args.repo.as_ref().map(|p| p.as_bytes()),
                    b"",
                );
            }
            if let Err(e) = db_ensure(&args.root) {
                eprintln!("pkg: {}", e);
                return EXIT_DB;
            }
            return list_packages(&args.root);
        }
        if cmd == b"check" {
            if pos.is_some() {
                eprintln!("pkg: check takes no name");
                return EXIT_USAGE;
            }
            if let Err(e) = db_ensure(&args.root) {
                eprintln!("pkg: {}", e);
                return EXIT_DB;
            }
            return check_package(&args.root);
        }
        let name = match pos {
            Some(v) if !v.is_empty() => v,
            _ => {
                eprintln!("pkg: {} requires a package NAME", as_str(cmd));
                return EXIT_USAGE;
            }
        };
        if !valid_pkg_name(name) {
            eprintln!("pkg: invalid package name {}", as_str(name));
            return EXIT_USAGE;
        }
        if cmd == b"info" {
            return info_package(&args.root, name);
        }
        if cmd == b"verify" {
            return verify_package(&args.root, name);
        }
        if !path_exists(args.root.as_bytes()) {
            eprintln!("pkg: {} is not installed", as_str(name));
            return EXIT_NOT_INSTALLED;
        }
        let _lock = match lock_acquire(&args.root) {
            Ok(g) => g,
            Err(c) => return c,
        };
        if let Err(e) = db_ensure(&args.root) {
            eprintln!("pkg: {}", e);
            return EXIT_DB;
        }
        return remove_package(&args.root, name, args.fault, pid, None);
    }
    eprintln!("pkg: unknown command {}", as_str(cmd));
    usage();
    EXIT_USAGE
}
