//! In-memory VFS: initrd files (read-only) plus a writable tmpfs-like tree.

use crate::heap;
use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

pub const MAX_NODES: usize = 1024;
pub const NAME_MAX: usize = 64;
const NO_NODE: u16 = u16::MAX;
const INITRD_MAGIC: u64 = 0x54494E4952524546;

#[repr(C)]
pub struct Node {
    pub used: bool,
    pub is_dir: bool,
    pub writable: bool,
    pub parent: u16,
    pub first_child: u16,
    pub next_sibling: u16,
    pub name: [u8; NAME_MAX],
    pub data: *mut u8,
    pub size: u32,
    pub cap: u32,
    /// 0 = memory/initrd node, 1 = FerrumFS-backed node.
    pub backend: u8,
    pub _pad: u8,
    pub disk_ino: u32,
}

impl Node {
    pub const fn new() -> Self {
        Node {
            used: false,
            is_dir: false,
            writable: false,
            parent: NO_NODE,
            first_child: NO_NODE,
            next_sibling: NO_NODE,
            name: [0; NAME_MAX],
            data: ptr::null_mut(),
            size: 0,
            cap: 0,
            backend: 0,
            _pad: 0,
            disk_ino: 0,
        }
    }
}

static mut NODES: [Node; MAX_NODES] = [const { Node::new() }; MAX_NODES];
static mut INITIALIZED: bool = false;
static mut DISK_ROOT: u16 = NO_NODE;

pub unsafe fn init() -> Result<(), &'static str> {
    for n in NODES.iter_mut() {
        *n = Node::new();
    }
    NODES[0].used = true;
    NODES[0].is_dir = true;
    NODES[0].name[0] = b'/';
    NODES[0].parent = NO_NODE;
    DISK_ROOT = NO_NODE;

    // v2 containers are decompressed once (PMM-backed, retained for the
    // kernel lifetime); plain v1 archives are returned in place.
    let initrd = crate::initrd::image()?;

    if initrd.len() < 24 {
        return Err("initrd too small");
    }
    let magic = u64::from_le_bytes(initrd[0..8].try_into().unwrap());
    if magic != INITRD_MAGIC {
        return Err("bad initrd magic");
    }
    let version = u32::from_le_bytes(initrd[8..12].try_into().unwrap());
    if version != 1 {
        return Err("bad initrd version");
    }
    let count = u32::from_le_bytes(initrd[12..16].try_into().unwrap()) as usize;
    if count > 128 {
        return Err("initrd entry count");
    }
    let table = 24usize;
    if initrd.len() < table + count * 88 {
        return Err("initrd truncated");
    }
    for i in 0..count {
        let off = table + i * 88;
        let name_bytes = &initrd[off..off + 64];
        let name_len = name_bytes.iter().position(|&b| b == 0).unwrap_or(64);
        if name_len == 0 || name_bytes[0] != b'/' {
            return Err("bad initrd path");
        }
        let name = core::str::from_utf8(&name_bytes[..name_len]).map_err(|_| "non-utf8 path")?;
        let data_off = u64::from_le_bytes(initrd[off + 64..off + 72].try_into().unwrap()) as usize;
        let size = u64::from_le_bytes(initrd[off + 72..off + 80].try_into().unwrap()) as usize;
        let mode = u32::from_le_bytes(initrd[off + 80..off + 84].try_into().unwrap());
        if data_off > initrd.len() || size > initrd.len() - data_off {
            return Err("initrd data out of range");
        }
        if mode == 1 {
            let _ = mkdir_p(name)?;
        } else {
            let idx = create_file_p(name)?;
            let n = &mut NODES[idx as usize];
            n.data = initrd.as_ptr().add(data_off) as *mut u8;
            n.size = size as u32;
            n.cap = size as u32;
            n.writable = false;
            if n.parent != NO_NODE {
                NODES[n.parent as usize].writable = true;
            }
        }
    }
    // Writable scratch space.
    let _ = mkdir_p("/tmp");
    let _ = mkdir_p("/dev");
    let _ = create_file_p("/etc/motd");
    if let Some(idx) = lookup("/etc/motd") {
        // Ensure a default message exists even if the initrd was minimal.
        if NODES[idx as usize].size == 0 {
            let msg = b"Welcome to FerrumOS, a monolithic Rust kernel.\n";
            write_node(idx, msg);
        }
    }
    INITIALIZED = true;
    Ok(())
}

/// Attach the persistent FerrumFS tree at `/disk`.  Must be called after
/// both `vfs::init()` and `diskfs::init()` (the latter needs the ATA driver).
pub fn mount_disk() -> bool {
    unsafe {
        if !crate::diskfs::mounted() {
            return false;
        }
        if DISK_ROOT != NO_NODE {
            return true;
        }
        match create_node(0, b"disk", true) {
            Some(idx) => {
                NODES[idx as usize].backend = 1;
                NODES[idx as usize].disk_ino = 1;
                NODES[idx as usize].writable = true;
                DISK_ROOT = idx;
                true
            }
            None => false,
        }
    }
}

pub fn initialized() -> bool {
    unsafe { INITIALIZED }
}

fn name_of(n: &Node) -> &[u8] {
    let len = n.name.iter().position(|&b| b == 0).unwrap_or(NAME_MAX);
    &n.name[..len]
}

unsafe fn alloc_node() -> Option<u16> {
    for i in 0..MAX_NODES {
        if !NODES[i].used {
            NODES[i] = Node::new();
            NODES[i].used = true;
            return Some(i as u16);
        }
    }
    None
}

unsafe fn find_child(parent: u16, name: &[u8]) -> Option<u16> {
    if parent as usize >= MAX_NODES {
        return None;
    }
    let mut cur = NODES[parent as usize].first_child;
    while cur != NO_NODE {
        let n = &NODES[cur as usize];
        if name_of(n) == name {
            return Some(cur);
        }
        cur = n.next_sibling;
    }
    None
}

unsafe fn link_child(parent: u16, child: u16) {
    let c = &mut NODES[child as usize];
    c.parent = parent;
    c.next_sibling = NODES[parent as usize].first_child;
    NODES[parent as usize].first_child = child;
}

pub unsafe fn create_node(parent: u16, name: &[u8], is_dir: bool) -> Option<u16> {
    if name.is_empty() || name.len() >= NAME_MAX {
        return None;
    }
    if find_child(parent, name).is_some() {
        return None;
    }
    let idx = alloc_node()?;
    {
        let n = &mut NODES[idx as usize];
        n.is_dir = is_dir;
        n.writable = !is_dir;
        n.name[..name.len()].copy_from_slice(name);
    }
    link_child(parent, idx);
    Some(idx)
}

unsafe fn lookup_parent(path: &str) -> Option<(u16, &str)> {
    let trimmed = path.trim_start_matches('/');
    if trimmed.is_empty() {
        return Some((0, ""));
    }
    let (parent_path, name) = match trimmed.rfind('/') {
        Some(pos) => (&trimmed[..pos], &trimmed[pos + 1..]),
        None => ("", trimmed),
    };
    let parent = if parent_path.is_empty() {
        0
    } else {
        lookup(parent_path)?
    };
    if !NODES[parent as usize].is_dir || name.is_empty() {
        return None;
    }
    Some((parent, name))
}

pub unsafe fn mkdir_p(path: &str) -> Result<u16, &'static str> {
    if let Some(rest) = path.strip_prefix("/disk/") {
        if crate::diskfs::mounted() {
            crate::diskfs::create_dir(rest).map_err(|_| "disk mkdir failed")?;
            return lookup(path).ok_or("disk mkdir failed");
        }
    }
    let mut cur = 0u16;
    for comp in path.split('/').filter(|s| !s.is_empty() && *s != ".") {
        if let Some(idx) = find_child(cur, comp.as_bytes()) {
            if !NODES[idx as usize].is_dir {
                return Err("not a directory");
            }
            cur = idx;
        } else {
            let idx = create_node(cur, comp.as_bytes(), true).ok_or("no inodes")?;
            cur = idx;
        }
    }
    Ok(cur)
}

pub unsafe fn create_file_p(path: &str) -> Result<u16, &'static str> {
    if let Some(idx) = lookup(path) {
        if NODES[idx as usize].is_dir {
            return Err("is a directory");
        }
        return Ok(idx);
    }
    if let Some(rest) = path.strip_prefix("/disk/") {
        if crate::diskfs::mounted() {
            crate::diskfs::write(rest, &[]).map_err(|_| "disk create failed")?;
            return lookup(path).ok_or("disk create failed");
        }
    }
    let (parent, name) = lookup_parent(path).ok_or("bad path")?;
    create_node(parent, name.as_bytes(), false).ok_or("no inodes")
}

fn is_disk(idx: u16) -> bool {
    unsafe {
        (idx as usize) < MAX_NODES && NODES[idx as usize].used && NODES[idx as usize].backend == 1
    }
}

/// Path of a node expressed relative to the FerrumFS root (the VFS mount
/// prefix `/disk` is stripped): `/disk` -> `/`, `/disk/docs` -> `/docs`.
unsafe fn disk_path(idx: u16, out: &mut [u8; 160]) -> Option<usize> {
    let n = path_string(idx, out);
    if n == 0 {
        return None;
    }
    const PREFIX: &[u8] = b"/disk";
    if n == PREFIX.len() {
        out[0] = b'/';
        Some(1)
    } else if n > PREFIX.len() && out[..PREFIX.len()] == *PREFIX && out[PREFIX.len()] == b'/' {
        let rel = n - PREFIX.len();
        out.copy_within(PREFIX.len()..n, 0);
        Some(rel)
    } else {
        None
    }
}

unsafe fn update_disk_node(parent: u16, comp: &str, st: crate::ferrumfs::Stat) -> u16 {
    let name = comp.as_bytes();
    let idx = if let Some(i) = find_child(parent, name) {
        i
    } else {
        match create_node(parent, name, st.mode & crate::ferrumfs::S_IFMT == crate::ferrumfs::S_IFDIR) {
            Some(i) => i,
            None => return NO_NODE,
        }
    };
    let n = &mut NODES[idx as usize];
    n.backend = 1;
    n.disk_ino = st.ino;
    n.is_dir = st.mode & crate::ferrumfs::S_IFMT == crate::ferrumfs::S_IFDIR;
    n.size = st.size;
    n.writable = true;
    idx
}

unsafe fn lookup_disk(rest: &str) -> Option<u16> {
    let root = DISK_ROOT;
    if root == NO_NODE || !crate::diskfs::mounted() {
        return None;
    }
    if rest.is_empty() {
        return Some(root);
    }
    let mut cur = root;
    let mut path = [0u8; 160];
    let mut plen = 0usize;
    for comp in rest.split('/').filter(|s| !s.is_empty() && *s != ".") {
        if comp == ".." {
            let p = NODES[cur as usize].parent;
            if p != NO_NODE && p != 0 {
                cur = p;
            } else {
                cur = root;
            }
            continue;
        }
        if plen + 1 + comp.len() >= path.len() {
            return None;
        }
        path[plen] = b'/';
        plen += 1;
        path[plen..plen + comp.len()].copy_from_slice(comp.as_bytes());
        plen += comp.len();
        let full = core::str::from_utf8(&path[..plen]).ok()?;
        let st = crate::diskfs::lookup(full)?;
        cur = update_disk_node(cur, comp, st);
        if cur == NO_NODE {
            return None;
        }
    }
    Some(cur)
}

pub unsafe fn lookup(path: &str) -> Option<u16> {
    if path == "/" || path.is_empty() {
        return Some(0);
    }
    if path == "/disk" {
        return if DISK_ROOT != NO_NODE { Some(DISK_ROOT) } else { None };
    }
    if let Some(rest) = path.strip_prefix("/disk/") {
        return lookup_disk(rest);
    }
    let mut cur = 0u16;
    for comp in path.split('/').filter(|s| !s.is_empty()) {
        if comp == "." {
            continue;
        }
        if comp == ".." {
            let p = NODES[cur as usize].parent;
            if p != NO_NODE {
                cur = p;
            }
            continue;
        }
        cur = find_child(cur, comp.as_bytes())?;
    }
    Some(cur)
}

pub fn node(idx: u16) -> Option<&'static Node> {
    unsafe {
        if idx as usize >= MAX_NODES || !NODES[idx as usize].used {
            None
        } else {
            Some(&NODES[idx as usize])
        }
    }
}

pub fn node_mut(idx: u16) -> Option<&'static mut Node> {
    unsafe {
        if idx as usize >= MAX_NODES || !NODES[idx as usize].used {
            None
        } else {
            Some(&mut NODES[idx as usize])
        }
    }
}

pub fn node_name(idx: u16) -> &'static [u8] {
    node(idx).map(name_of).unwrap_or(b"?")
}

pub fn first_child(dir: u16) -> u16 {
    if is_disk(dir) && is_dir(dir) {
        unsafe {
            let mut path = [0u8; 160];
            if let Some(n) = disk_path(dir, &mut path) {
                if let Ok(s) = core::str::from_utf8(&path[..n]) {
                    let _ = crate::diskfs::list(s, |name, ino, isdir| {
                        if name == "." || name == ".." || name.is_empty() {
                            return;
                        }
                        let idx = if let Some(i) = find_child(dir, name.as_bytes()) {
                            i
                        } else {
                            match create_node(dir, name.as_bytes(), isdir) {
                                Some(i) => i,
                                None => return,
                            }
                        };
                        NODES[idx as usize].backend = 1;
                        NODES[idx as usize].disk_ino = ino;
                        NODES[idx as usize].is_dir = isdir;
                        NODES[idx as usize].writable = true;
                    });
                }
            }
        }
    }
    node(dir).map(|n| n.first_child).unwrap_or(NO_NODE)
}

pub fn next_sibling(idx: u16) -> u16 {
    node(idx).map(|n| n.next_sibling).unwrap_or(NO_NODE)
}

pub fn is_dir(idx: u16) -> bool {
    node(idx).map(|n| n.is_dir).unwrap_or(false)
}

pub fn size(idx: u16) -> usize {
    if is_disk(idx) {
        unsafe {
            let mut path = [0u8; 160];
            if let Some(n) = disk_path(idx, &mut path) {
                if let Ok(s) = core::str::from_utf8(&path[..n]) {
                    if let Some(st) = crate::diskfs::lookup(s) {
                        return st.size as usize;
                    }
                }
            }
        }
    }
    node(idx).map(|n| n.size as usize).unwrap_or(0)
}

pub fn data_slice(idx: u16) -> Option<&'static [u8]> {
    let n = node(idx)?;
    unsafe { Some(core::slice::from_raw_parts(n.data, n.size as usize)) }
}

pub unsafe fn write_node(idx: u16, data: &[u8]) -> Result<(), &'static str> {
    if idx as usize >= MAX_NODES || !NODES[idx as usize].used {
        return Err("no such file");
    }
    {
        let n = &NODES[idx as usize];
        if n.is_dir {
            return Err("is a directory");
        }
        if n.backend == 1 {
            let mut path = [0u8; 160];
            let Some(len) = disk_path(idx, &mut path) else { return Err("bad disk path") };
            let Ok(s) = core::str::from_utf8(&path[..len]) else { return Err("bad disk path") };
            if crate::diskfs::write(s, data).is_err() {
                return Err("disk write failed");
            }
            NODES[idx as usize].size = data.len() as u32;
            return Ok(());
        }
    }
    let old_size = NODES[idx as usize].size as usize;
    let old_cap = NODES[idx as usize].cap as usize;
    if data.len() > old_cap || !NODES[idx as usize].writable {
        // Copy-on-write for initrd files, reallocation for writable files.
        let mut new_cap = data.len().max(256);
        new_cap = new_cap.next_power_of_two();
        let new_buf = heap::kmalloc(new_cap);
        if new_buf.is_null() {
            return Err("out of memory");
        }
        if !NODES[idx as usize].data.is_null() && old_size > 0 {
            ptr::copy_nonoverlapping(NODES[idx as usize].data, new_buf, old_size.min(data.len()));
        }
        if NODES[idx as usize].writable && !NODES[idx as usize].data.is_null() {
            heap::kfree(NODES[idx as usize].data);
        }
        NODES[idx as usize].data = new_buf;
        NODES[idx as usize].cap = new_cap as u32;
        NODES[idx as usize].writable = true;
    }
    if !data.is_empty() {
        ptr::copy_nonoverlapping(data.as_ptr(), NODES[idx as usize].data, data.len());
    }
    NODES[idx as usize].size = data.len() as u32;
    Ok(())
}

pub unsafe fn unlink(path: &str) -> Result<(), &'static str> {
    let idx = lookup(path).ok_or("no such file")?;
    if is_disk(idx) {
        let mut p = [0u8; 160];
        let Some(n) = disk_path(idx, &mut p) else { return Err("bad disk path") };
        let Ok(s) = core::str::from_utf8(&p[..n]) else { return Err("bad disk path") };
        crate::diskfs::unlink(s).map_err(|_| "disk unlink failed")?;
    }
    if idx == 0 {
        return Err("cannot remove /");
    }
    if NODES[idx as usize].is_dir && NODES[idx as usize].first_child != NO_NODE {
        return Err("directory not empty");
    }
    let parent = NODES[idx as usize].parent;
    if parent == NO_NODE {
        return Err("bad node");
    }
    let mut prev = NO_NODE;
    let mut cur = NODES[parent as usize].first_child;
    while cur != NO_NODE {
        if cur == idx {
            if prev == NO_NODE {
                NODES[parent as usize].first_child = NODES[cur as usize].next_sibling;
            } else {
                NODES[prev as usize].next_sibling = NODES[cur as usize].next_sibling;
            }
            if NODES[idx as usize].writable && !NODES[idx as usize].data.is_null() {
                heap::kfree(NODES[idx as usize].data);
            }
            NODES[idx as usize] = Node::new();
            return Ok(());
        }
        prev = cur;
        cur = NODES[cur as usize].next_sibling;
    }
    Err("not found")
}

pub unsafe fn read_at(idx: u16, offset: u32, out: &mut [u8]) -> Result<usize, &'static str> {
    let n = node(idx).ok_or("no such file")?;
    if n.is_dir {
        return Err("is a directory");
    }
    if n.backend == 1 {
        return crate::diskfs::read_ino(n.disk_ino, offset, out).map_err(|_| "disk read failed");
    }
    let off = offset as usize;
    if off >= n.size as usize {
        return Ok(0);
    }
    let nread = out.len().min(n.size as usize - off);
    ptr::copy_nonoverlapping(n.data.add(off), out.as_mut_ptr(), nread);
    Ok(nread)
}

pub fn path_string(idx: u16, out: &mut [u8]) -> usize {
    unsafe {
        let mut parts: [&[u8]; 16] = [b""; 16];
        let mut n = 0;
        let mut cur = idx;
        while cur != NO_NODE && cur != 0 && n < 16 {
            parts[n] = name_of(&NODES[cur as usize]);
            n += 1;
            cur = NODES[cur as usize].parent;
        }
        let mut pos = 0;
        if pos < out.len() {
            out[pos] = b'/';
            pos += 1;
        }
        for i in (0..n).rev() {
            for &b in parts[i] {
                if pos < out.len() {
                    out[pos] = b;
                    pos += 1;
                }
            }
            if i != 0 && pos < out.len() {
                out[pos] = b'/';
                pos += 1;
            }
        }
        pos
    }
}

/// Create a fresh, empty tree (used by the selftest to avoid polluting /).
pub unsafe fn reset_tmp() {
    let tmp = mkdir_p("/tmp").unwrap_or(0);
    // Remove all children of /tmp.
    let mut cur = NODES[tmp as usize].first_child;
    while cur != NO_NODE {
        let next = NODES[cur as usize].next_sibling;
        if NODES[cur as usize].writable && !NODES[cur as usize].data.is_null() {
            heap::kfree(NODES[cur as usize].data);
        }
        NODES[cur as usize] = Node::new();
        cur = next;
    }
    NODES[tmp as usize].first_child = NO_NODE;
}

static SELFTEST_OK: AtomicBool = AtomicBool::new(false);

pub unsafe fn self_test() -> bool {
    reset_tmp();
    let mut ok = true;
    let path = "/tmp/vfs-test.txt";
    let idx = match create_file_p(path) {
        Ok(i) => i,
        Err(_) => return false,
    };
    let payload = b"FerrumOS VFS write/read test 0123456789";
    if write_node(idx, payload).is_err() {
        ok = false;
    }
    let mut buf = [0u8; 128];
    match read_at(idx, 0, &mut buf) {
        Ok(n) if n == payload.len() && &buf[..n] == payload => {}
        _ => ok = false,
    }
    // Overwrite longer than the original capacity forces reallocation.
    let mut big = [0u8; 700];
    for (i, b) in big.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    if write_node(idx, &big).is_err() {
        ok = false;
    }
    let mut readback = [0u8; 700];
    match read_at(idx, 0, &mut readback) {
        Ok(n) if n == 700 && readback == big => {}
        _ => ok = false,
    }
    if unlink(path).is_err() {
        ok = false;
    }
    if lookup(path).is_some() {
        ok = false;
    }
    reset_tmp();
    SELFTEST_OK.store(ok, Ordering::Relaxed);
    ok
}

pub fn selftest_ok() -> bool {
    SELFTEST_OK.load(Ordering::Relaxed)
}

pub fn count_nodes() -> usize {
    unsafe { NODES.iter().filter(|n| n.used).count() }
}
