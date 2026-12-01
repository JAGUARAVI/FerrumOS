//! Anonymous swap on FFS2 files.
//!
//! A swap area is a regular FerrumFS2 file whose blocks are reserved as
//! [`ffs2_core::extent::EXTENT_UNWRITTEN`] extents.  The filesystem's own reads
//! therefore return zeroes (and never check a block checksum), while this
//! module writes and reads the physical 4 KiB blocks directly through the
//! block layer.  That keeps swapout free of a full COW metadata transaction
//! per page, which is mandatory: reclaim runs on the page-fault path, and a
//! filesystem commit per reclaimed page would allocate memory and serialise the
//! whole kernel behind the mount lock.
//!
//! Layout of the file:
//!
//! ```text
//! logical block 0        header (magic, version, slot count, UUID, CRC32C)
//! logical blocks 1..N    N-1 page slots, each one 4 KiB page
//! ```
//!
//! A swapped-out Linux anonymous page is a non-present user PTE carrying
//! [`crate::vmm::SWAP`], a 32-bit slot number (bits 12..43) and a 4-bit area
//! number (bits 44..47).  Bits 1/63 keep the page's write and execute
//! permission so a swap-in uses the same protection.  No other non-present
//! marker (`ZERO`, `GUARD`) sets `SWAP`, so the fault, teardown and `/proc`
//! walks cannot confuse them.
//!
//! Reclaim only takes pages that are uniquely owned (`pageref::refs <= 1`) and
//! are not object-backed (`CACHE`/`SHARED`/`REF`); a shared COW page is left
//! resident.  `fork` swaps the parent's entries back in before cloning, so the
//! existing COW-sharing path preserves both processes' semantics instead of
//! inventing a second swap reference count.  Slot lifetime is therefore one
//! PTE per slot, and `swapoff` can free every slot after walking all PML4s.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::sync::{IrqLock, IrqSpinLock};
use crate::{block, pmm, vmm};

pub const PAGE_SIZE: u64 = 4096;
const PAGE_KB: u64 = 4;
const MAX_AREAS: usize = 4;
const SWAP_PATH_MAX: usize = 192;
const SWAP_MAGIC: &[u8; 8] = b"FSWAP001";
const SWAP_VERSION: u32 = 1;
const HEADER_BLOCKS: u64 = 1;
const HEADER_CRC_OFF: usize = 48;
const HEADER_CRC_LEN: usize = 48;

const SLOT_SHIFT: u32 = 12;
const SLOT_BITS: u32 = 32;
const AREA_SHIFT: u32 = 44;
const SLOT_MASK: u64 = ((1u64 << SLOT_BITS) - 1) << SLOT_SHIFT;
const AREA_MASK: u64 = 0xF << AREA_SHIFT;
const SWAP_PTE_FLAGS: u64 =
    vmm::SWAP | vmm::USER | vmm::WRITE | vmm::NX | SLOT_MASK | AREA_MASK;

const EPERM: i64 = -1;
const ENOENT: i64 = -2;
const EIO: i64 = -5;
const ENOMEM: i64 = -12;
const EBUSY: i64 = -16;
const EINVAL: i64 = -22;
const EROFS: i64 = -30;
const ENOSPC: i64 = -28;

/// Free memory below this fraction of usable RAM starts reclaim.  Keeping the
/// watermark proportional means a 256 MiB guest does not thrash while a 4 GiB
/// guest still has headroom.
fn watermark_bytes(total: u64) -> u64 {
    (total / 32).max(4 * 1024 * 1024)
}

#[derive(Clone, Copy)]
struct SwapRun {
    logical: u64,
    physical: u64,
    len: u32,
}

struct SwapArea {
    used: bool,
    /// `swapoff` is in progress: no new slot may be handed to reclaim.
    deactivating: bool,
    node: u32,
    node_gen: u32,
    mount: u8,
    /// FFS2 inode id.  A hard link has a different VFS node but the same
    /// inode, so activation and the VFS busy checks key on this too.
    file_id: u64,
    volume: u8,
    sectors_per_block: u16,
    total_slots: u32,
    used_slots: u32,
    priority: i32,
    path: [u8; SWAP_PATH_MAX],
    path_len: u16,
    runs: Vec<SwapRun>,
    /// One bit per data slot; set means the slot belongs to a live PTE.
    bits: Vec<u64>,
}

impl SwapArea {
    const fn new() -> Self {
        Self {
            used: false,
            deactivating: false,
            node: 0,
            node_gen: 0,
            mount: 0,
            file_id: 0,
            volume: 0,
            sectors_per_block: 0,
            total_slots: 0,
            used_slots: 0,
            priority: 0,
            path: [0; SWAP_PATH_MAX],
            path_len: 0,
            runs: Vec::new(),
            bits: Vec::new(),
        }
    }

    fn block_for(&self, logical: u64) -> Option<u64> {
        let i = self
            .runs
            .partition_point(|r| r.logical <= logical);
        if i == 0 {
            return None;
        }
        let r = self.runs[i - 1];
        if logical < r.logical.saturating_add(r.len as u64) {
            Some(r.physical + (logical - r.logical))
        } else {
            None
        }
    }

    fn slot_block(&self, slot: u32) -> Option<u64> {
        self.block_for(HEADER_BLOCKS + slot as u64)
    }

    fn slot_used(&self, slot: u32) -> bool {
        let w = (slot / 64) as usize;
        w < self.bits.len() && self.bits[w] & (1u64 << (slot % 64)) != 0
    }

    fn set_slot(&mut self, slot: u32, used: bool) {
        let w = (slot / 64) as usize;
        if w >= self.bits.len() {
            return;
        }
        let mask = 1u64 << (slot % 64);
        if used {
            self.bits[w] |= mask;
        } else {
            self.bits[w] &= !mask;
        }
    }
}

struct SwapState {
    areas: [SwapArea; MAX_AREAS],
}

impl SwapState {
    const fn new() -> Self {
        Self {
            areas: [const { SwapArea::new() }; MAX_AREAS],
        }
    }

    fn active_count(&self) -> usize {
        self.areas.iter().filter(|a| a.used).count()
    }
}

/// Metadata only.  Held for bitmap/vector updates, never across block I/O.
static STATE: IrqLock<SwapState> = IrqLock::new(SwapState::new());
/// Serialises raw block I/O with area lookup.  Lock order is `IO -> STATE`; no
/// path takes `STATE` and then waits for `IO`.
static IO: IrqSpinLock = IrqSpinLock::new();
/// Serialises `swapon`/`swapoff` themselves.
static OP: IrqSpinLock = IrqSpinLock::new();

static RECLAIM_BUSY: AtomicBool = AtomicBool::new(false);
static RECLAIM_SPACE: AtomicUsize = AtomicUsize::new(0);
static PSWPIN: AtomicU64 = AtomicU64::new(0);
static PSWPOUT: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
pub struct SwapInfo {
    pub path: [u8; SWAP_PATH_MAX],
    pub path_len: u16,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub priority: i32,
}

impl SwapInfo {
    pub fn path_bytes(&self) -> &[u8] {
        &self.path[..(self.path_len as usize).min(SWAP_PATH_MAX)]
    }
}

/// Decode the slot and area of a swap PTE.  Returns `Some((area, slot))` only
/// for a genuinely non-present swap leaf; a present page can never be treated
/// as swapped even if a software bit collides.
pub fn decode(entry: u64) -> Option<(usize, u32)> {
    if entry & vmm::SWAP == 0 || entry & vmm::PRESENT != 0 || entry & vmm::USER == 0 {
        return None;
    }
    let area = ((entry & AREA_MASK) >> AREA_SHIFT) as usize;
    let slot = ((entry & SLOT_MASK) >> SLOT_SHIFT) as u32;
    if area >= MAX_AREAS {
        return None;
    }
    Some((area, slot))
}

fn make_entry(area: usize, slot: u32, writable: bool, exec: bool) -> u64 {
    let mut e = vmm::SWAP | vmm::USER;
    e |= ((area as u64) << AREA_SHIFT) & AREA_MASK;
    e |= ((slot as u64) << SLOT_SHIFT) & SLOT_MASK;
    if writable {
        e |= vmm::WRITE;
    }
    if !exec {
        e |= vmm::NX;
    }
    e
}

// ---------------------------------------------------------------------------
// Raw block I/O
// ---------------------------------------------------------------------------

fn sectors_per_block(volume: u8) -> Option<u16> {
    let v = block::volume(volume as usize)?;
    let d = block::device(v.dev as usize)?;
    let ss = d.sector_size as u64;
    if (ss != 512 && ss != 4096) || PAGE_SIZE % ss != 0 {
        return None;
    }
    Some((PAGE_SIZE / ss) as u16)
}

fn read_block(volume: u8, spb: u16, physical: u64, out: &mut [u8]) -> bool {
    if out.len() < PAGE_SIZE as usize || spb == 0 {
        return false;
    }
    let lba = match physical.checked_mul(spb as u64) {
        Some(v) => v,
        None => return false,
    };
    block::read_sectors(
        volume as usize,
        lba,
        spb as u32,
        &mut out[..PAGE_SIZE as usize],
    )
    .is_ok()
}

fn write_block(volume: u8, spb: u16, physical: u64, data: &[u8]) -> bool {
    if data.len() < PAGE_SIZE as usize || spb == 0 {
        return false;
    }
    let lba = match physical.checked_mul(spb as u64) {
        Some(v) => v,
        None => return false,
    };
    block::write_sectors(
        volume as usize,
        lba,
        spb as u32,
        &data[..PAGE_SIZE as usize],
    )
    .is_ok()
}

/// 64 KiB of zeroes used to wipe swap runs with 16-block commands instead of
/// one command per 4 KiB page.  The buffer is read-only, so concurrent users
/// only read it.
static ZERO_CHUNK: [u8; 64 * 1024] = [0; 64 * 1024];

fn zero_run(volume: u8, spb: u16, physical: u64, blocks: u64) -> bool {
    let mut left = blocks;
    let mut pa = physical;
    while left > 0 {
        let n = left.min(16);
        let lba = match pa.checked_mul(spb as u64) {
            Some(v) => v,
            None => return false,
        };
        let sectors = match (n as u32).checked_mul(spb as u32) {
            Some(v) => v,
            None => return false,
        };
        if block::write_sectors(
            volume as usize,
            lba,
            sectors,
            &ZERO_CHUNK[..n as usize * PAGE_SIZE as usize],
        )
        .is_err()
        {
            return false;
        }
        pa = pa.wrapping_add(n);
        left -= n;
    }
    true
}

/// Read a page slot into a physical page.  The area lookup and the I/O are
/// serialised by `IO`, so `swapoff` cannot free the run table in between.
fn read_slot(area: usize, slot: u32, pa: u64) -> bool {
    let _io = IO.lock();
    let g = STATE.lock();
    let Some(a) = g
        .areas
        .get(area)
        .filter(|a| a.used && a.slot_used(slot))
    else {
        return false;
    };
    let Some(physical) = a.slot_block(slot) else {
        return false;
    };
    let (volume, spb) = (a.volume, a.sectors_per_block);
    drop(g);
    let dst = unsafe {
        core::slice::from_raw_parts_mut(vmm::phys_to_virt(pa) as *mut u8, PAGE_SIZE as usize)
    };
    read_block(volume, spb, physical, dst)
}

fn write_slot(area: usize, slot: u32, pa: u64) -> bool {
    let _io = IO.lock();
    let g = STATE.lock();
    let Some(a) = g.areas.get(area).filter(|a| a.used) else {
        return false;
    };
    let Some(physical) = a.slot_block(slot) else {
        return false;
    };
    let (volume, spb) = (a.volume, a.sectors_per_block);
    drop(g);
    let src = unsafe {
        core::slice::from_raw_parts(vmm::phys_to_virt(pa) as *const u8, PAGE_SIZE as usize)
    };
    write_block(volume, spb, physical, src)
}

fn slot_alloc() -> Option<(usize, u32)> {
    let mut g = STATE.lock();
    for i in 0..MAX_AREAS {
        let a = &g.areas[i];
        if !a.used || a.deactivating || a.used_slots >= a.total_slots {
            continue;
        }
        let words = a.bits.len();
        for w in 0..words {
            let inv = !g.areas[i].bits[w];
            if inv != 0 {
                let bit = inv.trailing_zeros() as u32;
                let slot = w as u32 * 64 + bit;
                if slot < g.areas[i].total_slots {
                    g.areas[i].bits[w] |= 1u64 << bit;
                    g.areas[i].used_slots += 1;
                    return Some((i, slot));
                }
            }
        }
    }
    None
}

fn slot_free(area: usize, slot: u32) {
    let mut g = STATE.lock();
    let Some(a) = g.areas.get_mut(area) else {
        return;
    };
    if !a.used || slot >= a.total_slots || !a.slot_used(slot) {
        return;
    }
    a.set_slot(slot, false);
    a.used_slots = a.used_slots.saturating_sub(1);
}

// ---------------------------------------------------------------------------
// Header
// ---------------------------------------------------------------------------

fn header_crc(buf: &[u8]) -> u32 {
    ffs2_core::crc::crc32c_seeded(0, &buf[..HEADER_CRC_LEN])
}

fn make_header(slots: u32) -> [u8; PAGE_SIZE as usize] {
    let mut h = [0u8; PAGE_SIZE as usize];
    h[0..8].copy_from_slice(SWAP_MAGIC);
    h[8..12].copy_from_slice(&SWAP_VERSION.to_le_bytes());
    h[12..16].copy_from_slice(&(PAGE_SIZE as u32).to_le_bytes());
    h[16..24].copy_from_slice(&(slots as u64).to_le_bytes());
    h[24..32].copy_from_slice(&((slots as u64) * PAGE_SIZE).to_le_bytes());
    let mut uuid = [0u8; 16];
    crate::random::fill(&mut uuid);
    h[32..48].copy_from_slice(&uuid);
    let crc = header_crc(&h);
    h[HEADER_CRC_OFF..HEADER_CRC_OFF + 4].copy_from_slice(&crc.to_le_bytes());
    h
}

fn header_valid(h: &[u8], slots: u32) -> bool {
    if h.len() < PAGE_SIZE as usize || &h[..8] != SWAP_MAGIC {
        return false;
    }
    let version = u32::from_le_bytes(h[8..12].try_into().unwrap());
    let page = u32::from_le_bytes(h[12..16].try_into().unwrap());
    let count = u64::from_le_bytes(h[16..24].try_into().unwrap());
    let bytes = u64::from_le_bytes(h[24..32].try_into().unwrap());
    if version != SWAP_VERSION
        || page != PAGE_SIZE as u32
        || count != slots as u64
        || bytes != (slots as u64) * PAGE_SIZE
    {
        return false;
    }
    let stored = u32::from_le_bytes(h[HEADER_CRC_OFF..HEADER_CRC_OFF + 4].try_into().unwrap());
    stored == header_crc(h)
}

/// Format (or re-validate) the header and wipe every slot.  Called once at
/// activation and again after `swapoff` to guarantee no page from a previous
/// task can be read out of a reused slot.
fn zero_and_format(area: &SwapArea) -> bool {
    let _io = IO.lock();
    let mut blocks = 0u64;
    for r in area.runs.iter() {
        if !zero_run(
            area.volume,
            area.sectors_per_block,
            r.physical,
            r.len as u64,
        ) {
            return false;
        }
        blocks = blocks.saturating_add(r.len as u64);
    }
    if blocks == 0 {
        return false;
    }
    let header = make_header(area.total_slots);
    let base = match area.block_for(0) {
        Some(v) => v,
        None => return false,
    };
    write_block(area.volume, area.sectors_per_block, base, &header)
}

/// Wipe every slot of one area.  Takes `IO` before `STATE` (the house order);
/// the guard is held for the whole wipe so no reader can observe a slot while
/// it is being zeroed.
fn zero_slots(area_index: usize) -> bool {
    let _io = IO.lock();
    let g = STATE.lock();
    let Some(area) = g.areas.get(area_index).filter(|a| a.used) else {
        return false;
    };
    for r in area.runs.iter() {
        // Data slots start at logical block 1; clamp the header block out.
        let start = r.logical.max(HEADER_BLOCKS);
        let end = r.logical.saturating_add(r.len as u64);
        if end <= start {
            continue;
        }
        let count = end - start;
        let physical = r.physical + (start - r.logical);
        if !zero_run(area.volume, area.sectors_per_block, physical, count) {
            return false;
        }
    }
    block::flush(area.volume as usize).is_ok()
}

// ---------------------------------------------------------------------------
// Activation
// ---------------------------------------------------------------------------

fn default_swap_size() -> u64 {
    let total = pmm::stats().total;
    let want = (total / 4).clamp(16 * 1024 * 1024, 128 * 1024 * 1024);
    want & !(1024 * 1024 - 1)
}

fn errno(e: crate::mount::Error) -> i64 {
    crate::mount::errno(e) as i64
}

fn find_area_by_file(mount: u8, file_id: u64) -> Option<usize> {
    let g = STATE.lock();
    g.areas
        .iter()
        .position(|a| a.used && a.mount == mount && a.file_id == file_id)
}

/// `swapon(2)`.  A missing file is created and sized to
/// `default_swap_size()`; an existing zero-length file is sized the same way.
/// Any other file must already have a valid header or be a freshly truncated
/// (extent-less) file, and its extents are reserved as unwritten swap blocks.
pub unsafe fn swapon(path: &str, flags: u64) -> i64 {
    if path.is_empty() || !path.starts_with('/') {
        return EINVAL;
    }
    if path.len() > SWAP_PATH_MAX {
        return -36; // ENAMETOOLONG
    }
    let _op = OP.lock();
    let idx = match crate::vfs::lookup_nofollow_result(path) {
        Ok(i) => i,
        Err(crate::mount::Error::NotFound) => {
            // Only create a missing file on an FFS2 directory.  A path on the
            // in-memory root (for example `/nonexistent`) must stay ENOENT,
            // matching Linux's missing-path answer instead of creating an
            // unusable node and returning a different errno.
            let parent = match path.rfind('/') {
                Some(0) => "/",
                Some(i) => &path[..i],
                None => return EINVAL,
            };
            let parent_ok = match crate::vfs::lookup_result(parent) {
                Ok(p) => {
                    crate::vfs::is_dir(p)
                        && crate::vfs::node_mount(p)
                            .map(crate::mount::is_ffs2)
                            .unwrap_or(false)
                }
                Err(_) => false,
            };
            if !parent_ok {
                return ENOENT;
            }
            match crate::vfs::create_file_mode_result(path, 0o600) {
                Ok(i) => i,
                Err(e) => return errno(e),
            }
        }
        Err(e) => return errno(e),
    };
    let Some(node) = crate::vfs::node(idx) else {
        return EINVAL;
    };
    if node.is_dir || node.is_symlink || node.dev != 0 || node.mount_id == 0 {
        return EINVAL;
    }
    let node_gen = node.generation;
    let mount = node.mount_id;
    let file_id = node.file_id;
    if !crate::mount::is_ffs2(mount) {
        return EINVAL;
    }
    if crate::mount::is_read_only(mount) {
        return EROFS;
    }
    if find_area_by_file(mount, file_id).is_some() {
        return EBUSY;
    }
    let mut size = crate::vfs::size(idx);
    if size == 0 {
        size = default_swap_size();
        if let Err(e) = crate::vfs::truncate_node_result(idx, size) {
            return errno(e);
        }
    }
    if size < 2 * PAGE_SIZE || size % PAGE_SIZE != 0 {
        return EINVAL;
    }
    let blocks = size / PAGE_SIZE;
    if blocks > u32::MAX as u64 {
        return EINVAL;
    }
    let slots = (blocks - HEADER_BLOCKS) as u32;
    let (volume, runs) = match crate::mount::swap_prepare_file(mount, file_id, blocks) {
        Ok(v) => v,
        Err(e) => return errno(e),
    };
    let spb = match sectors_per_block(volume) {
        Some(v) => v,
        None => return EINVAL,
    };
    let bit_words = ((slots as usize) + 63) / 64;
    let mut area = SwapArea {
        used: true,
        deactivating: false,
        node: idx,
        node_gen,
        mount,
        file_id,
        volume,
        sectors_per_block: spb,
        total_slots: slots,
        used_slots: 0,
        priority: if flags & 0x8000 != 0 {
            (flags & 0x7fff) as i32
        } else {
            0
        },
        path: [0; SWAP_PATH_MAX],
        path_len: 0,
        runs: Vec::new(),
        bits: alloc::vec![0u64; bit_words],
    };
    let plen = path.len().min(SWAP_PATH_MAX);
    area.path[..plen].copy_from_slice(&path.as_bytes()[..plen]);
    area.path_len = plen as u16;
    if area.runs.try_reserve_exact(runs.len()).is_err() {
        return ENOMEM;
    }
    for (logical, physical, len) in runs {
        area.runs.push(SwapRun {
            logical,
            physical,
            len,
        });
    }
    // Validate the on-disk header.  A fresh file (or one whose header was never
    // written) is wiped and formatted; a valid header is accepted as-is so a
    // normal swapoff/swapon cycle does not need to rewrite the whole image.
    let mut hdr = [0u8; PAGE_SIZE as usize];
    let base = area.block_for(0).unwrap_or(u64::MAX);
    let valid = base != u64::MAX
        && read_block(area.volume, area.sectors_per_block, base, &mut hdr)
        && header_valid(&hdr, slots);
    if !valid && !zero_and_format(&area) {
        return EIO;
    }
    let mut g = STATE.lock();
    if g.active_count() >= MAX_AREAS {
        return ENOSPC;
    }
    if g.areas
        .iter()
        .any(|a| a.used && a.mount == mount && a.file_id == file_id)
    {
        return EBUSY;
    }
    let Some(slot) = g.areas.iter().position(|a| !a.used) else {
        return ENOSPC;
    };
    g.areas[slot] = area;
    0
}

/// `swapoff(2)`: swap every page of the named area back in, wipe every slot,
/// then retire the area.  On allocation failure the area stays active and the
/// call returns `ENOMEM` (Linux does the same) instead of dropping data.
pub unsafe fn swapoff(path: &str) -> i64 {
    if path.is_empty() || !path.starts_with('/') {
        return EINVAL;
    }
    let _op = OP.lock();
    let idx = match crate::vfs::lookup_nofollow_result(path) {
        Ok(i) => i,
        Err(crate::mount::Error::NotFound) => return ENOENT,
        Err(e) => return errno(e),
    };
    let Some(node) = crate::vfs::node(idx) else {
        return ENOENT;
    };
    let area = match find_area_by_file(node.mount_id, node.file_id) {
        Some(a) => a,
        None => return ENOENT,
    };
    {
        let mut g = STATE.lock();
        g.areas[area].deactivating = true;
    }
    // Let an in-flight reclaim finish: it may already own a slot allocated
    // before `deactivating` was set, and its PTE must be visible to the walk.
    while RECLAIM_BUSY.load(Ordering::Acquire) {
        unsafe { crate::cpu::pause() };
    }
    for _ in 0..4 {
        if !swap_in_area(area) {
            let mut g = STATE.lock();
            g.areas[area].deactivating = false;
            return ENOMEM;
        }
        if count_area_ptes(area) == 0 {
            break;
        }
    }
    if count_area_ptes(area) != 0 {
        let mut g = STATE.lock();
        g.areas[area].deactivating = false;
        return EBUSY;
    }
    let area_copy_ok = zero_slots(area);
    if !area_copy_ok {
        let mut g = STATE.lock();
        g.areas[area].deactivating = false;
        return EIO;
    }
    let mut g = STATE.lock();
    g.areas[area] = SwapArea::new();
    0
}

// ---------------------------------------------------------------------------
// Swap-in
// ---------------------------------------------------------------------------

unsafe fn install_swapped_page(pml4: u64, va: u64, pte: *mut u64) -> bool {
    let old = *pte;
    let Some((area, slot)) = decode(old) else {
        return false;
    };
    let pa = match pmm::alloc_page() {
        Some(p) => p,
        None => {
            reclaim_pages(32);
            match pmm::alloc_page() {
                Some(p) => p,
                None => return false,
            }
        }
    };
    if !read_slot(area, slot, pa) {
        pmm::free_page(pa);
        return false;
    }
    let (writable, exec) = match crate::linux::swap_vma_perm(pml4, va) {
        Some(v) => v,
        None => (old & vmm::WRITE != 0, old & vmm::NX == 0),
    };
    let mut flags = vmm::PRESENT | vmm::USER;
    if writable {
        flags |= vmm::WRITE;
    }
    if !exec {
        flags |= vmm::NX;
    }
    *pte = pa | flags;
    vmm::flush_page(va);
    let cur = crate::cpu::read_cr3_base();
    if pml4 != cur {
        let pcid = vmm::pcid_for(pml4);
        if pcid != 0 {
            crate::cpu::invpcid_single(pcid);
        }
    }
    slot_free(area, slot);
    PSWPIN.fetch_add(1, Ordering::Relaxed);
    true
}

/// Walk every leaf PTE of a Linux PML4.  The callback receives the virtual
/// address and a pointer to the leaf; the pointer is valid for the duration of
/// the call.  Only present/U/S intermediate tables are traversed.
unsafe fn walk_space<F: FnMut(u64, *mut u64) -> bool>(pml4: u64, mut f: F) -> bool {
    if pml4 == 0 {
        return true;
    }
    let p4 = &*(vmm::phys_to_virt(pml4) as *const vmm::PageTable);
    for i4 in 0..256usize {
        let e4 = p4.entries[i4];
        if e4 & vmm::PRESENT == 0 || e4 & vmm::USER == 0 || e4 & vmm::HUGE != 0 {
            continue;
        }
        let pp = &*(vmm::phys_to_virt(e4 & 0x000F_FFFF_FFFF_F000) as *const vmm::PageTable);
        for i3 in 0..512usize {
            let e3 = pp.entries[i3];
            if e3 & vmm::PRESENT == 0 || e3 & vmm::USER == 0 || e3 & vmm::HUGE != 0 {
                continue;
            }
            let pd = &*(vmm::phys_to_virt(e3 & 0x000F_FFFF_FFFF_F000) as *const vmm::PageTable);
            for i2 in 0..512usize {
                let e2 = pd.entries[i2];
                if e2 & vmm::PRESENT == 0 || e2 & vmm::USER == 0 || e2 & vmm::HUGE != 0 {
                    continue;
                }
                let pt = &mut *(vmm::phys_to_virt(e2 & 0x000F_FFFF_FFFF_F000)
                    as *mut vmm::PageTable);
                let base = ((i4 as u64) << 39)
                    | ((i3 as u64) << 30)
                    | ((i2 as u64) << 21);
                for i1 in 0..512usize {
                    let va = base | ((i1 as u64) << 12);
                    if !f(va, &mut pt.entries[i1] as *mut u64) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

unsafe fn swap_in_area(area: usize) -> bool {
    let spaces = crate::linux::all_address_spaces();
    for pml4 in spaces.iter() {
        let mut ok = true;
        let mut failed = false;
        walk_space(*pml4, |va, pte| {
            let e = unsafe { *pte };
            if let Some((a, _)) = decode(e) {
                if a == area && !unsafe { install_swapped_page(*pml4, va, pte) } {
                    failed = true;
                    ok = false;
                    return false;
                }
            }
            true
        });
        if !ok || failed {
            return false;
        }
    }
    true
}

fn count_area_ptes(area: usize) -> u64 {
    let mut n = 0u64;
    let spaces = unsafe { crate::linux::all_address_spaces() };
    for pml4 in spaces {
        unsafe {
            walk_space(pml4, |_va, pte| {
                if let Some((a, _)) = decode(*pte) {
                    if a == area {
                        n += 1;
                    }
                }
                true
            });
        }
    }
    n
}

/// Swap every non-present swap PTE of `pml4` back in.  Used by `fork`: after
/// this the normal present-page COW/share path gives both processes correct
/// semantics without a second swap reference count.
pub unsafe fn swap_in_space(pml4: u64) -> bool {
    let mut ok = true;
    walk_space(pml4, |va, pte| {
        let e = *pte;
        if decode(e).is_some() && !install_swapped_page(pml4, va, pte) {
            ok = false;
            return false;
        }
        true
    });
    ok
}

pub unsafe fn swap_in_range(pml4: u64, start: u64, end: u64) -> bool {
    let mut va = start & !0xfff;
    while va < end {
        if let Some(pte) = vmm::leaf_pte_ptr(pml4, va) {
            if decode(*pte).is_some() && !install_swapped_page(pml4, va, pte) {
                return false;
            }
        }
        va += PAGE_SIZE;
    }
    true
}

/// Release the slot named by a swap PTE that the caller has just cleared.
pub fn release_entry(entry: u64) -> bool {
    if let Some((area, slot)) = decode(entry) {
        slot_free(area, slot);
        true
    } else {
        false
    }
}

pub fn count_swap_range(pml4: u64, start: u64, end: u64) -> u64 {
    let mut n = 0u64;
    let mut va = start & !0xfff;
    while va < end {
        unsafe {
            if let Some(pte) = vmm::leaf_pte_ptr(pml4, va) {
                if decode(*pte).is_some() {
                    n += 1;
                }
            }
        }
        va += PAGE_SIZE;
    }
    n
}

pub fn count_swap_space(pml4: u64) -> u64 {
    let mut n = 0u64;
    unsafe {
        walk_space(pml4, |_va, pte| {
            if decode(*pte).is_some() {
                n += 1;
            }
            true
        });
    }
    n
}

// ---------------------------------------------------------------------------
// Reclaim / pageout
// ---------------------------------------------------------------------------

fn active_swap_exists() -> bool {
    let g = STATE.lock();
    g.areas.iter().any(|a| a.used && !a.deactivating)
}

fn swap_out_candidate(c: &crate::linux::SwapCandidate) -> bool {
    let flags = c.flags;
    if flags & (vmm::PRESENT | vmm::USER) != (vmm::PRESENT | vmm::USER) {
        return false;
    }
    if flags & (vmm::CACHE | vmm::SHARED | vmm::REF | vmm::SECRET) != 0 {
        return false;
    }
    // Swap entries do not carry PTE key bits yet; keeping key-tagged pages
    // resident preserves their enforcement instead of silently retagging a
    // page with the default key on swap-in.
    if flags & vmm::PKEY_MASK != 0 {
        return false;
    }
    if flags & vmm::COW != 0 && crate::pageref::refs(c.pa) > 1 {
        return false;
    }
    let Some((area, slot)) = slot_alloc() else {
        return false;
    };
    if !write_slot(area, slot, c.pa) {
        slot_free(area, slot);
        return false;
    }
    let writable = flags & vmm::WRITE != 0;
    let exec = flags & vmm::NX == 0;
    let entry = make_entry(area, slot, writable, exec);
    if !unsafe { crate::linux::swap_commit_out(c.pml4, c.va, c.pa, flags, entry) } {
        slot_free(area, slot);
        return false;
    }
    PSWPOUT.fetch_add(1, Ordering::Relaxed);
    true
}

/// Reclaim up to `want` anonymous pages, round-robin over known Linux address
/// spaces.  Returns the number actually written to swap.
pub fn reclaim_pages(want: usize) -> usize {
    if want == 0 || !active_swap_exists() {
        return 0;
    }
    if RECLAIM_BUSY.swap(true, Ordering::AcqRel) {
        return 0;
    }
    let mut out: Vec<crate::linux::SwapCandidate> = Vec::new();
    let mut done = 0usize;
    if out.try_reserve_exact(want).is_err() {
        RECLAIM_BUSY.store(false, Ordering::Release);
        return 0;
    }
    let spaces = unsafe { crate::linux::swap_space_count() };
    if spaces == 0 {
        RECLAIM_BUSY.store(false, Ordering::Release);
        return 0;
    }
    let mut scanned = 0usize;
    while out.len() < want && scanned < spaces * 2 {
        let space = RECLAIM_SPACE.fetch_add(1, Ordering::Relaxed) % spaces;
        let next = unsafe { crate::linux::swap_scan_space(space, want - out.len(), &mut out) };
        let _ = next;
        scanned += 1;
        if out.len() >= want || scanned >= spaces * 2 {
            break;
        }
    }
    for c in out.iter() {
        if swap_out_candidate(c) {
            done += 1;
        }
    }
    RECLAIM_BUSY.store(false, Ordering::Release);
    done
}

/// Called before a Linux fault allocates a page.  Reclaims in bounded batches
/// once the PMM falls below the watermark; the same path is exercised by an
/// oversized anonymous mapping, not only by explicit `MADV_PAGEOUT`.
pub fn pressure_gate() {
    if !active_swap_exists() {
        return;
    }
    let s = pmm::stats();
    if s.free < watermark_bytes(s.total) {
        reclaim_pages(64);
    }
}

/// Allocator-failure fallback: one larger reclaim attempt before the caller
/// reports ENOMEM.
pub fn pressure_relief() {
    if active_swap_exists() {
        reclaim_pages(128);
    }
}

/// `MADV_PAGEOUT` on a private range.  File-cache pages are left to the page
/// cache's existing clean-LRU/reverse-map eviction; this path moves private
/// anonymous pages (including private COW copies) into swap.
pub unsafe fn pageout_range(pml4: u64, start: u64, end: u64) -> u64 {
    if !active_swap_exists() {
        return 0;
    }
    let mut done = 0u64;
    let mut va = start & !0xfff;
    while va < end {
        if let Some(pte) = vmm::leaf_pte_ptr(pml4, va) {
            let e = *pte;
            if e & vmm::PRESENT != 0 && e & vmm::USER != 0 && e & (vmm::CACHE | vmm::SHARED | vmm::REF) == 0
            {
                let c = crate::linux::SwapCandidate {
                    pml4,
                    va,
                    pa: e & 0x000F_FFFF_FFFF_F000,
                    flags: e & !(vmm::ACCESSED | vmm::DIRTY),
                };
                if swap_out_candidate(&c) {
                    done += 1;
                }
            }
        }
        va += PAGE_SIZE;
    }
    done
}

// ---------------------------------------------------------------------------
// Queries for /proc and VFS
// ---------------------------------------------------------------------------

pub fn totals() -> (u64, u64) {
    let g = STATE.lock();
    let mut total = 0u64;
    let mut used = 0u64;
    for a in g.areas.iter().filter(|a| a.used) {
        total = total.saturating_add((a.total_slots as u64) * PAGE_SIZE);
        used = used.saturating_add((a.used_slots as u64) * PAGE_SIZE);
    }
    (total, used)
}

pub fn info_snapshot() -> [SwapInfo; MAX_AREAS] {
    let g = STATE.lock();
    let mut out = [SwapInfo {
        path: [0; SWAP_PATH_MAX],
        path_len: 0,
        total_bytes: 0,
        used_bytes: 0,
        priority: 0,
    }; MAX_AREAS];
    for (i, a) in g.areas.iter().filter(|a| a.used).enumerate() {
        out[i] = SwapInfo {
            path: a.path,
            path_len: a.path_len,
            total_bytes: (a.total_slots as u64) * PAGE_SIZE,
            used_bytes: (a.used_slots as u64) * PAGE_SIZE,
            priority: a.priority,
        };
    }
    out
}

pub fn stats() -> (u64, u64) {
    (
        PSWPIN.load(Ordering::Relaxed),
        PSWPOUT.load(Ordering::Relaxed),
    )
}

/// True when the VFS node names an active swap area, including an alias (hard
/// link or second path) of the same FFS2 inode.  The generation check keeps a
/// recycled node slot from inheriting an old area's refusal.
pub fn is_busy_node(node: u32, gen: u32) -> bool {
    let Some(n) = crate::vfs::node(node) else {
        return false;
    };
    if n.generation != gen || n.mount_id == 0 {
        return false;
    }
    let (mount, file_id) = (n.mount_id, n.file_id);
    let g = STATE.lock();
    g.areas
        .iter()
        .any(|a| a.used && a.mount == mount && a.file_id == file_id)
}

pub fn uses_mount(mount: u8) -> bool {
    let g = STATE.lock();
    g.areas.iter().any(|a| a.used && a.mount == mount)
}

pub fn active() -> bool {
    let g = STATE.lock();
    g.areas.iter().any(|a| a.used)
}

/// `/proc/swaps` sizes are reported in 1 KiB units.
pub fn totals_kb() -> (u64, u64) {
    let (t, u) = totals();
    (t / 1024, u / 1024)
}

pub fn page_kb() -> u64 {
    PAGE_KB
}
