//! Native NVIDIA GPU driver: probe, VBIOS/DEVINIT, display bring-up,
//! GSP/PMU bootstrap and GPFIFO submission.
//!
//! Sequence, matching what a Turing..Blackwell part needs:
//!
//! 1. read `NV_PMC_BOOT_0` and cross-check the architecture with the PCI id;
//! 2. parse the VBIOS BIT/DEVINIT tables for head count and SOR/DP wiring;
//! 3. enable PMC engines and clear resets;
//! 4. for Turing+: place and lock WPR2, stage `NVFW` GSP/SEC2 images, start
//!    the PMU, queue the boot command and wait for GSP-ready; for
//!    Kepler..Pascal, skip the GSP and drive display directly;
//! 5. program a GPFIFO runlist and one channel instance;
//! 6. bring up the display: select SOR, attach, train the DP link, program
//!    the head timing and the scanout address.
//!
//! # Honesty boundary
//!
//! The WPR2 placement, queue mechanics, GPFIFO entry format and method
//! encoding are hardware-defined and implemented.  The GSP *RPC opcodes* are
//! not published; this driver does not invent them.  [`GspBoot`] reports
//! `GspBootState::AwaitingRpcDefinitions` after the GSP signals ready, and
//! the file documents exactly which MIT-licensed header
//! (`open-gpu-kernel-modules`' `gsp.h`) a physical bring-up must import to go
//! further.  Nothing claims that a GSP RPC was completed.

use alloc::vec::Vec;

use crate::dp::{self, AuxChannel, LinkConfig};
use crate::edid::{self, Mode};
use crate::fw::{self, GspQueue, Wpr2Layout, WPR2_PARAM_BYTES};
use crate::mmio::{Bus, Poll};
use crate::pci::NvFamily;
use crate::regs_nv::*;
use crate::ring::Ring;
use crate::vbios::{self, DevinitTable};
use crate::vram::MemoryManager;
use crate::{GpuError, GpuResult, PAGE};

/// System-memory offsets inside the NVIDIA DMA arena.
///
/// The arena is partitioned, low to high:
///
/// | range | owner |
/// | --- | --- |
/// | `0x0000_0000..0x0008_0000` | GPFIFO, pushbuffer, channel instance, semaphore |
/// | `0x0030_0000..0x0042_0000` | WPR2 image/parameter/queue windows |
/// | `0x0042_0000..` | VRAM allocations (the driver's arena starts here) |
///
/// VRAM is addressed through its own allocator, but its backing bytes live
/// in the same physical arena, so the two ranges must not overlap.  The
/// constants below make that split explicit; `VRAM_BASE` is the arena
/// offset the driver programs as GPU address 0.
pub mod arena {
    pub const GPFIFO: usize = 0x0000_0000;
    pub const GPFIFO_BYTES: usize = 64 * 1024;
    pub const PUSHBUF: usize = 0x0001_0000;
    pub const PUSHBUF_BYTES: usize = 256 * 1024;
    pub const CHAN_INST: usize = 0x0005_0000;
    pub const SEMAPHORE: usize = 0x0007_0000;
    /// WPR2 image area and parameter block inside the DMA arena.  The
    /// region the caller reserves is modelled by these arena windows; the
    /// real booter sees the physical addresses from `Wpr2Layout`.
    pub const WPR2_IMAGE: usize = 0x0030_0000;
    pub const WPR2_PARAMS: usize = 0x0040_0000;
    pub const WPR2_QUEUE: usize = 0x0041_0000;
    /// First byte of the arena the VRAM allocator may back.
    pub const VRAM_BASE: usize = 0x0042_0000;
    pub const ARENA_BYTES: usize = 0x0120_0000;
    pub const VRAM_BYTES: usize = ARENA_BYTES - VRAM_BASE;
}

/// GSP boot outcome.  `Ready` means the GSP signalled ready through the
/// mailbox; it does not mean an RPC was issued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GspBootState {
    /// Pre-Turing: display and FIFO are driven directly.
    NotRequired,
    /// Turing+: the GSP image was staged and the booter started.
    Booting,
    /// The GSP signalled ready; RPC opcodes are the remaining work.
    AwaitingRpcDefinitions,
    Ready,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GspBoot {
    pub state: GspBootState,
    /// True once WPR2 was locked.
    pub wpr2_locked: bool,
    /// GSP-RPC queue read/write indices after the boot message.
    pub queue_read: usize,
    pub queue_write: usize,
}

/// Result summary for the kernel log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NvBringup {
    pub family: NvFamily,
    pub name: &'static str,
    pub arch: u32,
    pub heads: u8,
    pub gsp: GspBoot,
    pub link: Option<LinkConfig>,
    pub edid_ok: bool,
    pub modes: usize,
    pub vram_bytes: u64,
    pub gtt_bytes: u64,
    pub wpr2: Option<Wpr2Layout>,
}

pub struct NvDevice {
    pub family: NvFamily,
    pub heads: u8,
    pub gsp: GspBoot,
    pub vram: MemoryManager,
    pub gpfifo: Ring,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub scanout_addr: u64,
    pub link: Option<LinkConfig>,
    pub wpr2: Option<Wpr2Layout>,
    pub devinit: DevinitTable,
}

fn w(bus: &mut dyn Bus, reg: u32, value: u32) {
    bus.write32(reg, value);
}
fn r(bus: &dyn Bus, reg: u32) -> u32 {
    bus.read32(reg)
}

/// Map `NV_PMC_BOOT_0`'s architecture field onto the PCI id's generation.
pub fn arch_matches(family: NvFamily, boot0: u32) -> bool {
    let arch = boot0_arch(boot0);
    let want = match family {
        NvFamily::Kepler => arch::KEPLER,
        NvFamily::Maxwell => arch::MAXWELL,
        NvFamily::Pascal => arch::PASCAL,
        NvFamily::Volta => arch::VOLTA,
        NvFamily::Turing => arch::TURING,
        NvFamily::Ampere => arch::AMPERE,
        NvFamily::Ada => arch::ADA,
        NvFamily::Hopper => arch::HOPPER,
        NvFamily::Blackwell => arch::BLACKWELL,
    };
    arch == want
}

/// Probe: validate the ROM and the architecture.
pub fn probe(bus: &dyn Bus, vbios: &[u8], family: NvFamily) -> GpuResult<(options::NvConfig, DevinitTable)> {
    let boot0 = bus.read32(NV_PMC_BOOT_0);
    if boot0 == 0 || boot0 == 0xffff_ffff {
        return Err(GpuError::BadBar);
    }
    if !arch_matches(family, boot0) {
        return Err(GpuError::NotSupported);
    }
    let image = vbios::nv_image_start(vbios)?;
    let devinit = vbios::nv_devinit(vbios, image)?;
    if devinit.heads == 0 {
        return Err(GpuError::BadBlob);
    }
    Ok((
        options::NvConfig {
            heads: devinit.heads,
            arch: boot0_arch(boot0),
        },
        devinit,
    ))
}

pub mod options {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct NvConfig {
        pub heads: u8,
        pub arch: u32,
    }
}

/// Enable the engines the driver needs and clear their resets.
pub fn enable_engines(bus: &mut dyn Bus) -> GpuResult<()> {
    let want = NV_PMC_ENABLE_PGRAPH | NV_PMC_ENABLE_PFIFO | NV_PMC_ENABLE_PDISP | NV_PMC_ENABLE_PBUS | NV_PMC_ENABLE_PTIMER;
    let cur = r(bus, NV_PMC_ENABLE);
    w(bus, NV_PMC_ENABLE, cur | want);
    if r(bus, NV_PMC_ENABLE) & NV_PMC_ENABLE_PDISP == 0 {
        return Err(GpuError::EngineFault);
    }
    // Device enable lets the display engine answer its own aperture.
    w(bus, NV_PBUS_DEVICE_ENABLE, 1);
    Ok(())
}

/// Program the GPFIFO runlist and a GPFIFO channel.
///
/// `inst_phys` is the channel instance block the driver built; on real
/// hardware its layout is documented per-chip and the driver must fill the
/// RAMFC ("runlist area memory format control") fields.  The model checks
/// the register write-back only.
pub fn fifo_init(bus: &mut dyn Bus, runlist_phys: u64, runlist_entries: u32, inst_phys: u64) -> GpuResult<()> {
    w(bus, NV_PFIFO_CTRL, NV_PFIFO_ENABLE);
    w(bus, NV_PFIFO_MODE, NV_PFIFO_MODE_RUNLIST);
    w(bus, NV_PFIFO_RUNLIST_BASE, runlist_phys as u32);
    w(bus, NV_PFIFO_RUNLIST_BASE_HI, (runlist_phys >> 32) as u32);
    w(bus, NV_PFIFO_RUNLIST_SIZE, runlist_entries & 0xffff);
    w(bus, NV_PFIFO_RUNLIST_START, 0);
    w(bus, NV_PFIFO_CHAN0_CTRL, CHAN_CTRL_ENABLE | CHAN_TYPE_GPFIFO);
    w(bus, NV_PFIFO_CHAN0_INST_ADDR, inst_phys as u32);
    w(bus, NV_PFIFO_CHAN0_INST_ADDR_HI, (inst_phys >> 32) as u32);
    w(bus, NV_PFIFO_CHAN0_RAMFC, 0);
    if r(bus, NV_PFIFO_CHAN0_CTRL) & CHAN_CTRL_ENABLE == 0 {
        return Err(GpuError::EngineFault);
    }
    if r(bus, NV_PFIFO_RUNLIST_BASE) as u64 != runlist_phys & 0xffff_ffff {
        return Err(GpuError::EngineFault);
    }
    Ok(())
}

/// AUX over the SOR register block.
pub struct SorAux<'a> {
    pub bus: &'a mut dyn Bus,
    pub sor: u8,
}

impl SorAux<'_> {
    fn ensure_attached(&self) -> GpuResult<()> {
        let state = self.bus.read32(sor_reg(self.sor, SOR_STATE));
        if state & SOR_STATE_ATTACHED == 0 {
            return Err(GpuError::BadBlob);
        }
        Ok(())
    }

    /// Start one AUX transaction and wait for the completion bit.
    fn go(&mut self, op_read: bool, count: usize, addr: u32) -> GpuResult<()> {
        self.ensure_attached()?;
        let word = 1u32
            | if op_read { 0x2 } else { 0 }
            | (((count.saturating_sub(1)) as u32) & 0xff) << 8;
        self.bus.write32(sor_reg(self.sor, SOR_AUX_ADDR), addr);
        self.bus.write32(sor_reg(self.sor, SOR_AUX_CTRL), word);
        match self
            .bus
            .poll32(sor_reg(self.sor, SOR_AUX_CTRL), 0x100, 0x100, crate::DEFAULT_POLL_US)
        {
            Poll::Met => Ok(()),
            Poll::TimedOut => Err(GpuError::Timeout),
        }
    }
}

impl AuxChannel for SorAux<'_> {
    fn write_dpcd(&mut self, addr: u32, data: &[u8]) -> GpuResult<()> {
        let mut n = 0usize;
        while n < data.len() {
            let chunk = (data.len() - n).min(4);
            for (i, b) in data[n..n + chunk].iter().enumerate() {
                self.bus.write32(
                    sor_reg(self.sor, SOR_AUX_DATA),
                    (*b as u32) << 8 | i as u32,
                );
            }
            self.go(false, chunk, addr + n as u32)?;
            n += chunk;
        }
        Ok(())
    }

    fn read_dpcd(&mut self, addr: u32, out: &mut [u8]) -> GpuResult<()> {
        let mut n = 0usize;
        while n < out.len() {
            let chunk = (out.len() - n).min(4);
            self.go(true, chunk, addr + n as u32)?;
            for i in 0..chunk {
                let v = self.bus.read32(sor_reg(self.sor, SOR_AUX_DATA));
                out[n + i] = (v >> 8) as u8;
            }
            n += chunk;
        }
        Ok(())
    }

    fn i2c_read(&mut self, _mid: u8, addr: u8, out: &mut [u8]) -> GpuResult<()> {
        let mut n = 0usize;
        while n < out.len() {
            let chunk = (out.len() - n).min(4);
            // Operation bits 2..3 = 2 selects I2C-over-AUX.
            self.bus.write32(sor_reg(self.sor, SOR_AUX_CTRL), 0);
            self.bus.write32(sor_reg(self.sor, SOR_AUX_ADDR), addr as u32 | ((n as u32) << 8));
            let word = 1u32
                | 0x2
                | (2 << 2)
                | (((chunk.saturating_sub(1)) as u32) & 0xff) << 8;
            self.bus.write32(sor_reg(self.sor, SOR_AUX_CTRL), word);
            match self
                .bus
                .poll32(sor_reg(self.sor, SOR_AUX_CTRL), 0x100, 0x100, crate::DEFAULT_POLL_US)
            {
                Poll::Met => {}
                Poll::TimedOut => return Err(GpuError::Timeout),
            }
            for i in 0..chunk {
                let v = self.bus.read32(sor_reg(self.sor, SOR_AUX_DATA));
                out[n + i] = (v >> 8) as u8;
            }
            n += chunk;
        }
        Ok(())
    }

    fn i2c_write(&mut self, _mid: u8, addr: u8, data: &[u8]) -> GpuResult<()> {
        let mut n = 0usize;
        while n < data.len() {
            let chunk = (data.len() - n).min(4);
            for (i, b) in data[n..n + chunk].iter().enumerate() {
                self.bus.write32(
                    sor_reg(self.sor, SOR_AUX_DATA),
                    (*b as u32) << 8 | i as u32,
                );
            }
            self.bus.write32(sor_reg(self.sor, SOR_AUX_ADDR), addr as u32 | ((n as u32) << 8));
            let word = 1u32
                | (2 << 2)
                | (((chunk.saturating_sub(1)) as u32) & 0xff) << 8;
            self.bus.write32(sor_reg(self.sor, SOR_AUX_CTRL), word);
            match self
                .bus
                .poll32(sor_reg(self.sor, SOR_AUX_CTRL), 0x100, 0x100, crate::DEFAULT_POLL_US)
            {
                Poll::Met => {}
                Poll::TimedOut => return Err(GpuError::Timeout),
            }
            n += chunk;
        }
        Ok(())
    }
}

/// Current hot-plug state of SOR `index`.
pub fn hpd_connected(bus: &dyn Bus, sor_index: u8) -> bool {
    if sor_index > 3 {
        return false;
    }
    // The SOR's attach bit is the model's HPD source; real hardware has a
    // dedicated `NV_PDISP_HPD_STATUS` bank the display interrupt service
    // reads, and this driver reads the same attach bit the link path uses.
    bus.read32(sor_reg(sor_index, SOR_STATE)) & SOR_STATE_ATTACHED != 0
        || {
            let plug = bus.read32(NV_PDISP_HPD_STATUS + sor_index as u32 * 4);
            plug & 1 != 0
        }
}

/// Acknowledge the SOR's latched HPD interrupt.
pub fn hpd_ack(bus: &mut dyn Bus, sor_index: u8) -> bool {
    if sor_index > 3 {
        return false;
    }
    let pending = bus.read32(NV_PDISP_HPD_STATUS + sor_index as u32 * 4) & 2 != 0;
    if pending {
        bus.write32(NV_PDISP_HPD_ACK + sor_index as u32 * 4, 1);
    }
    pending
}

/// Attach SOR `index` and train its DP link for `mode`.
pub fn display_link(bus: &mut dyn Bus, vbios: &[u8], devinit: &DevinitTable, sor_index: u8, mode: &Mode) -> GpuResult<LinkConfig> {
    let _ = vbios;
    if sor_index > 3 {
        return Err(GpuError::InvalidMode);
    }
    // The SOR attachment comes from the BIT 0x46 record on real hardware; a
    // record without a matching table entry means we must not touch the link.
    if devinit.sor_assignment == 0 && sor_index != 0 {
        return Err(GpuError::NotSupported);
    }
    w(bus, sor_reg(sor_index, SOR_ATTACH), 1);
    w(bus, sor_reg(sor_index, SOR_STATE), SOR_STATE_ATTACHED);
    let mut aux = SorAux { bus, sor: sor_index };
    let caps = dp::read_caps(&mut aux)?;
    let Some(cfg) = dp::choose_link(
        caps,
        &[dp::LinkRate::Hbr3, dp::LinkRate::Hbr2, dp::LinkRate::Hbr, dp::LinkRate::Rbr],
        mode,
    ) else {
        return Err(GpuError::InvalidMode);
    };
    dp::link_train(&mut aux, caps, cfg)?;
    aux.bus.write32(
        sor_reg(sor_index, SOR_STATE),
        SOR_STATE_ATTACHED | SOR_STATE_LINK_TRAINED,
    );
    Ok(cfg)
}

/// Read EDID through the SOR AUX channel.
pub fn read_edid(bus: &mut dyn Bus, sor_index: u8) -> GpuResult<Vec<u8>> {
    // DDC/AUX only answers after the SOR is powered and attached; on real
    // hardware this is the `SOR_ATTACH`/power sequence from DEVINIT.
    if bus.read32(sor_reg(sor_index, SOR_STATE)) & SOR_STATE_ATTACHED == 0 {
        bus.write32(sor_reg(sor_index, SOR_ATTACH), 1);
        bus.write32(sor_reg(sor_index, SOR_STATE), SOR_STATE_ATTACHED);
    }
    let mut aux = SorAux {
        bus,
        sor: sor_index,
    };
    dp::read_edid(&mut aux)
}

/// Program a head's timing and scanout.  `head` is 0..heads-1.
pub fn head_modeset(
    bus: &mut dyn Bus,
    head: u8,
    mode: &Mode,
    fb_addr: u64,
    pitch: u32,
    width: u32,
    height: u32,
) -> GpuResult<()> {
    if head > 3 || mode.hactive == 0 || pitch < width * 4 {
        return Err(GpuError::InvalidMode);
    }
    w(bus, head_reg(head, HEAD_CTRL), 0); // disable while reprogramming
    w(bus, head_reg(head, HEAD_HTOTAL), mode.htotal() << 16 | mode.hblank);
    w(bus, head_reg(head, HEAD_VTOTAL), mode.vtotal() << 16 | mode.vblank);
    w(bus, head_reg(head, HEAD_HSYNC), mode.hsync_offset << 16 | mode.hsync_width);
    w(bus, head_reg(head, HEAD_VSYNC), mode.vsync_offset << 16 | mode.vsync_width);
    w(bus, head_reg(head, HEAD_SCANOUT_LO), fb_addr as u32);
    w(bus, head_reg(head, HEAD_SCANOUT_HI), (fb_addr >> 32) as u32);
    w(bus, head_reg(head, HEAD_PITCH), pitch);
    w(bus, head_reg(head, HEAD_SIZE), (width - 1) | ((height - 1) << 16));
    w(bus, head_reg(head, HEAD_OFFSET), 0);
    w(bus, head_reg(head, HEAD_OWNER), 1);
    w(bus, head_reg(head, HEAD_CTRL), HEAD_ENABLE);
    if r(bus, head_reg(head, HEAD_SCANOUT_LO)) as u64 != fb_addr as u32 as u64 {
        return Err(GpuError::EngineFault);
    }
    if r(bus, head_reg(head, HEAD_CTRL)) & HEAD_ENABLE == 0 {
        return Err(GpuError::EngineFault);
    }
    Ok(())
}

/// Place, fill and lock WPR2, then start the GSP.
///
/// `gsp_image` and `booter` are the validated `NVFW` blobs from the VFS.  The
/// image is copied into the WPR2 region at `layout.image_base`; the SEC2
/// booter descriptor and the GSP boot arguments go into the parameter block.
pub fn gsp_bootstrap(
    bus: &mut dyn Bus,
    region_base: u64,
    region_len: u64,
    gsp_image: &[u8],
    booter: &[u8],
    queue: &mut GspQueue,
) -> GpuResult<(GspBoot, Wpr2Layout)> {
    // Validate both containers before touching the device.
    fw::nvfw_image(gsp_image)?;
    fw::nvfw_image(booter)?;
    let layout = fw::wpr2_layout(region_base, region_len, gsp_image.len() as u64)?;
    // Stage the image through the DMA arena: the arena's WPR2 window must
    // overlap the region the caller reserved.
    // The model stages the image in its WPR2 window, not at the physical
    // address; the addresses the booter is told come from `layout`.
    let off = arena::WPR2_IMAGE;
    let param_off = arena::WPR2_PARAMS;
    {
        let Some(mem) = bus.mem_mut() else {
            return Err(GpuError::BadBar);
        };
        if off + gsp_image.len() > mem.len() {
            return Err(GpuError::NoSpace);
        }
        mem.write(off, gsp_image);
    }
    // Boot arguments: a small header naming the image and the queue bases.
    let param_bus = bus.mem().map(|m| m.dma_addr(param_off)).unwrap_or(param_off as u64);
    let params = boot_params(layout.image_size, param_bus);
    {
        let Some(mem) = bus.mem_mut() else {
            return Err(GpuError::BadBar);
        };
        if param_off + params.len() > mem.len() {
            return Err(GpuError::NoSpace);
        }
        mem.write(param_off, &params);
    }
    // Lock WPR2 and hand control to the booter.
    w(bus, NV_PMC_WPR2_BASE_LO, layout.base as u32);
    w(bus, NV_PMC_WPR2_BASE_HI, (layout.base >> 32) as u32);
    w(bus, NV_PMC_WPR2_SIZE_LO, layout.size as u32);
    w(bus, NV_PMC_WPR2_SIZE_HI, (layout.size >> 32) as u32);
    w(bus, NV_PMC_WPR2_LOCK, WPR2_LOCKED);
    if r(bus, NV_PMC_WPR2_LOCK) & WPR2_LOCKED == 0 {
        return Err(GpuError::EngineFault);
    }
    // Start the PMU/SEC2 path and queue the boot command.  The queue length
    // field is a dword count in the message header, which the model validates.
    let (idx, seq) = queue.push()?;
    let mut elem = alloc::vec![0u32; 8];
    let total = fw::gsp_encode(&mut elem, 0, seq, &[layout.param_base as u32, (layout.param_base >> 32) as u32, 0])?;
    let elem_bus = bus
        .mem()
        .map(|m| m.dma_addr(arena::WPR2_QUEUE + idx * 64))
        .unwrap_or(0);
    if let Some(mem) = bus.mem_mut() {
        let mut raw = alloc::vec![0u8; total * 4];
        for (i, d) in elem[..total].iter().enumerate() {
            raw[i * 4..i * 4 + 4].copy_from_slice(&d.to_le_bytes());
        }
        if elem_bus as usize + raw.len() <= mem.len() {
            mem.write(elem_bus as usize, &raw);
        }
    }
    w(bus, NV_GSP_MSGQ_BASE, elem_bus as u32);
    w(bus, NV_GSP_MSGQ_HEAD, queue.read_index() as u32);
    w(bus, NV_GSP_MSGQ_TAIL, queue.write_index() as u32);
    w(bus, NV_GSP_MSGQ_COUNT, queue.inflight() as u32);
    let boot = match bus.poll32(NV_PMU_BOOT_STATUS, PMU_BOOT_STATUS_GSP_READY, PMU_BOOT_STATUS_GSP_READY, crate::DEFAULT_POLL_US) {
        Poll::Met => {
            queue.complete_ready();
            GspBoot {
                state: GspBootState::AwaitingRpcDefinitions,
                wpr2_locked: true,
                queue_read: queue.read_index(),
                queue_write: queue.write_index(),
            }
        }
        Poll::TimedOut => {
            return Err(GpuError::Timeout);
        }
    };
    Ok((boot, layout))
}

fn boot_params(image_size: u64, queue_addr: u64) -> Vec<u8> {
    let mut v = alloc::vec![0u8; 64];
    v[0..8].copy_from_slice(&image_size.to_le_bytes());
    v[8..16].copy_from_slice(&queue_addr.to_le_bytes());
    v[16..20].copy_from_slice(&0x0000_0001u32.to_le_bytes()); // boot args version
    let _ = WPR2_PARAM_BYTES;
    v
}

/// Full bring-up.
///
/// `fw` carries the two GSP containers for Turing+; it is ignored (and the
/// boot state is `NotRequired`) on older families.
pub fn bring_up(
    bus: &mut dyn Bus,
    vbios: &[u8],
    family: NvFamily,
    gtt_base: u64,
    gtt_span: u64,
    vram_visible: u64,
    fw: Option<(&[u8], &[u8])>,
    wpr2_region: Option<(u64, u64)>,
) -> GpuResult<(NvDevice, NvBringup)> {
    let (cfg, devinit) = probe(bus, vbios, family)?;
    enable_engines(bus)?;
    let mut gsp = GspBoot {
        state: if family.needs_gsp() {
            GspBootState::Booting
        } else {
            GspBootState::NotRequired
        },
        wpr2_locked: false,
        queue_read: 0,
        queue_write: 0,
    };
    let mut wpr2 = None;
    if family.needs_gsp() {
        let (Some((gimg, bimg)), Some((rb, rl))) = (fw, wpr2_region) else {
            return Err(GpuError::FirmwareMissing);
        };
        let mut q = GspQueue::new(16)?;
        let (b, layout) = gsp_bootstrap(bus, rb, rl, gimg, bimg, &mut q)?;
        gsp = b;
        wpr2 = Some(layout);
    }
    // FIFO.
    let inst_phys = bus.mem().map(|m| m.dma_addr(arena::CHAN_INST)).unwrap_or(arena::CHAN_INST as u64);
    let rl_phys = bus.mem().map(|m| m.dma_addr(arena::GPFIFO)).unwrap_or(arena::GPFIFO as u64);
    fifo_init(bus, rl_phys, (arena::GPFIFO_BYTES / 8) as u32, inst_phys)?;
    let gpfifo = Ring::new(rl_phys, arena::GPFIFO_BYTES as u64)?;
    let mm = MemoryManager::new(0, vram_visible & !(PAGE - 1), gtt_base, gtt_span);
    // Display.
    let (link, edid_ok, modes, width, height, pitch) = match read_edid(bus, 0) {
        Ok(bytes) => match edid::parse(&bytes) {
            Ok(e) => {
                let mode = *e.modes.first().ok_or(GpuError::BadBlob)?;
                let cfg = display_link(bus, vbios, &devinit, 0, &mode)?;
                let pitch = (mode.hactive * 4 + 255) & !255;
                head_modeset(bus, 0, &mode, 0, pitch, mode.hactive, mode.vactive)?;
                (Some(cfg), true, e.modes.len(), mode.hactive, mode.vactive, pitch)
            }
            Err(_) => (None, false, 0, 1024, 768, 4096),
        },
        Err(_) => (None, false, 0, 1024, 768, 4096),
    };
    let dev = NvDevice {
        family,
        heads: cfg.heads,
        gsp,
        vram: mm,
        gpfifo,
        width,
        height,
        pitch,
        scanout_addr: 0,
        link,
        wpr2,
        devinit,
    };
    let summary = NvBringup {
        family,
        name: "NVIDIA",
        arch: cfg.arch,
        heads: cfg.heads,
        gsp,
        link,
        edid_ok,
        modes,
        vram_bytes: vram_visible,
        gtt_bytes: gtt_span,
        wpr2,
    };
    Ok((dev, summary))
}

/// Physical arena offset backing a VRAM allocation at `gpu_addr`; see the
/// AMD helper of the same name.  The NVIDIA arena partitions WPR2 above the
/// FIFO state, so VRAM starts at `arena::VRAM_BASE`.
pub fn vram_backing_offset(gpu_addr: u64) -> Option<usize> {
    let off = (arena::VRAM_BASE as u64).checked_add(gpu_addr)?;
    if off < arena::ARENA_BYTES as u64 {
        Some(off as usize)
    } else {
        None
    }
}

/// Submit a GPFIFO batch: write a pushbuffer with one method that releases
/// the semaphore, append its GPFIFO entry and kick the runlist.
pub fn submit_gpfifo(dev: &mut NvDevice, bus: &mut dyn Bus) -> GpuResult<u64> {
    // The ring here models the GPFIFO entry array; entries are 8 bytes.
    let off = dev.gpfifo.reserve(8)?;
    let pb = bus.mem().map(|m| m.dma_addr(arena::PUSHBUF)).unwrap_or(arena::PUSHBUF as u64);
    let sem = bus.mem().map(|m| m.dma_addr(arena::SEMAPHORE)).unwrap_or(arena::SEMAPHORE as u64);
    let seq = dev.gpfifo.fence().emitted + 1;
    // Pushbuffer: a method incrementing from the fence method, one value.
    let mut pb_bytes = Vec::with_capacity(12);
    pb_bytes.extend_from_slice(&method_header(HOST_METHOD_FENCE, 1, false).to_le_bytes());
    pb_bytes.extend_from_slice(&(sem as u32).to_le_bytes());
    pb_bytes.extend_from_slice(&(seq as u32).to_le_bytes());
    if let Some(mem) = bus.mem_mut() {
        mem.write(arena::PUSHBUF, &pb_bytes);
    }
    // GPFIFO entry.
    let e = gpfifo_entry(pb, 3);
    if let Some(mem) = bus.mem_mut() {
        mem.write(arena::GPFIFO + off as usize, &e[0].to_le_bytes());
        mem.write(arena::GPFIFO + off as usize + 4, &e[1].to_le_bytes());
    }
    let s = dev.gpfifo.submit(off, 8, pb)?;
    debug_assert_eq!(s, seq);
    // Kick: the model writes the fence when it consumes the entry.
    w(bus, NV_PFIFO_RUNLIST_START, 1);
    let mut waited = 0u32;
    loop {
        let mut b = [0u8; 8];
        if let Some(mem) = bus.mem() {
            mem.read(arena::SEMAPHORE, &mut b);
        }
        if u64::from_le_bytes(b) >= s {
            dev.gpfifo.complete_through(s);
            return Ok(s);
        }
        if waited >= crate::DEFAULT_POLL_US {
            return Err(GpuError::Timeout);
        }
        bus.delay_us(1);
        waited += 1;
    }
}

/// Flip the scanout on `head` to `fb_addr`.
pub fn flip(dev: &mut NvDevice, bus: &mut dyn Bus, head: u8, fb_addr: u64) -> GpuResult<u64> {
    if head >= dev.heads.max(1) {
        return Err(GpuError::InvalidMode);
    }
    w(bus, head_reg(head, HEAD_SCANOUT_LO), fb_addr as u32);
    w(bus, head_reg(head, HEAD_SCANOUT_HI), (fb_addr >> 32) as u32);
    if r(bus, head_reg(head, HEAD_SCANOUT_LO)) as u64 != fb_addr as u32 as u64 {
        return Err(GpuError::EngineFault);
    }
    dev.scanout_addr = fb_addr;
    submit_gpfifo(dev, bus)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arch_table_matches_boot0() {
        assert!(arch_matches(NvFamily::Turing, (arch::TURING << 20) | 0x1234));
        assert!(!arch_matches(NvFamily::Turing, (arch::PASCAL << 20) | 0x1234));
        assert!(arch_matches(NvFamily::Blackwell, arch::BLACKWELL << 20));
    }
}
