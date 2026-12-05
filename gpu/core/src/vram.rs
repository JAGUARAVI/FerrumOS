//! VRAM/GTT address-space management.
//!
//! A real GPU driver owns two allocators: a **VRAM** allocator over the
//! device's local memory and a **GTT** allocator over system memory mapped
//! through the GPU's page tables.  This module implements both as bounded
//! first-fit arenas with an aligned allocation API, plus the page-table
//! walk that turns an allocation into the level-2 entries a GFX/SDMA engine
//! consumes.
//!
//! Design limits, stated because they matter for hardware:
//! * VRAM is a single contiguous arena per memory type.  Real cards have
//!   several visible/heap regions; the driver requests a visible carve-out
//!   and falls back to the GTT for scanout when the surface is larger.
//! * Addresses are 4 KiB-granular.  AMD GMC and NVIDIA MMU both use 4 KiB
//!   PTEs for the paths implemented here; 2 MiB pages are a throughput
//!   optimisation, not a requirement.
//! * There is no eviction/reclaim.  An out-of-space allocation fails with
//!   `NoSpace`; the caller is expected to free transient buffers, exactly
//!   what the bounded kernel BO table does.

use alloc::vec::Vec;
use core::cmp::min;

use crate::{GpuError, GpuResult, PAGE};

/// Minimum alignment any real surface needs (scanout pitch is 64-byte
/// aligned, tile swizzles are at least 256).
pub const MIN_ALIGN: u64 = PAGE;

/// One contiguous allocation inside an arena.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Alloc {
    /// Byte offset from arena base.
    pub offset: u64,
    /// Size in bytes, rounded up to `PAGE`.
    pub size: u64,
    /// Handle the client uses; `0` is never valid.
    pub handle: u32,
    /// GPU (bus) address this allocation is visible at.
    pub gpu_addr: u64,
    /// True for VRAM-backed, false for GTT-backed.
    pub vram: bool,
}

impl Alloc {
    pub fn end(&self) -> u64 {
        self.offset + self.size
    }
}

#[derive(Clone, Copy)]
struct FreeRun {
    start: u64,
    len: u64,
}

/// One arena: VRAM or GTT.  `bus_base` is the address the GPU MMU uses for
/// offset 0 (VRAM base for the local heap, GTT window base for system
/// memory).
pub struct Arena {
    bus_base: u64,
    capacity: u64,
    free: Vec<FreeRun>,
    live: Vec<Alloc>,
    next_handle: u32,
    vram: bool,
}

impl Arena {
    pub fn new(bus_base: u64, capacity: u64, vram: bool) -> Self {
        let mut free = Vec::new();
        if capacity >= PAGE {
            free.push(FreeRun {
                start: 0,
                len: capacity & !(PAGE - 1),
            });
        }
        Arena {
            bus_base,
            capacity: capacity & !(PAGE - 1),
            free,
            live: Vec::new(),
            next_handle: 1,
            vram,
        }
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    pub fn free_bytes(&self) -> u64 {
        self.free.iter().map(|r| r.len).sum()
    }

    pub fn used_bytes(&self) -> u64 {
        self.capacity - self.free_bytes()
    }

    pub fn live(&self) -> &[Alloc] {
        &self.live
    }

    pub fn get(&self, handle: u32) -> Option<&Alloc> {
        self.live.iter().find(|a| a.handle == handle)
    }

    fn align_up(v: u64, align: u64) -> u64 {
        let a = align.max(MIN_ALIGN);
        (v + a - 1) & !(a - 1)
    }

    /// First-fit allocate `size` bytes with `align` (power of two).
    pub fn alloc(&mut self, size: u64, align: u64) -> GpuResult<Alloc> {
        if size == 0 {
            return Err(GpuError::NoSpace);
        }
        let size = Self::align_up(size, PAGE);
        if align == 0 || !align.is_power_of_two() {
            return Err(GpuError::NoSpace);
        }
        let mut best: Option<usize> = None;
        let mut best_off = 0u64;
        for (i, run) in self.free.iter().enumerate() {
            let off = Self::align_up(run.start, align);
            if off < run.start {
                continue;
            }
            let pad = off - run.start;
            if run.len >= pad + size {
                // Best fit keeps the large contiguous run available for a
                // scanout surface; first fit fragments a 256 MiB VRAM heap
                // quickly with the ring/buffer churn a compositor produces.
                let waste = run.len - (pad + size);
                match best {
                    Some(b) if self.free[b].len - best_off <= waste => {}
                    _ => {
                        best = Some(i);
                        best_off = pad;
                    }
                }
            }
        }
        let Some(i) = best else {
            return Err(GpuError::NoSpace);
        };
        let run = self.free[i];
        let offset = run.start + best_off;
        let consumed = best_off + size;
        if consumed == run.len {
            self.free.remove(i);
        } else {
            let run = &mut self.free[i];
            run.start += consumed;
            run.len -= consumed;
        }
        let handle = self.next_handle;
        self.next_handle = self.next_handle.checked_add(1).ok_or(GpuError::NoSpace)?;
        let alloc = Alloc {
            offset,
            size,
            handle,
            gpu_addr: self.bus_base + offset,
            vram: self.vram,
        };
        self.live.push(alloc);
        Ok(alloc)
    }

    /// Free a handle and coalesce the neighbouring free runs.
    pub fn free(&mut self, handle: u32) -> GpuResult<()> {
        let Some(pos) = self.live.iter().position(|a| a.handle == handle) else {
            return Err(GpuError::NoSpace);
        };
        let a = self.live.remove(pos);
        let mut start = a.offset;
        let mut len = a.size;
        let mut i = 0;
        while i < self.free.len() {
            let r = &self.free[i];
            if r.start + r.len == start {
                start = r.start;
                len += r.len;
                self.free.remove(i);
                i = 0;
                continue;
            }
            if start + len == r.start {
                len += r.len;
                self.free.remove(i);
                i = 0;
                continue;
            }
            i += 1;
        }
        self.free.push(FreeRun { start, len });
        self.free.sort_by_key(|r| r.start);
        Ok(())
    }

    /// Largest single free run, which is what a full-screen scanout at a
    /// multi-monitor resolution needs.
    pub fn largest_free(&self) -> u64 {
        self.free.iter().map(|r| r.len).max().unwrap_or(0)
    }
}

/// One page-table entry as the engine sees it.  The same value layout is
/// consumed by AMD's GMC (with a different flag encoding per generation) and
/// NVIDIA's MMU, so the driver keeps a vendor-neutral description and each
/// backend encodes it at submit time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pte {
    /// Page-aligned bus address of the backing page.
    pub addr: u64,
    pub present: bool,
    pub writable: bool,
    /// Cache/system-memory bit (AMD: S; NVIDIA: aperture).
    pub system: bool,
}

impl Pte {
    pub fn ram(addr: u64) -> Self {
        Pte {
            addr: addr & !(PAGE - 1),
            present: true,
            writable: true,
            system: false,
        }
    }

    pub fn system(addr: u64) -> Self {
        Pte {
            addr: addr & !(PAGE - 1),
            present: true,
            writable: true,
            system: true,
        }
    }
}

/// A bounded page table: 512 entries per level-2 table is the hardware
/// granularity, but a driver that only ever maps its own arenas can keep the
/// table dense and index by page number.  `MAX_PTES` bounds kernel memory;
/// callers needing more must grow the arena, not the table.
pub const MAX_PTES: usize = 8192;

pub struct PageTable {
    base: u64,
    entries: Vec<Pte>,
}

impl PageTable {
    /// `base` is the GPU-virtual address that `entries[0]` maps (the start
    /// of the arena).  Sparse tables are not supported: entry `i` covers
    /// `base + i*PAGE`, which is exactly how the driver lays out its GTT.
    pub fn new(base: u64) -> Self {
        PageTable {
            base,
            entries: Vec::new(),
        }
    }

    pub fn base(&self) -> u64 {
        self.base
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Map `size` bytes starting at arena offset `offset`.  Grows the dense
    /// table to cover the highest page touched.
    pub fn map_range(&mut self, offset: u64, size: u64, system: bool, page_addr: u64) -> GpuResult<()> {
        if size == 0 || offset & (PAGE - 1) != 0 {
            return Err(GpuError::InvalidMode);
        }
        let first = (offset / PAGE) as usize;
        let count = ((size + PAGE - 1) / PAGE) as usize;
        let last = first.checked_add(count).ok_or(GpuError::NoSpace)?;
        if last > MAX_PTES {
            return Err(GpuError::NoSpace);
        }
        if self.entries.len() < last {
            self.entries.resize(last, Pte { addr: 0, present: false, writable: false, system: false });
        }
        for i in 0..count {
            let addr = page_addr + (i as u64) * PAGE;
            self.entries[first + i] = if system {
                Pte::system(addr)
            } else {
                Pte::ram(addr)
            };
        }
        Ok(())
    }

    pub fn unmap_range(&mut self, offset: u64, size: u64) {
        let first = (offset / PAGE) as usize;
        let count = ((size + PAGE - 1) / PAGE) as usize;
        let last = min(first.saturating_add(count), self.entries.len());
        if first >= self.entries.len() {
            return;
        }
        for e in &mut self.entries[first..last] {
            *e = Pte { addr: 0, present: false, writable: false, system: false };
        }
        while self.entries.last().map_or(false, |e| !e.present) {
            self.entries.pop();
        }
    }

    pub fn translate(&self, gpu_addr: u64) -> Option<Pte> {
        if gpu_addr < self.base {
            return None;
        }
        let idx = ((gpu_addr - self.base) / PAGE) as usize;
        self.entries.get(idx).copied().filter(|e| e.present)
    }
}

/// The device's memory manager: a visible VRAM carve-out, the GTT window and
/// a table describing both to the engines.
pub struct MemoryManager {
    pub vram: Arena,
    pub gtt: Arena,
    /// Page table covering the VRAM arena (entry 0 = VRAM offset 0).
    pub vram_tables: PageTable,
    /// Page table covering the GTT arena (entry 0 = GTT offset 0).
    pub gtt_tables: PageTable,
    /// Bytes of VRAM the firmware left unreserved for the driver.
    pub vram_total: u64,
    /// Bytes of the GTT aperture the firmware programmed.
    pub gtt_total: u64,
}

impl MemoryManager {
    /// `vram_base`/`gtt_base` are the GPU-visible bases (MC_VM_FB_LOCATION
    /// and the GTT aperture); `visible` is the portion the driver may use.
    pub fn new(vram_base: u64, visible: u64, gtt_base: u64, gtt_span: u64) -> Self {
        MemoryManager {
            vram: Arena::new(vram_base, visible, true),
            gtt: Arena::new(gtt_base, gtt_span, false),
            vram_tables: PageTable::new(vram_base),
            gtt_tables: PageTable::new(gtt_base),
            vram_total: visible,
            gtt_total: gtt_span,
        }
    }

    /// Allocate a VRAM surface and program its PTEs.
    pub fn alloc_vram(&mut self, size: u64, align: u64) -> GpuResult<Alloc> {
        let a = self.vram.alloc(size, align)?;
        self.vram_tables
            .map_range(a.offset, a.size, false, a.gpu_addr)?;
        Ok(a)
    }

    /// Allocate a GTT (system-memory) surface.  `backing` is the physical
    /// address of the page the kernel provided.
    pub fn alloc_gtt(&mut self, size: u64, align: u64, backing: u64) -> GpuResult<Alloc> {
        let a = self.gtt.alloc(size, align)?;
        self.gtt_tables
            .map_range(a.offset, a.size, true, backing)?;
        Ok(a)
    }

    pub fn free(&mut self, alloc: &Alloc) -> GpuResult<()> {
        if alloc.vram {
            self.vram_tables.unmap_range(alloc.offset, alloc.size);
            self.vram.free(alloc.handle)
        } else {
            self.gtt_tables.unmap_range(alloc.offset, alloc.size);
            self.gtt.free(alloc.handle)
        }
    }

    /// Resolve a GPU address through the table that owns it.
    pub fn translate(&self, gpu_addr: u64) -> Option<Pte> {
        if gpu_addr >= self.vram_tables.base() && gpu_addr < self.vram_tables.base() + self.vram_total {
            return self.vram_tables.translate(gpu_addr);
        }
        self.gtt_tables.translate(gpu_addr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vram_alloc_free_and_coalesce() {
        let mut a = Arena::new(0x1_0000_0000, 16 * PAGE, true);
        let first = a.alloc(2 * PAGE, PAGE).unwrap();
        let second = a.alloc(3 * PAGE, PAGE).unwrap();
        assert_eq!(first.offset, 0);
        assert_eq!(second.offset, 2 * PAGE);
        assert_eq!(a.used_bytes(), 5 * PAGE);
        a.free(first.handle).unwrap();
        // The gap [0,2P) is free but the tail [5P,16P) is larger, so the
        // largest contiguous run is 11 pages, not the just-freed 2.
        assert_eq!(a.largest_free(), 11 * PAGE);
        a.free(second.handle).unwrap();
        assert_eq!(a.largest_free(), 16 * PAGE);
        assert_eq!(a.free_bytes(), a.capacity());
    }

    #[test]
    fn alignment_is_honoured() {
        let mut a = Arena::new(0, 64 * PAGE, true);
        let _ = a.alloc(PAGE, PAGE).unwrap();
        let x = a.alloc(PAGE, 16 * PAGE).unwrap();
        assert_eq!(x.offset % (16 * PAGE), 0);
        assert_eq!(x.offset, 16 * PAGE);
    }

    #[test]
    fn out_of_space_is_reported() {
        let mut a = Arena::new(0, 4 * PAGE, true);
        let _ = a.alloc(4 * PAGE, PAGE).unwrap();
        assert_eq!(a.alloc(PAGE, PAGE), Err(GpuError::NoSpace));
    }

    #[test]
    fn page_table_maps_both_heaps() {
        let mut mm = MemoryManager::new(0x1_0000_0000, 16 * PAGE, 0x2_0000_0000, 16 * PAGE);
        let v = mm.alloc_vram(PAGE, PAGE).unwrap();
        assert_eq!(
            mm.translate(v.gpu_addr),
            Some(Pte::ram(v.gpu_addr))
        );
        let g = mm.alloc_gtt(PAGE, PAGE, 0x3_0000_0000).unwrap();
        let pte = mm.translate(g.gpu_addr).unwrap();
        assert!(pte.system);
        assert_eq!(pte.addr, 0x3_0000_0000);
    }

    #[test]
    fn table_is_bounded() {
        let mut t = PageTable::new(0);
        let too_much = (MAX_PTES as u64 + 1) * PAGE;
        assert_eq!(t.map_range(0, too_much, false, 0), Err(GpuError::NoSpace));
    }
}
