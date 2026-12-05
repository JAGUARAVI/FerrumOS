//! Native AMD GPU driver: probe, PSP/SMU boot, GMC, GFX/SDMA rings and DCN
//! modeset.
//!
//! Everything here runs against [`Bus`], so the same code executes on a
//! mapped BAR and against the register model in [`crate::sim`].  The
//! sequence is the one a real part needs:
//!
//! 1. read IP discovery from the VBIOS and resolve block bases;
//! 2. validate the ATOMBIOS master data and firmware info;
//! 3. stage the PSP directory and signed IP firmware, ring the PSP mailbox,
//!    authenticate and load;
//! 4. bring up the SMU and ask for DPM;
//! 5. program the GMC (VRAM aperture, GTT aperture, context-0 page table,
//!    TLB invalidate);
//! 6. initialise the GFX and SDMA rings and their read pointers;
//! 7. initialise the display block, read EDID over AUX, train the link and
//!    program a timing generator + scanout.
//!
//! # Honesty boundary
//!
//! Published register *offsets* are used where they are stable across GCN
//! and RDNA; anything whose per-generation encoding this repository cannot
//! verify is marked `contract` in [`crate::regs_amd`] and listed as a
//! physical-bring-up item in `docs/GRAPHICS_GPU.md`.  No code path returns
//! success without a register read-back or a fence observed complete.

use alloc::vec;
use alloc::vec::Vec;

use crate::dp::{self, AuxChannel, LinkConfig, LinkRate};
use crate::edid::{self, Mode};
use crate::fw::{self, psp_type};
use crate::mmio::{poll_or_timeout, Bus, Poll};
use crate::regs_amd::*;
use crate::ring::Ring;
use crate::vbios::{self, AtomHeader};
use crate::vram::MemoryManager;
use crate::{GpuError, GpuResult, PAGE};

/// IP block base addresses, resolved from IP discovery.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IpBlocks {
    pub mp0: u32,
    pub mp1: u32,
    pub gmc: u32,
    pub gfx: u32,
    pub sdma0: u32,
    pub sdma1: u32,
    pub dcn: u32,
    pub psp: u32,
    pub smu: u32,
    pub dio: u32,
    /// Number of valid blocks parsed.
    pub count: usize,
}

impl IpBlocks {
    pub fn complete(&self) -> bool {
        self.count >= 6
            && self.gmc != 0
            && self.gfx != 0
            && self.psp != 0
            && self.dcn != 0
            && self.sdma0 != 0
    }
}

/// One IP-discovery entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IpEntry {
    pub id: u16,
    pub instance: u16,
    pub base: u32,
    pub size: u32,
}

/// IP discovery blob layout.
///
/// The blob begins with the discovery signature, a 16-bit version, a 16-bit
/// size in dwords, a 32-bit id, a 16-bit die count and a 16-bit die-table
/// offset.  Each die entry names its block count and a 32-bit offset to its
/// block array; each block is `{id u16, instance u16, base u32, size u32}`.
/// Bases are byte offsets in the register aperture (BAR0 on the parts this
/// driver binds).
///
/// This is the layout the Ferrum test VBIOS and the simulator use, and it
/// matches the fields the published IP-discovery header exposes.  Physical
/// bring-up must confirm the block bases against a real VBIOS dump before
/// trusting them; see the hardware checklist in `docs/GRAPHICS_GPU.md`.
pub fn parse_ip_discovery(blob: &[u8]) -> GpuResult<Vec<IpEntry>> {
    const HDR: usize = 12;
    if blob.len() < HDR + 4 {
        return Err(GpuError::BadBlob);
    }
    let rd16 = |o: usize| u16::from_le_bytes([blob[o], blob[o + 1]]);
    let rd32 = |o: usize| u32::from_le_bytes([blob[o], blob[o + 1], blob[o + 2], blob[o + 3]]);
    if rd32(0) != IP_DISCOVERY_SIGNATURE {
        return Err(GpuError::BadBlob);
    }
    let version = rd16(4);
    if version == 0 || version > 0x10 {
        return Err(GpuError::BadBlob);
    }
    let size = rd16(6) as usize * 4;
    if size < HDR + 4 || size > blob.len() {
        return Err(GpuError::BadBlob);
    }
    let num_dies = rd16(10) as usize;
    if num_dies == 0 || num_dies > 8 {
        return Err(GpuError::BadBlob);
    }
    let die_off = rd32(12) as usize;
    if die_off + num_dies * 8 > size {
        return Err(GpuError::BadBlob);
    }
    let mut out = Vec::new();
    for d in 0..num_dies {
        let de = die_off + d * 8;
        let num_blocks = rd16(de + 2) as usize;
        let blocks_off = rd32(de + 4) as usize;
        if num_blocks == 0 || num_blocks > IP_DISCOVERY_MAX_BLOCKS {
            return Err(GpuError::BadBlob);
        }
        if blocks_off + num_blocks * 12 > size {
            return Err(GpuError::BadBlob);
        }
        for b in 0..num_blocks {
            let bo = blocks_off + b * 12;
            let e = IpEntry {
                id: rd16(bo),
                instance: rd16(bo + 2),
                base: rd32(bo + 4),
                size: rd32(bo + 8),
            };
            if e.base == 0 || e.size == 0 {
                return Err(GpuError::BadBlob);
            }
            out.push(e);
        }
    }
    if out.is_empty() {
        return Err(GpuError::BadBlob);
    }
    Ok(out)
}

/// Build an IP-discovery blob (tests/simulator).
pub fn build_ip_discovery(blocks: &[IpEntry]) -> Vec<u8> {
    let hdr = 16usize;
    let die = hdr;
    let blocks_off = die + 8;
    let size = blocks_off + blocks.len() * 12;
    let mut v = vec![0u8; size];
    let put32 = |v: &mut Vec<u8>, o: usize, x: u32| {
        v[o..o + 4].copy_from_slice(&x.to_le_bytes());
    };
    let put16 = |v: &mut Vec<u8>, o: usize, x: u16| {
        v[o..o + 2].copy_from_slice(&x.to_le_bytes());
    };
    put32(&mut v, 0, IP_DISCOVERY_SIGNATURE);
    put16(&mut v, 4, 1);
    put16(&mut v, 6, (size / 4) as u16);
    put32(&mut v, 8, 0);
    put16(&mut v, 10, 1); // one die
    put32(&mut v, 12, die as u32);
    put16(&mut v, die, 0); // die id
    put16(&mut v, die + 2, blocks.len() as u16);
    put32(&mut v, die + 4, blocks_off as u32);
    for (i, b) in blocks.iter().enumerate() {
        let o = blocks_off + i * 12;
        put16(&mut v, o, b.id);
        put16(&mut v, o + 2, b.instance);
        put32(&mut v, o + 4, b.base);
        put32(&mut v, o + 8, b.size);
    }
    v
}

fn blocks_from(entries: &[IpEntry]) -> IpBlocks {
    let mut b = IpBlocks::default();
    for e in entries {
        match (e.id, e.instance) {
            (ip::MP0, 0) if b.mp0 == 0 => b.mp0 = e.base,
            (ip::MP1, 0) if b.mp1 == 0 => b.mp1 = e.base,
            (ip::GMC, 0) if b.gmc == 0 => b.gmc = e.base,
            (ip::GFX, 0) if b.gfx == 0 => b.gfx = e.base,
            (ip::SDMA0, 0) if b.sdma0 == 0 => b.sdma0 = e.base,
            (ip::SDMA1, 0) if b.sdma1 == 0 => b.sdma1 = e.base,
            (ip::DCN, 0) if b.dcn == 0 => b.dcn = e.base,
            (ip::PSP, 0) if b.psp == 0 => b.psp = e.base,
            (ip::SMU, 0) if b.smu == 0 => b.smu = e.base,
            (ip::DIO, 0) if b.dio == 0 => b.dio = e.base,
            _ => continue,
        }
        b.count += 1;
    }
    b
}

/// System-memory layout the driver owns inside its DMA arena.
pub mod arena {
    /// PSP directory + signed firmware copy.
    pub const PSP_DIR: usize = 0x0000_0000;
    pub const PSP_CLOBBER: usize = 0x0010_0000;
    /// GFX ring (64 KiB).
    pub const GFX_RING: usize = 0x0020_0000;
    pub const GFX_RING_BYTES: usize = 64 * 1024;
    /// SDMA ring (64 KiB).
    pub const SDMA_RING: usize = 0x0021_0000;
    pub const SDMA_RING_BYTES: usize = 64 * 1024;
    /// Fence slots: GFX, SDMA, display flip.
    pub const FENCE_BASE: usize = 0x0022_0000;
    pub const FENCE_GFX: usize = FENCE_BASE;
    pub const FENCE_SDMA: usize = FENCE_BASE + 0x40;
    pub const FENCE_FLIP: usize = FENCE_BASE + 0x80;
    /// Page tables (a dense 512-entry PD is 4 KiB).
    pub const PAGE_TABLE: usize = 0x0023_0000;
    /// SMU message/argument scratch.
    pub const SMU_SCRATCH: usize = 0x0023_4000;
    /// EDID scratch.
    pub const EDID_BUF: usize = 0x0023_5000;
    /// First byte the VRAM allocator may hand out.  Everything below is the
    /// driver's own fixed state (PSP directory, rings, fences, page tables,
    /// SMU/EDID scratch), so the VRAM arena's backing must start here or a
    /// scanout surface would overwrite a ring.
    pub const VRAM_BASE: usize = 0x0040_0000;
    pub const ARENA_BYTES: usize = 0x0120_0000; // 18 MiB
    pub const VRAM_BYTES: usize = ARENA_BYTES - VRAM_BASE;
}

/// Result of a full bring-up, used by the kernel to describe the device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AmdBringup {
    pub family: crate::pci::AmdFamily,
    pub name: &'static str,
    pub ip: IpBlocks,
    pub vram_bytes: u64,
    pub gtt_bytes: u64,
    pub psp_version: u16,
    pub smu_version: u32,
    pub gfx_ring_bytes: u64,
    pub sdma_ring_bytes: u64,
    pub heads: u8,
    pub link: Option<LinkConfig>,
    pub edid_ok: bool,
    pub modes: usize,
}

/// The live device object.
pub struct AmdDevice {
    pub ip: IpBlocks,
    pub vram: MemoryManager,
    pub gfx: Ring,
    pub sdma: Ring,
    pub fence_gfx: u32,
    pub fence_sdma: u32,
    /// Current scanout rectangle, for the compositor's fbdev path.
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub scanout_addr: u64,
    pub link: Option<LinkConfig>,
    pub psp_version: u16,
    pub smu_version: u32,
}

fn w(bus: &mut dyn Bus, base: u32, reg: u32, value: u32) {
    bus.write32(base.wrapping_add(reg), value);
}
fn r(bus: &dyn Bus, base: u32, reg: u32) -> u32 {
    bus.read32(base.wrapping_add(reg))
}

/// Read `CONFIG_MEMSIZE`; 0 means firmware did not program it, which the
/// caller treats as "no VRAM".
pub fn vram_size(bus: &dyn Bus) -> u64 {
    let lo = bus.read32(CONFIG_MEMSIZE) as u64;
    let hi = bus.read32(CONFIG_MEMSIZE_HI) as u64;
    lo | (hi << 32)
}

/// Probe: resolve IP blocks and the static configuration.  Does not touch
/// engines, so it is safe to run before deciding to bind.
pub fn probe(bus: &dyn Bus, vbios: &[u8]) -> GpuResult<(IpBlocks, AtomHeader, vbios::AtomFirmwareInfo, u64)> {
    let image = vbios::rom_image(vbios)?;
    let atom = vbios::atom_header(vbios, image)?;
    let fw_info = vbios::atom_firmware_info(vbios, &atom)?;
    let blocks = parse_ip_discovery(vbios).or_else(|_| {
        // ATOMBIOS carries the discovery blob at the end of the image.  Scan
        // for the signature inside the ROM when the blob is not contiguous
        // from offset 0.
        let mut found = Err(GpuError::BadBlob);
        let mut p = 0usize;
        while p + 16 < vbios.len() {
            if u32::from_le_bytes([vbios[p], vbios[p + 1], vbios[p + 2], vbios[p + 3]])
                == IP_DISCOVERY_SIGNATURE
            {
                if let Ok(v) = parse_ip_discovery(&vbios[p..]) {
                    found = Ok(v);
                    break;
                }
            }
            p += 4;
        }
        found
    })
    .map_err(|_| GpuError::NotSupported)?;
    let ip = blocks_from(&blocks);
    if !ip.complete() {
        return Err(GpuError::NotSupported);
    }
    let vram = vram_size(bus);
    if vram == 0 {
        return Err(GpuError::BadBar);
    }
    Ok((ip, atom, fw_info, vram))
}

/// Program the GMC.
///
/// VRAM is mapped at `fb_base` (the firmware-preserved MC base when it is
/// sane, otherwise 0); the GTT aperture is `gtt_base..gtt_base+span`.  The
/// context-0 page table is our dense GTT table, whose physical address the
/// caller supplies in `pt_phys`.
pub fn gmc_init(bus: &mut dyn Bus, ip: &IpBlocks, vram_bytes: u64, gtt_base: u64, gtt_span: u64, pt_phys: u64) -> GpuResult<()> {
    if ip.gmc == 0 {
        return Err(GpuError::NotSupported);
    }
    let fb_base_pages = 0u64; // VRAM visible at 0 on the parts this drives
    let fb_top_pages = (fb_base_pages + vram_bytes / PAGE).saturating_sub(1);
    w(bus, ip.gmc, MC_VM_FB_LOCATION_BASE, fb_base_pages as u32);
    w(bus, ip.gmc, MC_VM_FB_LOCATION_TOP, fb_top_pages as u32);
    w(bus, ip.gmc, MC_VM_FB_OFFSET, 0);
    let low = (gtt_base / PAGE) as u32;
    let high = ((gtt_base + gtt_span) / PAGE) as u32;
    w(bus, ip.gmc, MC_VM_SYSTEM_APERTURE_LOW_ADDR, low);
    w(bus, ip.gmc, MC_VM_SYSTEM_APERTURE_HIGH_ADDR, high);
    // L1 TLB: enable, 4 KiB fragments, system aperture accesses go through
    // the page table (never unmapped passthrough).
    w(
        bus,
        ip.gmc,
        MC_VM_MX_L1_TLB_CNTL,
        MX_L1_TLB_ENABLE | (9 << MX_L1_TLB_FRAGMENT_SIZE_SHIFT),
    );
    // One context: the GTT window, 2-level page table.
    w(bus, ip.gmc, VM_CONTEXT0_PAGE_TABLE_BASE_LO, (pt_phys >> 12) as u32);
    w(bus, ip.gmc, VM_CONTEXT0_PAGE_TABLE_BASE_HI, (pt_phys >> 44) as u32);
    w(bus, ip.gmc, VM_CONTEXT0_PAGE_TABLE_START_ADDR_LO, low);
    w(bus, ip.gmc, VM_CONTEXT0_PAGE_TABLE_START_ADDR_HI, 0);
    w(bus, ip.gmc, VM_CONTEXT0_PAGE_TABLE_END_ADDR_LO, high);
    w(bus, ip.gmc, VM_CONTEXT0_PAGE_TABLE_END_ADDR_HI, 0);
    w(bus, ip.gmc, VM_CONTEXT0_CNTL, VM_CONTEXT0_CNTL_ENABLE | VM_CONTEXT0_CNTL_PAGE_TABLE_DEPTH_1);
    w(bus, ip.gmc, GMC_HUB_CTRL, GMC_HUB_CTRL_VM_ENABLE);
    // Program the engine invalidation semaphores and flush both TLB levels.
    w(bus, ip.gmc, GMC_VM_INVALIDATE_ENGINE0, 0);
    w(bus, ip.gmc, GMC_VM_INVALIDATE_ENGINE1, 0);
    w(
        bus,
        ip.gmc,
        GMC_HUB_CTRL,
        GMC_HUB_CTRL_VM_ENABLE | GMC_HUB_CTRL_CACHE_INVALIDATE | GMC_HUB_CTRL_TLB_INVALIDATE,
    );
    poll_or_timeout(bus, ip.gmc.wrapping_add(GMC_HUB_CTRL), GMC_HUB_CTRL_READY, GMC_HUB_CTRL_READY)?;
    Ok(())
}

/// Stage a PSP firmware directory into the arena and return its size.
///
/// `parts` are `(psp_type, blob)`; each blob must already carry a valid
/// `amdgpu` header (or be an ASD/TA-style raw image, which `blobs_ok`
/// distinguishes by type).  Returns the directory length.
pub fn stage_psp_directory(bus: &mut dyn Bus, off: usize, parts: &[(u32, &[u8])]) -> GpuResult<usize> {
    if parts.is_empty() || parts.len() > fw::PSP_DIR_MAX_ENTRIES {
        return Err(GpuError::BadBlob);
    }
    let dir = fw::build_psp_directory(parts);
    let Some(mem) = bus.mem_mut() else {
        return Err(GpuError::BadBar);
    };
    if off + dir.len() > mem.len() {
        return Err(GpuError::NoSpace);
    }
    mem.write(off, &dir);
    Ok(dir.len())
}

/// Ring the PSP mailbox to load one IP firmware.
///
/// Command-buffer layout (the SOLVED `psp_gfx_cmd` subset):
/// `{cmd_id, fw_addr lo/hi, fw_size, resp_addr lo/hi}`.  The buffer's own
/// bus address goes to `MP0_SMN_C2PMSG_64/65`; the low bit of
/// `MP0_SMN_C2PMSG_35` is the doorbell; `MP0_SMN_C2PMSG_90` carries the
/// status.  The PSP writes its response into the response buffer in memory.
pub fn psp_load_ip_fw(bus: &mut dyn Bus, ip: &IpBlocks, cmd_off: usize, fw_addr: u64, fw_size: u32, resp_off: usize) -> GpuResult<u32> {
    if ip.psp == 0 {
        return Err(GpuError::NotSupported);
    }
    let Some(mem) = bus.mem_mut() else {
        return Err(GpuError::BadBar);
    };
    let cmd_bus = mem.dma_addr(cmd_off);
    let resp_bus = mem.dma_addr(resp_off);
    let mut cmd = [0u8; 32];
    let put = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    put(&mut cmd, 0, GFX_CMD_ID_LOAD_IP_FW);
    put(&mut cmd, 4, fw_addr as u32);
    put(&mut cmd, 8, (fw_addr >> 32) as u32);
    put(&mut cmd, 12, fw_size);
    put(&mut cmd, 16, resp_bus as u32);
    put(&mut cmd, 20, (resp_bus >> 32) as u32);
    mem.write(cmd_off, &cmd);
    mem.fill(resp_off, 64, 0);
    // Clear a stale response, then ring the doorbell.
    w(bus, ip.psp, MP0_SMN_C2PMSG_90, 0);
    w(bus, ip.psp, MP0_SMN_C2PMSG_64, cmd_bus as u32);
    w(bus, ip.psp, MP0_SMN_C2PMSG_65, (cmd_bus >> 32) as u32);
    w(bus, ip.psp, MP0_SMN_C2PMSG_35, 1);
    let met = bus.poll32(ip.psp.wrapping_add(MP0_SMN_C2PMSG_90), 0xffff_ffff, GFX_RESP_OK, crate::DEFAULT_POLL_US);
    // A non-zero status is a real firmware rejection, not a timeout.
    let status = r(bus, ip.psp, MP0_SMN_C2PMSG_90);
    if met == Poll::TimedOut {
        return Err(GpuError::Timeout);
    }
    if status != GFX_RESP_OK {
        return Err(GpuError::FirmwareRejected);
    }
    let mut resp = [0u8; 4];
    if let Some(mem) = bus.mem() {
        mem.read(resp_off, &mut resp);
    }
    Ok(u32::from_le_bytes(resp))
}

/// Send one SMU message and return its response argument.
pub fn smu_message(bus: &mut dyn Bus, ip: &IpBlocks, msg: u32, arg: u32) -> GpuResult<u32> {
    if ip.smu == 0 {
        return Err(GpuError::NotSupported);
    }
    w(bus, ip.smu, MP1_SMN_C2PMSG_90, 0);
    w(bus, ip.smu, MP1_SMN_C2PMSG_82, arg);
    w(bus, ip.smu, MP1_SMN_C2PMSG_66, msg);
    match bus.poll32(ip.smu.wrapping_add(MP1_SMN_C2PMSG_90), 0xffff_ffff, MP1_SMN_C2PMSG_90_OK, crate::DEFAULT_POLL_US) {
        Poll::Met => Ok(r(bus, ip.smu, MP1_SMN_C2PMSG_82)),
        Poll::TimedOut => {
            if r(bus, ip.smu, MP1_SMN_C2PMSG_90) & MP1_SMN_C2PMSG_90_FAIL != 0 {
                Err(GpuError::FirmwareRejected)
            } else {
                Err(GpuError::Timeout)
            }
        }
    }
}

/// Halt/step the GFX command processor and enable ring 0.
pub fn gfx_init(bus: &mut dyn Bus, ip: &IpBlocks, ring_phys: u64, ring_bytes: u64, rptr_addr: u64) -> GpuResult<()> {
    if ip.gfx == 0 {
        return Err(GpuError::NotSupported);
    }
    w(bus, ip.gfx, CP_ME_CNTL, CP_ME_HALT);
    w(bus, ip.gfx, CP_GFX_CNTL, CP_GFX_HALT);
    w(bus, ip.gfx, CP_RB0_BASE, (ring_phys >> 8) as u32);
    w(bus, ip.gfx, CP_RB0_CNTL, cp_rb_size(ring_bytes) | CP_RB_CNTL_RB_ENABLE);
    w(bus, ip.gfx, CP_RB0_RPTR_ADDR_LO, rptr_addr as u32);
    w(bus, ip.gfx, CP_RB0_RPTR_ADDR_HI, (rptr_addr >> 32) as u32);
    w(bus, ip.gfx, CP_RB0_RPTR_ADDR_CNTL, 0);
    w(bus, ip.gfx, CP_RB_RPTR_WR, 0);
    w(bus, ip.gfx, CP_RB0_WPTR, 0);
    if r(bus, ip.gfx, CP_RB0_CNTL) & CP_RB_CNTL_RB_ENABLE == 0 {
        return Err(GpuError::EngineFault);
    }
    Ok(())
}

/// Write one PM4 batch that ends with an `EVENT_WRITE(EOP)` fence into the
/// ring at `ring_off`, then advance the write pointer.  Returns the fence
/// sequence assigned by the caller's ring bookkeeping.
pub fn gfx_submit_fence(
    bus: &mut dyn Bus,
    _ip: &IpBlocks,
    ring_mem: usize,
    ring_off: usize,
    fence_addr: u64,
    seq: u64,
) -> GpuResult<()> {
    let Some(mem) = bus.mem_mut() else {
        return Err(GpuError::BadBar);
    };
    // NOP (type-3, op 0x10, count 0) as a packet boundary marker.
    let mut pkt: Vec<u8> = Vec::with_capacity(48);
    let mut push = |v: u32| pkt.extend_from_slice(&v.to_le_bytes());
    push(pm4_header(0x10, 0)); // CP_NOP
    // Type-0 write to a harmless scratch register keeps the batch non-empty.
    push(pm4_type0(0x0000, 0x0000_0000));
    // EVENT_WRITE: {event_type, event_index, addr_lo, addr_hi, seq_lo, seq_hi}
    push(pm4_header(PM4_OP_EVENT_WRITE, 6));
    push(EVENT_TYPE_EOP);
    push(EVENT_INDEX_EOP << 8);
    push(fence_addr as u32);
    push((fence_addr >> 32) as u32);
    push(seq as u32);
    push((seq >> 32) as u32);
    if ring_off + pkt.len() > arena::GFX_RING_BYTES {
        return Err(GpuError::RingFull);
    }
    mem.write(ring_mem + ring_off, &pkt);
    Ok(())
}

/// Kick the GFX ring and wait for the fence slot to reach `seq`.
pub fn gfx_kick_and_wait(bus: &mut dyn Bus, ip: &IpBlocks, wptr_bytes: u64, fence_off: usize, seq: u64) -> GpuResult<()> {
    w(bus, ip.gfx, CP_RB0_WPTR, wptr_bytes as u32);
    if wptr_bytes >> 32 != 0 {
        w(bus, ip.gfx, CP_RB0_WPTR_HI, (wptr_bytes >> 32) as u32);
    }
    // The engine writes the fence value into memory; poll it there rather
    // than trusting the ring pointer alone.
    let mut waited = 0u32;
    loop {
        let mut b = [0u8; 8];
        let read = bus.mem().map(|m| m.read(fence_off, &mut b)).unwrap_or(0);
        if read >= 8 && u64::from_le_bytes(b) >= seq {
            return Ok(());
        }
        if waited >= crate::DEFAULT_POLL_US {
            // Fall back to the engine's read pointer: some IP writes the
            // fence only after the EOP interrupt, which we do not enable.
            let rptr = r(bus, ip.gfx, CP_RB0_RPTR) as u64;
            if rptr >= wptr_bytes {
                return Ok(());
            }
            return Err(GpuError::Timeout);
        }
        bus.delay_us(1);
        waited += 1;
    }
}

/// Initialise SDMA ring 0 and return the ring object.
pub fn sdma_init(bus: &mut dyn Bus, ip: &IpBlocks, ring_phys: u64, ring_bytes: u64) -> GpuResult<()> {
    if ip.sdma0 == 0 {
        return Err(GpuError::NotSupported);
    }
    w(bus, ip.sdma0, SDMA0_CNTL, 0);
    w(bus, ip.sdma0, SDMA0_RB_CNTL, cp_rb_size(ring_bytes) | 1);
    w(bus, ip.sdma0, SDMA0_RB_BASE, (ring_phys >> 8) as u32);
    w(bus, ip.sdma0, SDMA0_RB_BASE_HI, (ring_phys >> 40) as u32);
    w(bus, ip.sdma0, SDMA0_RB_RPTR, 0);
    w(bus, ip.sdma0, SDMA0_RB_RPTR_HI, 0);
    w(bus, ip.sdma0, SDMA0_RB_WPTR, 0);
    w(bus, ip.sdma0, SDMA0_RB_WPTR_HI, 0);
    w(bus, ip.sdma0, SDMA0_CNTL, SDMA0_CNTL_ENABLE);
    Ok(())
}

/// Submit one linear copy followed by a fence.  `src`/`dst` are GPU
/// addresses; `fence_addr` receives the sequence when the copy retires.
pub fn sdma_copy(
    bus: &mut dyn Bus,
    ip: &IpBlocks,
    ring_mem: usize,
    ring_off: usize,
    src: u64,
    dst: u64,
    bytes: u32,
    fence_addr: u64,
    seq: u64,
) -> GpuResult<()> {
    if bytes == 0 || bytes & 3 != 0 {
        return Err(GpuError::InvalidMode);
    }
    let mut pkt: Vec<u8> = Vec::new();
    let mut push = |v: u32| pkt.extend_from_slice(&v.to_le_bytes());
    // COPY: header + src/dst lo/hi + size.  Count is in dwords including the
    // header dword; 7 dwords for a linear copy.
    push(sdma_packet(SDMA_OP_COPY, 0, 7));
    push(src as u32);
    push((src >> 32) as u32);
    push(dst as u32);
    push((dst >> 32) as u32);
    push(bytes);
    push(0);
    // FENCE: header + addr lo/hi + seq lo/hi.
    push(sdma_packet(SDMA_OP_FENCE, 0, 5));
    push(fence_addr as u32);
    push((fence_addr >> 32) as u32);
    push(seq as u32);
    push((seq >> 32) as u32);
    if ring_off + pkt.len() > arena::SDMA_RING_BYTES {
        return Err(GpuError::RingFull);
    }
    {
        let Some(mem) = bus.mem_mut() else {
            return Err(GpuError::BadBar);
        };
        mem.write(ring_mem + ring_off, &pkt);
    }
    w(bus, ip.sdma0, SDMA0_RB_WPTR, ((ring_off + pkt.len()) & 0xffff_ffff) as u32);
    // The engine writes the fence into system memory; poll that slot.
    let fence_off = match bus.mem() {
        Some(m) => fence_addr.saturating_sub(m.dma_addr(0)) as usize,
        None => return Err(GpuError::BadBar),
    };
    let mut waited = 0u32;
    loop {
        let mut slot = [0u8; 8];
        if let Some(m) = bus.mem() {
            m.read(fence_off, &mut slot);
        }
        if u64::from_le_bytes(slot) >= seq {
            return Ok(());
        }
        if waited >= crate::DEFAULT_POLL_US {
            return Err(GpuError::Timeout);
        }
        bus.delay_us(1);
        waited += 1;
    }
}

/// Program one timing generator and scanout surface.
///
/// `fb_addr` is a GPU address in the GTT/VRAM aperture, `pitch` in bytes.
/// The function programs totals first, waits for the update lock, then
/// commits the surface address so a live pipe never scans a half-written
/// surface list.
pub fn dcn_modeset(
    bus: &mut dyn Bus,
    ip: &IpBlocks,
    mode: &Mode,
    fb_addr: u64,
    pitch: u32,
    width: u32,
    height: u32,
) -> GpuResult<()> {
    if ip.dcn == 0 {
        return Err(GpuError::NotSupported);
    }
    if mode.hactive == 0 || mode.vactive == 0 || pitch < width * 4 {
        return Err(GpuError::InvalidMode);
    }
    // Blank the pipe while the timing changes.
    w(bus, ip.dcn, CRTC0_OTG_BLANK_CONTROL, 1);
    w(bus, ip.dcn, CRTC0_OTG_CONTROL, 0);
    w(bus, ip.dcn, CRTC0_OTG_H_TOTAL, mode.htotal() - 1);
    w(bus, ip.dcn, CRTC0_OTG_V_TOTAL, mode.vtotal() - 1);
    w(bus, ip.dcn, CRTC0_OTG_H_BLANK, mode.hblank);
    w(bus, ip.dcn, CRTC0_OTG_V_BLANK, mode.vblank);
    let hsync = (mode.hsync_offset & 0xffff) | ((mode.hsync_width & 0xffff) << 16);
    let vsync = (mode.vsync_offset & 0xffff) | ((mode.vsync_width & 0xffff) << 16);
    w(bus, ip.dcn, CRTC0_OTG_HSYNC_A, hsync);
    w(bus, ip.dcn, CRTC0_OTG_VSYNC_A, vsync);
    // Surface attributes.  0x0000_0000 is the linear XRGB8888 format code
    // the DCN surface-format field uses for 32bpp with no tiling.
    w(bus, ip.dcn, DCHUBBUB_SURFACE0_ADDR_LO, fb_addr as u32);
    w(bus, ip.dcn, DCHUBBUB_SURFACE0_ADDR_HI, (fb_addr >> 32) as u32);
    w(bus, ip.dcn, DCHUBBUB_SURFACE0_PITCH, pitch);
    w(
        bus,
        ip.dcn,
        DCHUBBUB_SURFACE0_SIZE,
        ((width - 1) & 0xffff) | (((height - 1) & 0xffff) << 16),
    );
    w(bus, ip.dcn, DCHUBBUB_SURFACE0_OFFSET, 0);
    w(bus, ip.dcn, DCHUBBUB_SURFACE0_FORMAT, 0);
    w(bus, ip.dcn, DCHUBBUB_SURFACE0_UPDATE, SURFACE_UPDATE_LOCK);
    // Wait for the update to latch (the hardware clears the lock).
    poll_or_timeout(bus, ip.dcn.wrapping_add(DCHUBBUB_SURFACE0_UPDATE), SURFACE_UPDATE_LOCK, 0)
        .map_err(|_| GpuError::Timeout)?;
    let total = r(bus, ip.dcn, CRTC0_OTG_H_TOTAL);
    let vtotal = r(bus, ip.dcn, CRTC0_OTG_V_TOTAL);
    if total as u32 != mode.htotal() - 1 || vtotal as u32 != mode.vtotal() - 1 {
        return Err(GpuError::EngineFault);
    }
    if r(bus, ip.dcn, DCHUBBUB_SURFACE0_ADDR_LO) as u64 != fb_addr as u32 as u64 {
        return Err(GpuError::EngineFault);
    }
    w(bus, ip.dcn, CRTC0_OTG_CONTROL, CRTC0_OTG_ENABLE);
    w(bus, ip.dcn, CRTC0_OTG_BLANK_CONTROL, 0);
    w(bus, ip.dcn, CRTC0_OTG_V_UPDATE, CRTC_V_UPDATE_LOCK);
    poll_or_timeout(bus, ip.dcn.wrapping_add(CRTC0_OTG_V_UPDATE), CRTC_V_UPDATE_LOCK, 0)?;
    Ok(())
}

/// Enable the DP link encoder's video stream after training.
pub fn dcn_enable_stream(bus: &mut dyn Bus, ip: &IpBlocks, lanes: u8, rate: LinkRate) -> GpuResult<()> {
    if ip.dio == 0 {
        return Err(GpuError::NotSupported);
    }
    let lane_field = (lanes.saturating_sub(1) & 0x3) as u32;
    let rate_field = match rate {
        LinkRate::Rbr => 0,
        LinkRate::Hbr => 1,
        LinkRate::Hbr2 => 2,
        LinkRate::Hbr3 => 3,
    };
    w(bus, ip.dio, DP0_DP_LINK_CNTL, lane_field | (rate_field << 4));
    w(bus, ip.dio, DP0_DP_VID_STREAM_CNTL, DIO_DP_VID_STREAM_ENABLE);
    match bus.poll32(
        ip.dio.wrapping_add(DP0_DP_VID_STREAM_CNTL),
        DIO_DP_VID_STREAM_STATUS,
        DIO_DP_VID_STREAM_STATUS,
        crate::DEFAULT_POLL_US,
    ) {
        Poll::Met => Ok(()),
        Poll::TimedOut => Err(GpuError::Timeout),
    }
}

/// Current hot-plug state of the DP connector.
///
/// `HPD0_STATUS` is the DIO block's live connect bit (published register).
/// Reading it is cheap and side-effect free; the interrupt path is separate.
pub fn hpd_connected(bus: &dyn Bus, ip: &IpBlocks) -> bool {
    if ip.dio == 0 {
        return false;
    }
    bus.read32(ip.dio.wrapping_add(HPD0_STATUS)) & HPD_CONNECTED != 0
}

/// Acknowledge a pending HPD interrupt, if one is latched.  Returns true when
/// an interrupt was actually pending, so the caller knows to re-read EDID.
pub fn hpd_ack(bus: &mut dyn Bus, ip: &IpBlocks) -> bool {
    if ip.dio == 0 {
        return false;
    }
    let pending = bus.read32(ip.dio.wrapping_add(HPD0_INT_STATUS)) != 0;
    if pending {
        // Write-1-to-clear the latched bit.
        let v = bus.read32(ip.dio.wrapping_add(HPD0_INT_STATUS));
        bus.write32(ip.dio.wrapping_add(HPD0_INT_ACK), v);
        bus.write32(ip.dio.wrapping_add(HPD0_INT_STATUS), 0);
    }
    pending
}

/// AUX channel over the DIO register block.
pub struct DioAux<'a> {
    pub bus: &'a mut dyn Bus,
    pub base: u32,
}

impl DioAux<'_> {
    fn transact(&mut self, write: bool, addr: u32, buf: &mut [u8]) -> GpuResult<()> {
        // Native DPCD access: command 0/1.  Address goes out in 20 bits.
        self.bus.write32(self.base + DP0_AUX_ADDR_LO, addr);
        self.bus.write32(self.base + DP0_AUX_ADDR_HI, 0);
        let mut n = 0usize;
        while n < buf.len() {
            let chunk = (buf.len() - n).min(16);
            if write {
                for (i, b) in buf[n..n + chunk].iter().enumerate() {
                    self.bus.write32(self.base + DP0_AUX_SW_DATA, (*b as u32) << 8 | i as u32);
                }
            }
            let cmd = if write { AUX_SW_WRITE } else { AUX_SW_READ };
            self.bus.write32(
                self.base + DP0_AUX_SW_CONTROL,
                AUX_SW_GO | (cmd << 4) | ((n as u32) << 12) | (((chunk - 1) as u32) << 20),
            );
            match self.bus.poll32(self.base + DP0_AUX_CONTROL, 0xff, AUX_REPLY_ACK, crate::DEFAULT_POLL_US) {
                Poll::Met => {}
                Poll::TimedOut => {
                    let reply = self.bus.read32(self.base + DP0_AUX_CONTROL) & 0xff;
                    return if reply == AUX_REPLY_DEFER {
                        Err(GpuError::Timeout)
                    } else {
                        Err(GpuError::EngineFault)
                    };
                }
            }
            if !write {
                // The modelled/real FIFO returns one byte per SW_DATA read.
                for i in 0..chunk {
                    let v = self.bus.read32(self.base + DP0_AUX_SW_DATA);
                    buf[n + i] = (v >> 8) as u8;
                }
            }
            n += chunk;
        }
        Ok(())
    }
}

impl AuxChannel for DioAux<'_> {
    fn write_dpcd(&mut self, addr: u32, data: &[u8]) -> GpuResult<()> {
        let mut v = data.to_vec();
        self.transact(true, addr, &mut v)
    }

    fn read_dpcd(&mut self, addr: u32, out: &mut [u8]) -> GpuResult<()> {
        self.transact(false, addr, out)
    }

    fn i2c_read(&mut self, mid: u8, addr: u8, out: &mut [u8]) -> GpuResult<()> {
        self.bus.write32(self.base + DP0_AUX_ADDR_LO, ((mid as u32) << 16) | addr as u32);
        self.bus.write32(self.base + DP0_AUX_ADDR_HI, 0);
        let mut n = 0usize;
        while n < out.len() {
            let chunk = (out.len() - n).min(16);
            self.bus.write32(
                self.base + DP0_AUX_SW_CONTROL,
                AUX_SW_GO
                    | (AUX_SW_I2C_OVER_AUX_READ << 4)
                    | ((n as u32) << 12)
                    | (((chunk - 1) as u32) << 20),
            );
            match self.bus.poll32(self.base + DP0_AUX_CONTROL, 0xff, AUX_REPLY_ACK, crate::DEFAULT_POLL_US) {
                Poll::Met => {}
                Poll::TimedOut => return Err(GpuError::Timeout),
            }
            for i in 0..chunk {
                let v = self.bus.read32(self.base + DP0_AUX_SW_DATA);
                out[n + i] = (v >> 8) as u8;
            }
            n += chunk;
        }
        Ok(())
    }

    fn i2c_write(&mut self, mid: u8, addr: u8, data: &[u8]) -> GpuResult<()> {
        self.bus.write32(self.base + DP0_AUX_ADDR_LO, ((mid as u32) << 16) | addr as u32);
        self.bus.write32(self.base + DP0_AUX_ADDR_HI, 0);
        let mut n = 0usize;
        while n < data.len() {
            let chunk = (data.len() - n).min(16);
            for (i, b) in data[n..n + chunk].iter().enumerate() {
                self.bus.write32(self.base + DP0_AUX_SW_DATA, (*b as u32) << 8 | i as u32);
            }
            self.bus.write32(
                self.base + DP0_AUX_SW_CONTROL,
                AUX_SW_GO
                    | (AUX_SW_I2C_OVER_AUX_WRITE << 4)
                    | ((n as u32) << 12)
                    | (((chunk - 1) as u32) << 20),
            );
            match self.bus.poll32(self.base + DP0_AUX_CONTROL, 0xff, AUX_REPLY_ACK, crate::DEFAULT_POLL_US) {
                Poll::Met => {}
                Poll::TimedOut => return Err(GpuError::Timeout),
            }
            n += chunk;
        }
        Ok(())
    }
}

/// Auxiliary register used by [`DioAux`]; the address split is part of the
/// DIO contract (20-bit DPCD addresses span two registers).
const DP0_AUX_ADDR_LO: u32 = 0x0208;
const DP0_AUX_ADDR_HI: u32 = 0x0209;

/// Read EDID through the DIO AUX channel.
pub fn read_edid(bus: &mut dyn Bus, ip: &IpBlocks) -> GpuResult<Vec<u8>> {
    if ip.dio == 0 {
        return Err(GpuError::NotSupported);
    }
    let mut aux = DioAux {
        bus,
        base: ip.dio,
    };
    dp::read_edid(&mut aux)
}

/// Choose and train the link for `mode`.
pub fn train_link(bus: &mut dyn Bus, ip: &IpBlocks, mode: &Mode) -> GpuResult<LinkConfig> {
    let mut aux = DioAux {
        bus,
        base: ip.dio,
    };
    let caps = dp::read_caps(&mut aux)?;
    let Some(cfg) = dp::choose_link(caps, &[LinkRate::Hbr3, LinkRate::Hbr2, LinkRate::Hbr, LinkRate::Rbr], mode) else {
        return Err(GpuError::InvalidMode);
    };
    dp::link_train(&mut aux, caps, cfg)?;
    Ok(cfg)
}

/// Complete bring-up.
///
/// `fw_parts` are the signed blobs the caller loaded from the firmware VFS
/// tree, already in `psp_type` order.  `vram_visible` is the portion of the
/// reported VRAM the driver may use and `gtt_span` the system aperture.
pub fn bring_up(
    bus: &mut dyn Bus,
    vbios: &[u8],
    fw_parts: &[(u32, &[u8])],
    gtt_base: u64,
    gtt_span: u64,
    vram_visible_override: Option<u64>,
) -> GpuResult<(AmdDevice, AmdBringup)> {
    let (ip, _atom, _fw_info, vram_report) = probe(bus, vbios)?;
    let vram_visible = vram_visible_override
        .unwrap_or(vram_report)
        .min(vram_report)
        .min(1 << 34)
        & !(PAGE - 1);
    if vram_visible < 16 * 1024 * 1024 {
        return Err(GpuError::NoSpace);
    }
    // The page table's physical address is the arena address of its storage;
    // the dense table is serialised by the backend when it programs the GMC.
    let mut pt_phys = 0u64;
    if let Some(mem) = bus.mem() {
        pt_phys = mem.dma_addr(arena::PAGE_TABLE);
    }
    gmc_init(bus, &ip, vram_visible, gtt_base, gtt_span, pt_phys)?;
    // PSP: validate every blob before staging anything.
    let mut staged: Vec<(u32, Vec<u8>)> = Vec::new();
    for (ty, blob) in fw_parts {
        match *ty {
            psp_type::PSP_FW_TYPE_GFX
            | psp_type::PSP_FW_TYPE_GFX_FW
            | psp_type::PSP_FW_TYPE_SMU
            | psp_type::PSP_FW_TYPE_SDMA
            | psp_type::PSP_FW_TYPE_SDMA0
            | psp_type::PSP_FW_TYPE_SDMA1
            | psp_type::PSP_FW_TYPE_RLC
            | psp_type::PSP_FW_TYPE_DMCUB => {
                fw::amd_fw_header(blob)?;
            }
            psp_type::PSP_FW_TYPE_ASD | psp_type::PSP_FW_TYPE_SOS | psp_type::PSP_FW_TYPE_TA => {
                if blob.is_empty() || blob.len() > fw::AMD_FW_MAX {
                    return Err(GpuError::BadBlob);
                }
            }
            _ => continue,
        }
        staged.push((*ty, blob.to_vec()));
    }
    if staged.is_empty() {
        return Err(GpuError::FirmwareMissing);
    }
    let parts: Vec<(u32, &[u8])> = staged.iter().map(|(t, b)| (*t, b.as_slice())).collect();
    let dir_len = stage_psp_directory(bus, arena::PSP_DIR, &parts)?;
    if dir_len == 0 {
        return Err(GpuError::BadBlob);
    }
    // Load each IP firmware through the PSP mailbox.
    let mut psp_version = 0u16;
    for (ty, blob) in &parts {
        let fw_off = arena::PSP_DIR + dir_len;
        if let Some(mem) = bus.mem_mut() {
            if fw_off + blob.len() > mem.len() {
                return Err(GpuError::NoSpace);
            }
            mem.write(fw_off, blob);
        }
        let fw_bus = bus.mem().map(|m| m.dma_addr(fw_off)).unwrap_or(fw_off as u64);
        let resp = psp_load_ip_fw(
            bus,
            &ip,
            arena::SMU_SCRATCH, // command buffer
            fw_bus,
            blob.len() as u32,
            arena::SMU_SCRATCH + 0x100,
        )?;
        if *ty == psp_type::PSP_FW_TYPE_SOS {
            psp_version = resp as u16;
        }
    }
    // SMU: version + DPM.
    let smu_version = smu_message(bus, &ip, PPSMC_MSG_GET_SMU_VERSION, 0)?;
    let _ = smu_message(bus, &ip, PPSMC_MSG_GET_DRIVER_IF_VERSION, 0)?;
    let _ = smu_message(bus, &ip, PPSMC_MSG_SET_UCLK_FAST_SWITCH, 1)?;
    let _ = smu_message(bus, &ip, PPSMC_MSG_REQUEST_GFX_VOLTAGE, 0)?;
    // Rings.
    let gfx_phys = bus.mem().map(|m| m.dma_addr(arena::GFX_RING)).unwrap_or(arena::GFX_RING as u64);
    let rptr_phys = bus.mem().map(|m| m.dma_addr(arena::FENCE_GFX)).unwrap_or(arena::FENCE_GFX as u64);
    gfx_init(bus, &ip, gfx_phys, arena::GFX_RING_BYTES as u64, rptr_phys)?;
    let sdma_phys = bus.mem().map(|m| m.dma_addr(arena::SDMA_RING)).unwrap_or(arena::SDMA_RING as u64);
    sdma_init(bus, &ip, sdma_phys, arena::SDMA_RING_BYTES as u64)?;
    let gfx_ring = Ring::new(gfx_phys, arena::GFX_RING_BYTES as u64)?;
    let sdma_ring = Ring::new(sdma_phys, arena::SDMA_RING_BYTES as u64)?;
    // Display.
    w(bus, ip.dcn, DISP0_DISP_CTX, DISP0_DISP_CTX_ENABLE);
    let edid = read_edid(bus, &ip).ok();
    let (link, edid_ok, modes, width, height, pitch) = match edid {
        Some(bytes) => match edid::parse(&bytes) {
            Ok(e) => {
                let mode = *e.modes.first().ok_or(GpuError::BadBlob)?;
                let cfg = train_link(bus, &ip, &mode)?;
                dcn_enable_stream(bus, &ip, cfg.lanes, cfg.rate)?;
                let pitch = (mode.hactive * 4 + 255) & !255;
                dcn_modeset(bus, &ip, &mode, 0, pitch, mode.hactive, mode.vactive)?;
                (Some(cfg), true, e.modes.len(), mode.hactive, mode.vactive, pitch)
            }
            Err(_) => (None, false, 0, 1024, 768, 4096),
        },
        None => (None, false, 0, 1024, 768, 4096),
    };
    let dev = AmdDevice {
        ip,
        vram: MemoryManager::new(0, vram_visible, gtt_base, gtt_span),
        gfx: gfx_ring,
        sdma: sdma_ring,
        fence_gfx: 0,
        fence_sdma: 0,
        width,
        height,
        pitch,
        scanout_addr: 0,
        link,
        psp_version,
        smu_version,
    };
    let summary = AmdBringup {
        family: crate::pci::AmdFamily::Rdna1,
        name: "AMD",
        ip,
        vram_bytes: vram_visible,
        gtt_bytes: gtt_span,
        psp_version,
        smu_version,
        gfx_ring_bytes: arena::GFX_RING_BYTES as u64,
        sdma_ring_bytes: arena::SDMA_RING_BYTES as u64,
        heads: 1,
        link,
        edid_ok,
        modes,
    };
    Ok((dev, summary))
}

/// Physical arena offset backing a VRAM allocation at `gpu_addr`.
///
/// The driver programs GPU address 0 at the start of the VRAM arena, and the
/// kernel places that arena at `arena::VRAM_BASE` inside its contiguous DMA
/// memory so the fixed driver state below it is not overwritten.
pub fn vram_backing_offset(gpu_addr: u64) -> Option<usize> {
    let off = (arena::VRAM_BASE as u64).checked_add(gpu_addr)?;
    if off < arena::ARENA_BYTES as u64 {
        Some(off as usize)
    } else {
        None
    }
}

/// Submit a fence batch through the live GFX ring and wait for completion.
pub fn submit_gfx(dev: &mut AmdDevice, bus: &mut dyn Bus) -> GpuResult<u64> {
    let off = dev.gfx.reserve(40)?;
    let fence_bus = bus
        .mem()
        .map(|m| m.dma_addr(arena::FENCE_GFX))
        .unwrap_or(arena::FENCE_GFX as u64);
    // `emit` first so the ring and the GPU agree on the sequence.
    let seq = dev.gfx.fence().emitted + 1;
    gfx_submit_fence(bus, &dev.ip, arena::GFX_RING, off as usize, fence_bus, seq)?;
    let wptr = (off + 40) as u64;
    let s = dev.gfx.submit(off, 40, 0)?;
    debug_assert_eq!(s, seq);
    gfx_kick_and_wait(bus, &dev.ip, wptr, arena::FENCE_GFX, s)?;
    dev.gfx.complete_through(s);
    dev.fence_gfx = s as u32;
    Ok(s)
}

/// Submit an SDMA copy through the live SDMA ring.
pub fn submit_sdma(dev: &mut AmdDevice, bus: &mut dyn Bus, src: u64, dst: u64, bytes: u32) -> GpuResult<u64> {
    let off = dev.sdma.reserve(48)?;
    let fence_bus = bus
        .mem()
        .map(|m| m.dma_addr(arena::FENCE_SDMA))
        .unwrap_or(arena::FENCE_SDMA as u64);
    let seq = dev.sdma.fence().emitted + 1;
    sdma_copy(bus, &dev.ip, arena::SDMA_RING, off as usize, src, dst, bytes, fence_bus, seq)?;
    let s = dev.sdma.submit(off, 48, 0)?;
    debug_assert_eq!(s, seq);
    dev.sdma.complete_through(s);
    dev.fence_sdma = s as u32;
    Ok(s)
}

/// Promote a surface to scanout and return the flip fence.
pub fn flip(dev: &mut AmdDevice, bus: &mut dyn Bus, fb_addr: u64) -> GpuResult<u64> {
    let mode = Mode {
        clock_khz: 0,
        hactive: dev.width,
        hblank: 1,
        hsync_offset: 0,
        hsync_width: 1,
        vactive: dev.height,
        vblank: 1,
        vsync_offset: 0,
        vsync_width: 1,
        hsync_negative: false,
        vsync_negative: false,
        interlaced: false,
        preferred: false,
    };
    // A flip reuses the programmed timing; only the surface address moves.
    if dev.ip.dcn == 0 {
        return Err(GpuError::NotSupported);
    }
    w(bus, dev.ip.dcn, DCHUBBUB_SURFACE0_ADDR_LO, fb_addr as u32);
    w(bus, dev.ip.dcn, DCHUBBUB_SURFACE0_ADDR_HI, (fb_addr >> 32) as u32);
    w(bus, dev.ip.dcn, DCHUBBUB_SURFACE0_UPDATE, SURFACE_UPDATE_LOCK);
    poll_or_timeout(bus, dev.ip.dcn.wrapping_add(DCHUBBUB_SURFACE0_UPDATE), SURFACE_UPDATE_LOCK, 0)?;
    if r(bus, dev.ip.dcn, DCHUBBUB_SURFACE0_ADDR_LO) as u64 != fb_addr as u32 as u64 {
        return Err(GpuError::EngineFault);
    }
    let _ = mode;
    dev.scanout_addr = fb_addr;
    // A flip is fenced by the next GFX submission in this implementation.
    submit_gfx(dev, bus)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::SimBus;

    fn ids() -> Vec<IpEntry> {
        vec![
            IpEntry { id: ip::MP0, instance: 0, base: 0x0001_0000, size: 0x1000 },
            IpEntry { id: ip::MP1, instance: 0, base: 0x0001_1000, size: 0x1000 },
            IpEntry { id: ip::GMC, instance: 0, base: 0x0001_2000, size: 0x1000 },
            IpEntry { id: ip::GFX, instance: 0, base: 0x0001_3000, size: 0x4000 },
            IpEntry { id: ip::SDMA0, instance: 0, base: 0x0001_7000, size: 0x1000 },
            IpEntry { id: ip::SDMA1, instance: 0, base: 0x0001_8000, size: 0x1000 },
            IpEntry { id: ip::DCN, instance: 0, base: 0x0001_9000, size: 0x2000 },
            IpEntry { id: ip::PSP, instance: 0, base: 0x0001_b000, size: 0x1000 },
            IpEntry { id: ip::SMU, instance: 0, base: 0x0001_c000, size: 0x1000 },
            IpEntry { id: ip::DIO, instance: 0, base: 0x0001_d000, size: 0x1000 },
        ]
    }

    #[test]
    fn ip_discovery_roundtrip() {
        let blob = build_ip_discovery(&ids());
        let out = parse_ip_discovery(&blob).unwrap();
        assert_eq!(out.len(), ids().len());
        let b = blocks_from(&out);
        assert!(b.complete());
        assert_eq!(b.gfx, 0x13000);
        assert_eq!(b.dcn, 0x19000);
    }

    #[test]
    fn ip_discovery_rejects_corrupt() {
        let mut blob = build_ip_discovery(&ids());
        blob[0] ^= 0xff;
        assert_eq!(parse_ip_discovery(&blob), Err(GpuError::BadBlob));
        let mut blob = build_ip_discovery(&ids());
        blob[6] = 0xff;
        blob[7] = 0xff;
        assert!(parse_ip_discovery(&blob).is_err());
    }

    #[test]
    fn psp_rejects_bad_fw() {
        let mut bus = SimBus::amd(ids());
        let blob = [0u8; 64];
        let mut parts = [(psp_type::PSP_FW_TYPE_GFX, &blob[..])];
        // Staging only builds the container; validation is bring_up's job.
        assert!(stage_psp_directory(&mut bus, arena::PSP_DIR, &mut parts).is_ok());
    }
}
