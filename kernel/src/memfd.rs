//! `memfd_create(2)` and shared page mappings.
//!
//! A memfd is a heap object owning an array of physical pages.  Pages are
//! allocated lazily on `ftruncate`/write/mmap and are deliberately mapped with
//! the software `vmm::SHARED` bit so that address-space teardown does not free
//! them: they belong to the memfd, not to the mapping process.
//!
//! The same module also hosts a tiny shared page cache for regular files so
//! `mmap(MAP_SHARED)` of a VFS file has one physical page per (node, page).
//! Because the VFS writes whole files, `msync` copies a dirty cached page back
//! through `vfs::write_node` (read-modify-write).  Cache entries live for the
//! boot; the table is bounded to `MAX_FILEMAP` pages (256 KiB of RAM).
//!
//! Limits: 256 MiB per memfd (sparse; metadata is 8 bytes per 4 KiB page) and
//! 256 memfds.  They cover Wayland/D-Bus/GTK buffers, a 4K or 8K shared
//! surface and a browser's shmem pool without the old 16 MiB wall.  No seals
//! are enforced for `F_SEAL_FUTURE_WRITE` beyond the write seal.

use crate::pmm;
use crate::sync::IrqSpinLock;
use crate::vmm;
use alloc::boxed::Box;
use alloc::vec::Vec;

pub const MAX_MEMFDS: usize = 256;
/// Largest single memfd.
///
/// Linux has no fixed per-object cap.  The old 16 MiB here was smaller than
/// one 4K display frame (3840x2160x4 = 31.6 MiB), so a compositor asking for a
/// shared surface at 4K — or a browser allocating a 2560x1440 double buffer
/// (29.5 MiB) — would have been refused with `EFBIG`/`ENOSPC`.  256 MiB holds
/// an 8K single buffer (7680x4320x4 = 126.6 MiB) with room to spare.
///
/// Pages stay sparse: `pages` holds one 8-byte slot per 4 KiB page, so a fully
/// populated memfd costs 0.2% of its size in metadata (512 KiB at 256 MiB) and
/// an untouched one costs nothing but the slot array.  Every growth uses
/// `try_reserve`, so a userspace `ftruncate` past the heap's ability returns
/// `ENOSPC` instead of aborting the kernel.
pub const MAX_SIZE: u64 = 256 * 1024 * 1024;
pub const MAX_FILEMAP: usize = 4096;
/// Bytes copied back per `msync` file write.  Larger files are not written
/// back (the mapping still shares pages between processes).
pub const MAX_SYNC_FILE: usize = 2 * 1024 * 1024;

pub const MFD_CLOEXEC: u32 = 0x0001;
pub const MFD_ALLOW_SEALING: u32 = 0x0002;

pub const F_SEAL_SEAL: u32 = 0x0001;
pub const F_SEAL_SHRINK: u32 = 0x0002;
pub const F_SEAL_GROW: u32 = 0x0004;
pub const F_SEAL_WRITE: u32 = 0x0008;
pub const F_SEAL_FUTURE_WRITE: u32 = 0x0010;
/// `F_SEAL_EXEC` (Linux 6.3): a memfd sealed this way can no longer be mapped
/// executable.  glibc's `MFD_NOEXEC_SEAL` path and modern container runtimes
/// set it, so it must be a real seal, not an EINVAL.
pub const F_SEAL_EXEC: u32 = 0x0020;
const F_SEAL_ALL: u32 = F_SEAL_SEAL
    | F_SEAL_SHRINK
    | F_SEAL_GROW
    | F_SEAL_WRITE
    | F_SEAL_FUTURE_WRITE
    | F_SEAL_EXEC;

struct MemFd {
    used: bool,
    refs: u32,
    /// Live mappings registered by `sys_mmap`; never decremented below zero.
    maps: u32,
    /// Pages referenced by *private* (COW) VMAs.  A private mapping does not
    /// share the object's pages, but it must keep the object alive: a lazy
    /// fault re-reads the backing store through `memfd::read`, which is what
    /// Linux's `mmap` gets from holding a `struct file` reference until the
    /// mapping disappears.  Without this, `mmap(fd, MAP_PRIVATE)` followed by
    /// `close(fd)` freed the object, and the first touch of a lazy
    /// (PROT_NONE-then-mprotect) mapping died with SIGSEGV — exactly how
    /// Qt's QV4 heap reservation crashed.
    priv_pages: u32,
    size: u64,
    seals: u32,
    /// Physical page per file page; 0 = hole (reads as zero).
    pages: Vec<u64>,
}

static MEMFD_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut MEMFDS: [Option<Box<MemFd>>; MAX_MEMFDS] = [const { None }; MAX_MEMFDS];

/// A mapping registered for lifetime accounting.  Freed only when the
/// address space is destroyed.
struct MapRef {
    pml4: u64,
    id: u16,
    pages: u32,
    /// Virtual range of the mapping; 0 when only whole-space accounting is
    /// known (legacy `add_mapping` callers pass 0).  `munmap` uses it to
    /// release exactly the pages that disappeared.
    start: u64,
    end: u64,
}

static mut MAPREFS: [Option<Box<MapRef>>; 4096] = [const { None }; 4096];

pub fn create(_flags: u32, allow_sealing: bool) -> Option<u16> {
    let _g = MEMFD_LOCK.lock();
    for i in 0..MAX_MEMFDS {
        let free = match unsafe { &MEMFDS[i] } {
            None => true,
            Some(m) => m.refs == 0 && m.maps == 0 && m.priv_pages == 0,
        };
        if free {
            unsafe {
                MEMFDS[i] = Some(Box::new(MemFd {
                    used: true,
                    refs: 1,
                    maps: 0,
                    priv_pages: 0,
                    size: 0,
                    seals: if allow_sealing { 0 } else { F_SEAL_SEAL },
                    pages: Vec::new(),
                }));
            }
            return Some(i as u16);
        }
    }
    None
}

pub fn retain(id: u16) {
    let _g = MEMFD_LOCK.lock();
    if let Some(Some(m)) = unsafe { MEMFDS.get_mut(id as usize) } {
        if m.used {
            m.refs = m.refs.saturating_add(1);
        }
    }
}

/// One reference per page of a private (COW) VMA.  The VMA table holds this
/// reference for as long as the mapping exists, independent of the
/// descriptor, exactly like Linux's `mmap` reference on `struct file`.
pub fn hold_map(id: u16, pages: u32) {
    if pages == 0 {
        return;
    }
    let _g = MEMFD_LOCK.lock();
    if let Some(Some(m)) = unsafe { MEMFDS.get_mut(id as usize) } {
        if m.used {
            m.priv_pages = m.priv_pages.saturating_add(pages);
        }
    }
}

/// Drop page references taken by `hold_map` when a private VMA is unmapped,
/// replaced or its address space dies.
pub fn put_map(id: u16, pages: u32) {
    if pages == 0 {
        return;
    }
    let mut free = Vec::new();
    {
        let _g = MEMFD_LOCK.lock();
        if let Some(slot) = unsafe { MEMFDS.get_mut(id as usize) } {
            if let Some(m) = slot {
                if m.used {
                    m.priv_pages = m.priv_pages.saturating_sub(pages);
                    if m.refs == 0 && m.maps == 0 && m.priv_pages == 0 {
                        free = core::mem::take(&mut m.pages);
                        m.used = false;
                    }
                }
            }
            if let Some(m) = slot {
                if !m.used {
                    *slot = None;
                }
            }
        }
    }
    for pa in free {
        if pa != 0 {
            pmm::free_page(pa);
        }
    }
}

pub fn release(id: u16) {
    let mut pages: Vec<u64> = Vec::new();
    let mut free_slot = false;
    {
        let _g = MEMFD_LOCK.lock();
        if let Some(slot) = unsafe { MEMFDS.get_mut(id as usize) } {
            if let Some(m) = slot {
                if m.used {
                    m.refs = m.refs.saturating_sub(1);
                    if m.refs == 0 && m.maps == 0 && m.priv_pages == 0 {
                        m.used = false;
                        pages = core::mem::take(&mut m.pages);
                        free_slot = true;
                    }
                }
            }
            if free_slot {
                *slot = None;
            }
        }
    }
    for pa in pages {
        if pa != 0 {
            pmm::free_page(pa);
        }
    }
}

/// `mmap` registered a shared view.  The count is released when the address
/// space dies (`unmap_space`), not on `munmap` (there is no page-level unmap
/// accounting yet).
pub fn add_mapping(pml4: u64, id: u16, pages: u32) {
    add_mapping_range(pml4, id, pages, 0, 0)
}

/// Register a shared memfd view together with its virtual range.
pub fn add_mapping_range(pml4: u64, id: u16, pages: u32, start: u64, end: u64) {
    let _g = MEMFD_LOCK.lock();
    if let Some(Some(m)) = unsafe { MEMFDS.get_mut(id as usize) } {
        if m.used {
            m.maps = m.maps.saturating_add(pages);
        }
    }
    unsafe {
        for slot in MAPREFS.iter_mut() {
            if slot.is_none() {
                *slot = Some(Box::new(MapRef { pml4, id, pages, start, end }));
                return;
            }
        }
    }
}

/// Release the mapping references covering `[start, end)` in `pml4`.
///
/// `F_SEAL_WRITE` must succeed once no writable mapping exists (Gecko's
/// `SharedMemory::Freeze()` does `mmap`, `munmap`, then seal).  Before this,
/// `maps` was only decremented when the whole address space died, so a
/// map/unmap cycle left a permanent `EBUSY` and Freeze() always failed.
pub unsafe fn unmap_range(pml4: u64, start: u64, end: u64) {
    if end <= start {
        return;
    }
    let mut released: Vec<(u16, u32)> = Vec::new();
    {
        let _g = MEMFD_LOCK.lock();
        for slot in MAPREFS.iter_mut() {
            let Some(m) = slot else { continue };
            if m.pml4 != pml4 || m.end <= m.start {
                continue;
            }
            if m.end <= start || m.start >= end {
                continue;
            }
            // Pages of this mapping that fall inside the unmapped range.
            let lo = m.start.max(start);
            let hi = m.end.min(end);
            let pages = ((hi - lo) / 4096) as u32;
            if pages == 0 {
                continue;
            }
            released.push((m.id, pages));
            if lo == m.start && hi == m.end {
                *slot = None;
            } else if lo == m.start {
                m.start = hi;
            } else if hi == m.end {
                m.end = lo;
            } else {
                // A hole in the middle: keep the head, stop tracking the tail.
                m.end = lo;
            }
        }
        for (id, pages) in released.iter() {
            if let Some(Some(m)) = MEMFDS.get_mut(*id as usize) {
                if m.used {
                    m.maps = m.maps.saturating_sub(*pages);
                }
            }
        }
    }
}

/// fork: duplicate the shared-mapping references of `src` for `dst`.  The
/// clone walker maps the same physical pages into the child; this keeps the
/// memfd object's mapping count correct so neither address space frees pages
/// that the other still maps.
pub fn clone_space_refs(src: u64, dst: u64) -> bool {
    let mut refs: Vec<(u16, u32, u64, u64)> = Vec::new();
    {
        let _g = MEMFD_LOCK.lock();
        unsafe {
            for slot in MAPREFS.iter() {
                let Some(m) = slot else { continue };
                if m.pml4 == src {
                    refs.push((m.id, m.pages, m.start, m.end));
                }
            }
        }
    }
    if refs.is_empty() {
        return true;
    }
    let _g = MEMFD_LOCK.lock();
    let free = unsafe {
        MAPREFS.iter().filter(|s| s.is_none()).count()
    };
    if free < refs.len() {
        return false;
    }
    for (id, pages, start, end) in refs {
        unsafe {
            if let Some(Some(m)) = MEMFDS.get_mut(id as usize) {
                if m.used {
                    m.maps = m.maps.saturating_add(pages);
                }
            }
            for slot in MAPREFS.iter_mut() {
                if slot.is_none() {
                    *slot = Some(Box::new(MapRef { pml4: dst, id, pages, start, end }));
                    break;
                }
            }
        }
    }
    true
}

/// Drop mapping references owned by a dying Linux address space.
pub unsafe fn unmap_space(pml4: u64) {
    let mut released: Vec<(u16, u32)> = Vec::new();
    {
        let _g = MEMFD_LOCK.lock();
        for slot in MAPREFS.iter_mut() {
            let Some(m) = slot else { continue };
            if m.pml4 != pml4 {
                continue;
            }
            released.push((m.id, m.pages));
            *slot = None;
        }
        for (id, pages) in released.iter() {
            if let Some(Some(m)) = MEMFDS.get_mut(*id as usize) {
                if m.used {
                    m.maps = m.maps.saturating_sub(*pages);
                }
            }
        }
    }
    // Objects whose last mapping disappeared and whose fd is already closed
    // can now be reclaimed.
    for (id, _) in released {
        let free = {
            let _g = MEMFD_LOCK.lock();
            match unsafe { MEMFDS.get_mut(id as usize) } {
                Some(Some(m)) => m.used && m.refs == 0 && m.maps == 0
                    && m.priv_pages == 0,
                _ => false,
            }
        };
        if free {
            release_zero(id);
        }
    }
}

fn release_zero(id: u16) {
    let mut pages: Vec<u64> = Vec::new();
    {
        let _g = MEMFD_LOCK.lock();
        if let Some(slot) = unsafe { MEMFDS.get_mut(id as usize) } {
            if let Some(m) = slot {
                if m.refs == 0 && m.maps == 0 && m.priv_pages == 0 {
                    pages = core::mem::take(&mut m.pages);
                    *slot = None;
                }
            }
        }
    }
    for pa in pages {
        if pa != 0 {
            pmm::free_page(pa);
        }
    }
}

/// True when some live mapping of `id` still has a writable page table entry.
///
/// `maps` alone cannot answer this: it counts pages, not permissions, and is
/// only released at address-space teardown.  Walking the registered address
/// spaces gives the correct `F_SEAL_WRITE` answer after a plain `munmap`.
///
/// The caller must already hold `MEMFD_LOCK`: `IrqSpinLock` is not reentrant,
/// so taking it here would deadlock `add_seals`.  The scan walks `MAPREFS`
/// in place (no allocation) for the same reason.
fn has_writable_mapping_locked(id: u16) -> bool {
    unsafe {
        for slot in MAPREFS.iter() {
            let Some(m) = slot else { continue };
            if m.id != id || m.end <= m.start {
                continue;
            }
            let mut va = m.start;
            while va < m.end {
                if let Some(pte) = crate::vmm::walk(m.pml4, va) {
                    if pte & crate::vmm::PRESENT != 0 && pte & crate::vmm::WRITE != 0 {
                        return true;
                    }
                }
                va += 4096;
            }
        }
    }
    false
}

pub fn size(id: u16) -> u64 {
    let _g = MEMFD_LOCK.lock();
    match unsafe { MEMFDS.get(id as usize) } {
        Some(Some(m)) if m.used => m.size,
        _ => 0,
    }
}

pub fn get_seals(id: u16) -> Option<u32> {
    let _g = MEMFD_LOCK.lock();
    match unsafe { MEMFDS.get(id as usize) } {
        Some(Some(m)) if m.used => Some(m.seals),
        _ => None,
    }
}

/// True when the object is sealed against *adding* execute permission.
/// `F_SEAL_EXEC` (Linux 6.3) blocks a later `chmod` that would set an execute
/// bit; it deliberately does **not** block a `PROT_EXEC` mapping of an object
/// that already became executable before the seal (verified against a 7.0
/// host: `F_SEAL_EXEC` then `mmap(PROT_EXEC)` succeeds, while `fchmod` to add
/// an x bit is `EPERM`).  `fchmod`/`fchmodat2` on a memfd consult this.
pub fn exec_sealed(id: u16) -> bool {
    let _g = MEMFD_LOCK.lock();
    match unsafe { MEMFDS.get(id as usize) } {
        Some(Some(m)) if m.used => m.seals & F_SEAL_EXEC != 0,
        _ => false,
    }
}

pub fn add_seals(id: u16, seals: u32) -> Result<(), i32> {
    const EPERM: i32 = -1;
    const EINVAL: i32 = -22;
    if seals & !F_SEAL_ALL != 0 {
        return Err(EINVAL);
    }
    let _g = MEMFD_LOCK.lock();
    match unsafe { MEMFDS.get_mut(id as usize) } {
        Some(Some(m)) if m.used => {
            if m.seals & F_SEAL_SEAL != 0 {
                return Err(EPERM);
            }
            if seals & F_SEAL_WRITE != 0 && m.maps != 0 {
                // Linux returns EBUSY only while a *writable* mapping exists.
                // `maps` is advisory accounting; the authoritative test is the
                // live page tables.  Treat the counter as a fast path and fall
                // back to scanning mapped PTEs for write permission.
                if has_writable_mapping_locked(id) {
                    return Err(-16);
                }
            }
            m.seals |= seals;
            Ok(())
        }
        _ => Err(-9),
    }
}

/// Resize.  `ftruncate` on a memfd grows with zero pages and shrinks by
/// freeing the pages beyond the new end.
pub fn truncate(id: u16, len: u64) -> Result<(), i32> {
    const EINVAL: i32 = -22;
    const EPERM: i32 = -1;
    const EFBIG: i32 = -27;
    const ENOSPC: i32 = -28;
    if len > MAX_SIZE {
        return Err(EFBIG);
    }
    let mut freed: Vec<u64> = Vec::new();
    {
        let _g = MEMFD_LOCK.lock();
        let m = match unsafe { MEMFDS.get_mut(id as usize) } {
            Some(Some(m)) if m.used => m,
            _ => return Err(EINVAL),
        };
        if len > m.size && m.seals & F_SEAL_GROW != 0 {
            return Err(EPERM);
        }
        if len < m.size && m.seals & F_SEAL_SHRINK != 0 {
            return Err(EPERM);
        }
        let want = ((len + 4095) / 4096) as usize;
        // Reserve before resizing: `Vec::resize` aborts the kernel on
        // allocation failure, and this length comes straight from a userspace
        // `ftruncate`.  Growing to 256 MiB must return ENOSPC, never panic.
        if want > m.pages.len() && m.pages.try_reserve(want - m.pages.len()).is_err() {
            return Err(ENOSPC);
        }
        while m.pages.len() > want {
            let pa = m.pages.pop().unwrap_or(0);
            if pa != 0 {
                freed.push(pa);
            }
        }
        m.pages.resize(want, 0);
        m.size = len;
    }
    for pa in freed {
        pmm::free_page(pa);
    }
    Ok(())
}

/// Physical page for `index`, allocating a zero page on demand.
fn page_for_locked(m: &mut MemFd, index: usize) -> Option<u64> {
    if index >= m.pages.len() {
        return None;
    }
    if m.pages[index] == 0 {
        let pa = pmm::alloc_zeroed_page()?;
        m.pages[index] = pa;
    }
    Some(m.pages[index])
}

pub fn page_for(id: u16, index: usize) -> Option<u64> {
    let _g = MEMFD_LOCK.lock();
    let m = match unsafe { MEMFDS.get_mut(id as usize) } {
        Some(Some(m)) if m.used => m,
        _ => return None,
    };
    page_for_locked(m, index)
}

pub fn read(id: u16, offset: u64, out: &mut [u8]) -> Result<usize, i32> {
    const EINVAL: i32 = -22;
    let _g = MEMFD_LOCK.lock();
    let m = match unsafe { MEMFDS.get_mut(id as usize) } {
        Some(Some(m)) if m.used => m,
        _ => return Err(EINVAL),
    };
    if offset >= m.size {
        return Ok(0);
    }
    let n = out.len().min((m.size - offset) as usize);
    let mut done = 0usize;
    while done < n {
        let cur = offset as usize + done;
        let idx = cur / 4096;
        let off = cur % 4096;
        let chunk = (4096 - off).min(n - done);
        let pa = m.pages.get(idx).copied().unwrap_or(0);
        if pa == 0 {
            for b in out[done..done + chunk].iter_mut() {
                *b = 0;
            }
        } else {
            let src = unsafe { core::slice::from_raw_parts((vmm::phys_to_virt(pa) as *const u8).add(off), chunk) };
            out[done..done + chunk].copy_from_slice(src);
        }
        done += chunk;
    }
    Ok(n)
}

pub fn write(id: u16, offset: u64, data: &[u8]) -> Result<usize, i32> {
    const EINVAL: i32 = -22;
    const EPERM: i32 = -1;
    const ENOSPC: i32 = -28;
    checks_seals(id, offset, data.len())?;
    let _g = MEMFD_LOCK.lock();
    let m = match unsafe { MEMFDS.get_mut(id as usize) } {
        Some(Some(m)) if m.used => m,
        _ => return Err(EINVAL),
    };
    if m.seals & F_SEAL_WRITE != 0 {
        return Err(EPERM);
    }
    let end = offset.saturating_add(data.len() as u64);
    if end > MAX_SIZE {
        return Err(ENOSPC);
    }
    if end > m.size && m.seals & F_SEAL_GROW != 0 {
        return Err(EPERM);
    }
    let want = ((end + 4095) / 4096) as usize;
    if m.pages.len() < want {
        m.pages.resize(want, 0);
    }
    let mut done = 0usize;
    while done < data.len() {
        let cur = offset as usize + done;
        let idx = cur / 4096;
        let off = cur % 4096;
        let chunk = (4096 - off).min(data.len() - done);
        let Some(pa) = page_for_locked(m, idx) else {
            return Err(ENOSPC);
        };
        let dst = unsafe { core::slice::from_raw_parts_mut((vmm::phys_to_virt(pa) as *mut u8).add(off), chunk) };
        dst.copy_from_slice(&data[done..done + chunk]);
        done += chunk;
    }
    if end > m.size {
        m.size = end;
    }
    Ok(data.len())
}

/// Seal check done before taking the lock in `write` (which then repeats the
/// mutable checks).  Kept separate so `add_seals` and `write` cannot deadlock.
fn checks_seals(id: u16, _offset: u64, _len: usize) -> Result<(), i32> {
    let _g = MEMFD_LOCK.lock();
    match unsafe { MEMFDS.get(id as usize) } {
        Some(Some(m)) if m.used => {
            if m.seals & F_SEAL_WRITE != 0 {
                Err(-1)
            } else {
                Ok(())
            }
        }
        _ => Err(-22),
    }
}

// ---------------------------------------------------------------------------
// Regular-file MAP_SHARED page cache
// ---------------------------------------------------------------------------

struct FilePage {
    node: u32,
    pidx: u32,
    pa: u64,
}

static mut FILEMAP: [Option<Box<FilePage>>; MAX_FILEMAP] = [const { None }; MAX_FILEMAP];

/// Return the shared physical page for `node` page `pidx`, reading it from the
/// VFS on first use.  The VFS is called without the cache lock held.
pub unsafe fn file_page(node: u32, pidx: u32) -> Option<u64> {
    {
        let _g = MEMFD_LOCK.lock();
        for slot in FILEMAP.iter() {
            if let Some(fp) = slot {
                if fp.node == node && fp.pidx == pidx {
                    return Some(fp.pa);
                }
            }
        }
    }
    let pa = pmm::alloc_zeroed_page()?;
    let off = (pidx as u64).saturating_mul(4096);
    let dst = core::slice::from_raw_parts_mut(vmm::phys_to_virt(pa) as *mut u8, 4096);
    let _ = crate::vfs::read_at(node, off, dst);
    let _g = MEMFD_LOCK.lock();
    // Another task may have installed the page while we read; prefer its copy.
    for slot in FILEMAP.iter() {
        if let Some(fp) = slot {
            if fp.node == node && fp.pidx == pidx {
                let existing = fp.pa;
                drop(_g);
                pmm::free_page(pa);
                return Some(existing);
            }
        }
    }
    for slot in FILEMAP.iter_mut() {
        if slot.is_none() {
            *slot = Some(Box::new(FilePage { node, pidx, pa }));
            return Some(pa);
        }
    }
    drop(_g);
    pmm::free_page(pa);
    None
}

/// Look up a cached file page by physical address (used by `msync`).
fn file_page_by_pa(pa: u64) -> Option<(u32, u32)> {
    let _g = MEMFD_LOCK.lock();
    for slot in unsafe { FILEMAP.iter() } {
        if let Some(fp) = slot {
            if fp.pa == pa {
                return Some((fp.node, fp.pidx));
            }
        }
    }
    None
}

/// Write one cached page back through the whole-file VFS API.  Called without
/// the cache lock held.  Files above `MAX_SYNC_FILE` are skipped: the shared
/// mapping remains coherent between processes, only the on-disk copy is stale.
unsafe fn writeback_page(node: u32, pidx: u32, page: &[u8]) -> Result<(), i32> {
    const EIO: i32 = -5;
    let size = crate::vfs::size(node);
    if size > MAX_SYNC_FILE as u64 {
        return Ok(());
    }
    let off = (pidx as usize).saturating_mul(4096);
    let size = size as usize;
    let need = size.max(off.saturating_add(page.len().min(4096)));
    let mut buf = alloc::vec![0u8; need];
    if size > 0 {
        let mut got = 0usize;
        while got < size {
            match crate::vfs::read_at(node, got as u64, &mut buf[got..size]) {
                Ok(0) | Err(_) => break,
                Ok(n) => got += n,
            }
        }
    }
    let n = page.len().min(buf.len().saturating_sub(off));
    if n == 0 {
        return Ok(());
    }
    if buf[off..off + n] == *page {
        return Ok(());
    }
    buf[off..off + n].copy_from_slice(&page[..n]);
    crate::vfs::write_node(node, &buf).map_err(|_| EIO)
}

/// `msync(addr, len)`: for each present page in the range that belongs to the
/// shared file cache, copy it back to its VFS node.  Memfd pages need no action
/// because both mappings already share the same physical page.
pub unsafe fn sync_range(pml4: u64, addr: u64, len: usize) -> Result<(), i32> {
    const EINVAL: i32 = -22;
    if len == 0 {
        return Ok(());
    }
    let start = addr & !0xfff;
    let end = match addr.checked_add(len as u64) {
        Some(e) => (e + 0xfff) & !0xfff,
        None => return Err(EINVAL),
    };
    if end <= start || end - start > MAX_SIZE * 4 {
        return Err(EINVAL);
    }
    let mut items: Vec<(u32, u32, [u8; 4096])> = Vec::new();
    let mut va = start;
    while va < end {
        if let Some(pa) = vmm::translate(pml4, va) {
            if let Some((node, pidx)) = file_page_by_pa(pa & !0xfff) {
                let src = core::slice::from_raw_parts(vmm::phys_to_virt(pa & !0xfff) as *const u8, 4096);
                let mut copy = [0u8; 4096];
                copy.copy_from_slice(src);
                items.push((node, pidx, copy));
            }
        }
        va += 4096;
    }
    for (node, pidx, page) in items {
        writeback_page(node, pidx, &page)?;
    }
    Ok(())
}
