//! Kernel glue for the native AMD/NVIDIA GPU drivers.
//!
//! ## What this module owns
//!
//! * **Probe and binding.**  It walks PCI, classifies a display function as
//!   AMD or NVIDIA through `gpu_core::pci`, maps the BAR windows, allocates
//!   one contiguous DMA arena, and runs the vendor bring-up sequence.
//! * **Firmware loading.**  Vendors' firmware lives on the persistent
//!   `/disk/lib/firmware` tree and in the read-only initrd.  Missing files
//!   are reported per block; the driver never fabricates a blob.
//! * **The register bus.**  `MmioBus` maps a BAR uncached/NX; the arena is a
//!   `SystemMem` over physically contiguous pages so the device can DMA.
//! * **A KMS front end.**  It exposes the same card0/renderD128 UAPI surface
//!   the virtio-gpu driver does, through a small vendor-independent shim, so
//!   Mesa/libdrm can open either.
//!
//! ## What it does not do
//!
//! There is no IOMMU: the arena is physically contiguous and identity
//! mapped, and the driver programs it as a system aperture.  There is no
//! interrupt path yet for these drivers (`MSI-X` is discovered but the rings
//! are polled inside the submit call); this is documented in
//! `docs/GRAPHICS_GPU.md`.  No claim is made that any of this was executed
//! against silicon in this repository: the register sequence is exercised by
//! the `gpu/core` simulator, and the same code would run on hardware through
//! `MmioBus`.

use alloc::boxed::Box;
use alloc::vec::Vec;

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::pci::{self, PciDevice};
use crate::sync::IrqSpinLock;

use gpu_core::mmio::{MmioBus, SystemMem};

/// Number of contiguous pages backing the shared DMA arena.  18 MiB, which
/// is what the AMD driver's fixed arena layout requires (its scanout region
/// ends at 0x0120_0000).
const ARENA_BYTES: usize = gpu_core::amd::arena::ARENA_BYTES;
const ARENA_PAGES: usize = ARENA_BYTES / 4096;

/// A `SystemMem` over physically contiguous PMM pages.
///
/// The kernel keeps a full identity map of physical memory
/// (`phys_to_virt(pa) == pa`), so an arena offset is simply `base + off` and
/// the device-visible address is the same.  That identity is why no IOMMU is
/// required for bring-up; a machine with above-4G VRAM or an IOMMU enabled by
/// firmware needs `dma_addr` to return the mapped bus address instead.
struct ContigArena {
    base: u64,
    len: usize,
}

impl ContigArena {
    fn new(pages: usize) -> Option<Self> {
        let base = crate::pmm::alloc_contig_aligned(pages, 1)?;
        if base == 0 {
            return None;
        }
        // The allocator hands back normal cacheable RAM; the device reads it
        // through the coherent (snooped) path on PCIe, which every machine
        // this driver targets supports.
        Some(ContigArena {
            base,
            len: pages * 4096,
        })
    }
}

impl SystemMem for ContigArena {
    fn len(&self) -> usize {
        self.len
    }

    fn read(&self, off: usize, out: &mut [u8]) -> usize {
        if off >= self.len {
            return 0;
        }
        let n = out.len().min(self.len - off);
        unsafe {
            core::ptr::copy_nonoverlapping(
                (self.base + off as u64) as *const u8,
                out.as_mut_ptr(),
                n,
            );
        }
        n
    }

    fn write(&mut self, off: usize, src: &[u8]) -> usize {
        if off >= self.len {
            return 0;
        }
        let n = src.len().min(self.len - off);
        unsafe {
            core::ptr::copy_nonoverlapping(
                src.as_ptr(),
                (self.base + off as u64) as *mut u8,
                n,
            );
        }
        n
    }

    fn dma_addr(&self, off: usize) -> u64 {
        self.base + off as u64
    }
}

/// Which vendor driver is live.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HwVendor {
    None,
    Amd,
    Nvidia,
    Simulated,
}

/// Kernel-visible summary, used by logs, `/proc` and the private UAPI.
#[derive(Clone, Copy, Debug)]
pub struct HwInfo {
    pub vendor: HwVendor,
    pub pci_bus: u8,
    pub pci_dev: u8,
    pub pci_func: u8,
    pub vram_bytes: u64,
    pub gtt_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub modes: u32,
    pub heads: u8,
    pub psp_version: u16,
    pub smu_version: u32,
    pub link_rate: u32,
    pub link_lanes: u8,
    pub edid_ok: bool,
    pub wpr2_base: u64,
    pub wpr2_size: u64,
    pub gsp_state: u32,
    /// MSI-X vector programmed for ring completion, 0 when polled.
    pub irq_vector: u8,
    /// Live hot-plug state, refreshed by [`poll_hotplug`].
    pub connected: bool,
}

impl HwInfo {
    const fn empty() -> Self {
        HwInfo {
            vendor: HwVendor::None,
            pci_bus: 0,
            pci_dev: 0,
            pci_func: 0,
            vram_bytes: 0,
            gtt_bytes: 0,
            width: 0,
            height: 0,
            pitch: 0,
            modes: 0,
            heads: 0,
            psp_version: 0,
            smu_version: 0,
            link_rate: 0,
            link_lanes: 0,
            edid_ok: false,
            wpr2_base: 0,
            wpr2_size: 0,
            gsp_state: 0,
            irq_vector: 0,
            connected: false,
        }
    }
}

/// Live device state.  Only one native GPU is supported at a time; a second
/// display function is reported and left unbound, which is honest for a
/// single-scanout console and keeps the fixed arena affordable.
struct Live {
    info: HwInfo,
    /// MMIO window (BAR0).  Kept mapped for the device lifetime.
    mmio_base: u64,
    mmio_size: u64,
    arena_base: u64,
    /// Page tables the driver built, for tearing down if we ever unbind.
    amd: Option<gpu_core::amd::AmdDevice>,
    nvidia: Option<gpu_core::nvidia::NvDevice>,
}

impl Live {
    /// Convert a VRAM GPU address to the physical arena offset that backs it.
    /// The VRAM arena is programmed at GPU address 0 but its bytes live at
    /// the vendor's `VRAM_BASE` so driver state below it stays intact.
    fn backing(&self, gpu_addr: u64) -> Option<usize> {
        if self.amd.is_some() {
            gpu_core::amd::vram_backing_offset(gpu_addr)
        } else {
            gpu_core::nvidia::vram_backing_offset(gpu_addr)
        }
    }
}

static LOCK: IrqSpinLock = IrqSpinLock::new();
static PRESENT: AtomicBool = AtomicBool::new(false);
/// Set once per MSI-X interrupt; the fence wait polls this counter instead of
/// the register when the vector is live, which is what an interrupt-driven
/// driver does.  The handler itself never touches MMIO.
static RING_IRQS: AtomicU32 = AtomicU32::new(0);

/// MSI-X handler for the single GPU completion vector.
fn gpu_irq_handler() {
    RING_IRQS.fetch_add(1, Ordering::Release);
}
static mut LIVE: Option<Live> = None;
/// Scaled-down counter of driver submissions, exposed through the private
/// UAPI so tests can prove the submit path ran.
static SUBMISSIONS: AtomicU32 = AtomicU32::new(0);

fn errno(e: gpu_core::GpuError) -> i32 {
    use gpu_core::GpuError as E;
    match e {
        E::NotSupported => -95,   // EOPNOTSUPP
        E::BadBar => -5,          // EIO
        E::Timeout => -110,       // ETIMEDOUT
        E::BadBlob => -22,        // EINVAL
        E::FirmwareRejected => -5,
        E::FirmwareMissing => -2, // ENOENT
        E::NoSpace => -12,        // ENOMEM
        E::InvalidMode => -22,
        E::RingFull => -16,       // EBUSY
        E::EngineFault => -5,
    }
}

/// Map `[pa, pa+len)` at a fresh 1 MiB-aligned high virtual window with
/// `PCD|NX` (uncached device memory).
unsafe fn map_bar(pa: u64, len: u64, window: u64) -> Option<u64> {
    if pa == 0 || len == 0 {
        return None;
    }
    let start = pa & !0xfff;
    let end = (pa + len + 0xfff) & !0xfff;
    let pages = (end - start) / 4096;
    // Each device gets a 32 MiB sub-window; two BARs fit before the virtio
    // window at 0xFFFF_C400_0000_0000.
    if pages > 8192 {
        return None;
    }
    let mut mapped = 0u64;
    while mapped < pages {
        let dest = window + mapped * 4096;
        if !crate::vmm::map_page(
            crate::vmm::kernel_pml4_phys(),
            dest,
            start + mapped * 4096,
            crate::vmm::PRESENT | crate::vmm::WRITE | crate::vmm::PCD | crate::vmm::NX,
            || crate::pmm::alloc_zeroed_page(),
        ) {
            let mut undo = 0u64;
            while undo < mapped {
                if let Some(old) =
                    crate::vmm::unmap_page(crate::vmm::kernel_pml4_phys(), window + undo * 4096)
                {
                    crate::pmm::free_page(old);
                }
                undo += 1;
            }
            crate::vmm::flush_tlb();
            return None;
        }
        mapped += 1;
    }
    crate::vmm::flush_tlb();
    // The BAR may not start page-aligned; hand back the exact address.
    Some(window + (pa & 0xfff))
}

/// Load one firmware file.  The persistent tree is checked first, then the
/// read-only initrd path (`/lib/firmware/...`), because a machine with a
/// full `/disk` is the hardware case and a minimal test image carries the
/// blobs in the initrd.
fn load_firmware(rel: &str) -> Option<Vec<u8>> {
    let mut path = [0u8; 160];
    let write = |path: &mut [u8; 160], prefix: &str| -> Option<usize> {
        let mut n = 0;
        for b in prefix.bytes().chain(rel.bytes()) {
            if n >= path.len() {
                return None;
            }
            path[n] = b;
            n += 1;
        }
        Some(n)
    };
    for prefix in ["/disk/lib/firmware/", "/lib/firmware/"] {
        let Some(n) = write(&mut path, prefix) else {
            continue;
        };
        let Ok(name) = core::str::from_utf8(&path[..n]) else {
            continue;
        };
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let Ok(idx) = (unsafe { crate::vfs::lookup_result(name) }) else {
            continue;
        };
        let mut off = 0u64;
        loop {
            match unsafe { crate::vfs::read_at_result(idx, off, &mut chunk) } {
                Ok(0) => break,
                Ok(got) => {
                    if buf.len() + got > gpu_core::fw::AMD_FW_MAX * 2 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..got]);
                    off += got as u64;
                }
                Err(_) => break,
            }
        }
        if !buf.is_empty() {
            return Some(buf);
        }
    }
    None
}

/// Allocate one MSI-IDT vector, program MSI-X entry 0 on the GPU and register
/// the completion handler.  Returns the vector, or `None` when the function
/// has no MSI-X capability or its table lies outside the mapped BAR - in that
/// case the driver stays polled, which is a supported (if slower) mode.
fn enable_msix_for(dev: &PciDevice, mmio: u64, bar_len: u64) -> Option<u8> {
    use crate::msi;
    let caps = msi::probe(dev);
    let msix = caps.msix?;
    let table = msi::msix_table(&caps, msix.table_bir, mmio, bar_len).ok()?;
    let vector = crate::irq::alloc_vector("gpu")?;
    if !msi::register(vector, "gpu", gpu_irq_handler) {
        return None;
    }
    msi::enable_msix(dev, &caps, &table, vector, crate::apic::id()).ok()?;
    crate::kprintln!(
        "  gpu: MSI-X vector {:#04x} programmed (table {} entries in BAR{})",
        vector,
        msix.table_size,
        msix.table_bir
    );
    Some(vector)
}

/// True when an interrupt-driven ring is live.
pub fn irq_driven() -> bool {
    PRESENT.load(Ordering::Acquire) && RING_IRQS.load(Ordering::Acquire) != 0
}

/// Read the VBIOS image.  The kernel exposes the PCI ROM BAR as a file when
/// firmware has one; otherwise the driver has no VBIOS and reports that
/// honestly instead of guessing tables.
fn read_vbios(dev: &PciDevice) -> Option<Vec<u8>> {
    // The ROM BAR is BAR 6 (index 6 is ROM, not BAR).  `pci::enumerate`
    // keeps six BARs; enable the ROM decode and read its shadow copy.
    let rom_enable = 1u32 << 0;
    let saved = pci::read32(dev.bus, dev.dev, dev.func, 0x30);
    pci::write32(dev.bus, dev.dev, dev.func, 0x30, saved | rom_enable);
    let rom_bar = pci::read32(dev.bus, dev.dev, dev.func, 0x30) & !0x7ff;
    if rom_bar == 0 || rom_bar == 0xffff_f800 {
        pci::write32(dev.bus, dev.dev, dev.func, 0x30, saved);
        return None;
    }
    unsafe { crate::vmm::flush_tlb() };
    let win = 0xFFFF_C500_0000_0000u64;
    let va = unsafe { map_bar(rom_bar as u64, 0x10000, win) }?;
    let mut sig = [0u8; 2];
    unsafe {
        sig[0] = core::ptr::read_volatile(va as *const u8);
        sig[1] = core::ptr::read_volatile((va + 1) as *const u8);
    }
    let mut out = Vec::new();
    if sig == gpu_core::vbios::ROM_MAGIC {
        // The ROM declares its length in 512-byte units at offset 2.
        let units = unsafe {
            core::ptr::read_volatile((va + 2) as *const u8) as usize
                | ((core::ptr::read_volatile((va + 3) as *const u8) as usize) << 8)
        };
        let len = (units * 512).clamp(512, 0x10000);
        out.resize(len, 0);
        unsafe {
            core::ptr::copy_nonoverlapping(va as *const u8, out.as_mut_ptr(), len);
        }
    }
    pci::write32(dev.bus, dev.dev, dev.func, 0x30, saved);
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

// ---- AMD ------------------------------------------------------------------

fn bring_up_amd(dev: &PciDevice, id: &gpu_core::pci::AmdId) -> Result<Live, i32> {
    let (bar_pa, bar_len) = {
        let mut f = gpu_core::pci::PciFunction::empty();
        f.bars[0] = dev.bar[0];
        f.sizes[0] = dev.bar_size[0];
        if dev.bar[0] == 0 || dev.bar_size[0] == 0 {
            return Err(-5);
        }
        let _ = &mut f;
        (dev.bar[0], dev.bar_size[0] as u64)
    };
    let window = 0xFFFF_C410_0000_0000u64;
    let Some(mmio) = (unsafe { map_bar(bar_pa, bar_len, window) }) else {
        crate::kprintln!("  gpu: AMD BAR0 {:#x}+{:#x} could not be mapped", bar_pa, bar_len);
        return Err(-5);
    };
    let Some(arena) = ContigArena::new(ARENA_PAGES) else {
        crate::kprintln!("  gpu: no {} MiB contiguous DMA arena", ARENA_BYTES / (1024 * 1024));
        return Err(-12);
    };
    let arena_base = arena.base;
    let irq_vector = enable_msix_for(dev, mmio, bar_len).unwrap_or(0);
    let vbios = match read_vbios(dev) {
        Some(v) => v,
        None => {
            crate::kprintln!("  gpu: AMD {:04x} has no readable VBIOS; refusing to guess IP tables", dev.device);
            return Err(-2);
        }
    };
    // Load the firmware this part's IP needs.  A missing blob names the
    // block so the next step ("install linux-firmware") is obvious.
    let mut parts: Vec<(u32, Vec<u8>)> = Vec::new();
    use gpu_core::fw::{names, psp_type};
    let table = match id.family {
        gpu_core::pci::AmdFamily::Rdna1 => names::AMD_NAVI10,
        _ => names::AMD_NAVI10,
    };
    let mut missing = Vec::new();
    for blob in table {
        let Some(data) = load_firmware(blob.path) else {
            missing.push(blob.block);
            continue;
        };
        let ty = match blob.block {
            "psp" => {
                if blob.path.contains("_sos") {
                    psp_type::PSP_FW_TYPE_SOS
                } else {
                    psp_type::PSP_FW_TYPE_ASD
                }
            }
            "smu" => psp_type::PSP_FW_TYPE_SMU,
            "gfx" => psp_type::PSP_FW_TYPE_GFX,
            "sdma" => psp_type::PSP_FW_TYPE_SDMA,
            "dcn" => psp_type::PSP_FW_TYPE_DMCUB,
            _ => continue,
        };
        parts.push((ty, data));
    }
    if !missing.is_empty() {
        crate::kprintln!(
            "  gpu: AMD {} firmware missing for block(s) {:?} under /disk/lib/firmware; not binding",
            id.name,
            &missing[..]
        );
        return Err(-2);
    }
    let refs: Vec<(u32, &[u8])> = parts.iter().map(|(t, b)| (*t, b.as_slice())).collect();
    let mut bus = unsafe { MmioBus::new(mmio, bar_len) }.with_mem(Box::new(arena));
    // The GTT lives in the same arena for now: everything the driver maps is
    // physically contiguous, so one identity-mapped aperture is correct.
    let gtt_base = arena_base;
    let gtt_span = (ARENA_BYTES / 2) as u64;
    // The driver's allocator may advertise all reported VRAM, but every
    // buffer it hands to the CPU or the scanout must be backed by the
    // physically contiguous arena this kernel allocated.  Cap the usable
    // portion at the arena size so a large GEM request fails cleanly instead
    // of programming a GPU address with no RAM behind it.
    let vram_usable = (ARENA_BYTES as u64).min(256 << 20);
    let (amdev, summary) = match gpu_core::amd::bring_up(
        &mut bus,
        &vbios,
        &refs,
        gtt_base,
        gtt_span,
        Some(vram_usable),
    ) {
        Ok(v) => v,
        Err(e) => {
            crate::kprintln!("  gpu: AMD {} bring-up failed: {:?}", id.name, e);
            return Err(errno(e));
        }
    };
    crate::kprintln!(
        "  gpu: AMD {} vram={} MiB psp={:#06x} smu={:#010x} edid={} modes={} link={} lanes x{:#04x}",
        id.name,
        summary.vram_bytes / (1024 * 1024),
        summary.psp_version,
        summary.smu_version,
        if summary.edid_ok { "ok" } else { "none" },
        summary.modes,
        summary.link.map(|l| l.rate.dpcd_value()).unwrap_or(0),
        summary.link.map(|l| l.lanes).unwrap_or(0),
    );
    let info = HwInfo {
        vendor: HwVendor::Amd,
        pci_bus: dev.bus,
        pci_dev: dev.dev,
        pci_func: dev.func,
        vram_bytes: summary.vram_bytes,
        gtt_bytes: summary.gtt_bytes,
        width: amdev.width,
        height: amdev.height,
        pitch: amdev.pitch,
        modes: summary.modes as u32,
        heads: summary.heads,
        psp_version: summary.psp_version,
        smu_version: summary.smu_version,
        link_rate: summary.link.map(|l| l.rate.dpcd_value() as u32).unwrap_or(0),
        link_lanes: summary.link.map(|l| l.lanes).unwrap_or(0),
        edid_ok: summary.edid_ok,
        wpr2_base: 0,
        wpr2_size: 0,
        gsp_state: 0,
        irq_vector,
        connected: false,
    };
    Ok(Live {
        info,
        mmio_base: mmio,
        mmio_size: bar_len,
        arena_base,
        amd: Some(amdev),
        nvidia: None,
    })
}

// ---- NVIDIA ---------------------------------------------------------------

fn bring_up_nvidia(dev: &PciDevice, id: &gpu_core::pci::NvId) -> Result<Live, i32> {
    let (bar_pa, bar_len) = match read_nv_bars(dev) {
        Some(v) => v,
        None => {
            crate::kprintln!("  gpu: NVIDIA BAR0 unusable at {}:{}:{}", dev.bus, dev.dev, dev.func);
            return Err(-5);
        }
    };
    let window = 0xFFFF_C420_0000_0000u64;
    let Some(mmio) = (unsafe { map_bar(bar_pa, bar_len, window) }) else {
        crate::kprintln!("  gpu: NVIDIA BAR0 {:#x}+{:#x} could not be mapped", bar_pa, bar_len);
        return Err(-5);
    };
    let Some(arena) = ContigArena::new(ARENA_PAGES) else {
        crate::kprintln!("  gpu: no {} MiB contiguous DMA arena", ARENA_BYTES / (1024 * 1024));
        return Err(-12);
    };
    let arena_base = arena.base;
    let irq_vector = enable_msix_for(dev, mmio, bar_len).unwrap_or(0);
    let vbios = match read_vbios(dev) {
        Some(v) => v,
        None => {
            crate::kprintln!(
                "  gpu: NVIDIA {:04x} has no readable VBIOS; display tables are required",
                dev.device
            );
            return Err(-2);
        }
    };
    let mut fw_pair: Option<(Vec<u8>, Vec<u8>)> = None;
    if id.family.needs_gsp() {
        let gsp = load_firmware("nvidia/tu102/gsp/gsp.bin");
        let booter = load_firmware("nvidia/tu102/gsp/booter_load.bin");
        match (gsp, booter) {
            (Some(g), Some(b)) => fw_pair = Some((g, b)),
            _ => {
                crate::kprintln!(
                    "  gpu: NVIDIA {} needs GSP firmware under /disk/lib/firmware/nvidia/tu102/gsp; not binding",
                    id.name
                );
                return Err(-2);
            }
        }
    }
    let mut bus = unsafe { MmioBus::new(mmio, bar_len) }.with_mem(Box::new(arena));
    let gtt_base = arena_base;
    let gtt_span = (ARENA_BYTES / 2) as u64;
    // A GSP part needs a WPR2 below 4 GiB; use the arena's own physical range
    // when it qualifies, else a 16 MiB-aligned carve-out inside it.
    let wpr2 = if id.family.needs_gsp() {
        let aligned = (arena_base + 0xf_ffff) & !0xf_ffffu64;
        let size = 0x20_0000u64;
        if aligned + size <= arena_base + ARENA_BYTES as u64 && aligned + size < (1u64 << 32) {
            Some((aligned, size))
        } else {
            crate::kprintln!("  gpu: NVIDIA {} DMA arena is not below 4 GiB; GSP WPR2 cannot be placed", id.name);
            return Err(-12);
        }
    } else {
        None
    };
    let fw_refs = fw_pair.as_ref().map(|(g, b)| (g.as_slice(), b.as_slice()));
    let (nvdev, summary) = match gpu_core::nvidia::bring_up(
        &mut bus,
        &vbios,
        id.family,
        gtt_base,
        gtt_span,
        (ARENA_BYTES as u64 / 2).min(256 << 20),
        fw_refs,
        wpr2,
    ) {
        Ok(v) => v,
        Err(e) => {
            crate::kprintln!("  gpu: NVIDIA {} bring-up failed: {:?}", id.name, e);
            return Err(errno(e));
        }
    };
    crate::kprintln!(
        "  gpu: NVIDIA {} arch={:#x} heads={} edid={} modes={} gsp={:?} wpr2={}",
        id.name,
        summary.arch,
        summary.heads,
        if summary.edid_ok { "ok" } else { "none" },
        summary.modes,
        summary.gsp.state,
        if summary.gsp.wpr2_locked { "locked" } else { "n/a" },
    );
    let info = HwInfo {
        vendor: HwVendor::Nvidia,
        pci_bus: dev.bus,
        pci_dev: dev.dev,
        pci_func: dev.func,
        vram_bytes: summary.vram_bytes,
        gtt_bytes: summary.gtt_bytes,
        width: nvdev.width,
        height: nvdev.height,
        pitch: nvdev.pitch,
        modes: summary.modes as u32,
        heads: summary.heads,
        psp_version: 0,
        smu_version: 0,
        link_rate: summary.link.map(|l| l.rate.dpcd_value() as u32).unwrap_or(0),
        link_lanes: summary.link.map(|l| l.lanes).unwrap_or(0),
        edid_ok: summary.edid_ok,
        wpr2_base: summary.wpr2.map(|w| w.base).unwrap_or(0),
        wpr2_size: summary.wpr2.map(|w| w.size).unwrap_or(0),
        gsp_state: match summary.gsp.state {
            gpu_core::nvidia::GspBootState::NotRequired => 0,
            gpu_core::nvidia::GspBootState::Booting => 1,
            gpu_core::nvidia::GspBootState::AwaitingRpcDefinitions => 2,
            gpu_core::nvidia::GspBootState::Ready => 3,
        },
        irq_vector,
        connected: false,
    };
    Ok(Live {
        info,
        mmio_base: mmio,
        mmio_size: bar_len,
        arena_base,
        amd: None,
        nvidia: Some(nvdev),
    })
}

/// NVIDIA BAR0 is 16 MiB on every part this driver targets; some firmware
/// leaves it unprogrammed, so fall back to the size probe.
fn read_nv_bars(dev: &PciDevice) -> Option<(u64, u64)> {
    if dev.bar[0] != 0 && dev.bar_size[0] >= 0x1000 {
        return Some((dev.bar[0], dev.bar_size[0] as u64));
    }
    let size = pci::bar_size(dev.bus, dev.dev, dev.func, 0) as u64;
    let addr = dev.bar[0];
    if addr == 0 || size < 0x1000 {
        return None;
    }
    Some((addr, size))
}

// ---- Init -----------------------------------------------------------------

fn unpresent(vendor: &str, dev: &PciDevice, why: &str) {
    crate::kprintln!(
        "  gpu: {} {:04x} at {}:{}:{} left unbound: {}",
        vendor,
        dev.device,
        dev.bus,
        dev.dev,
        dev.func,
        why
    );
}

/// Probe PCI for an AMD or NVIDIA display function and bring it up.
///
/// A missing device, a missing VBIOS or missing firmware is **not** a boot
/// failure: the virtio-gpu/VBE console stays the display path and the log
/// says exactly why the native driver declined.
pub fn init() {
    let mut out = [PciDevice::empty(); pci::MAX_DEVICES];
    let n = pci::list(&mut out);
    if n == 0 {
        return;
    }
    let mut display_functions = 0usize;
    for dev in out[..n].iter() {
        if dev.class == 0x03 {
            display_functions += 1;
        }
    }
    if display_functions == 0 {
        return;
    }
    for dev in out[..n].iter() {
        if !gpu_core::pci::is_display_class(dev.class, dev.subclass) {
            continue;
        }
        let kind = gpu_core::pci::PciFunction {
            vendor: dev.vendor,
            device: dev.device,
            class: dev.class,
            ..gpu_core::pci::PciFunction::empty()
        }
        .vendor_kind();
        let outcome = match kind {
            gpu_core::pci::Vendor::Amd => {
                let Some(id) = gpu_core::pci::amd_lookup(dev.device) else {
                    unpresent("AMD", dev, "device id not in the supported table");
                    continue;
                };
                pci::enable_device(dev);
                if pci::command(dev) & (pci::COMMAND_MEM | pci::COMMAND_BUS_MASTER)
                    != (pci::COMMAND_MEM | pci::COMMAND_BUS_MASTER)
                {
                    unpresent("AMD", dev, "memory decode/bus master could not be enabled");
                    continue;
                }
                bring_up_amd(dev, id)
            }
            gpu_core::pci::Vendor::Nvidia => {
                let Some(id) = gpu_core::pci::nv_lookup(dev.device) else {
                    unpresent("NVIDIA", dev, "device id not in the supported table");
                    continue;
                };
                pci::enable_device(dev);
                if pci::command(dev) & (pci::COMMAND_MEM | pci::COMMAND_BUS_MASTER)
                    != (pci::COMMAND_MEM | pci::COMMAND_BUS_MASTER)
                {
                    unpresent("NVIDIA", dev, "memory decode/bus master could not be enabled");
                    continue;
                }
                bring_up_nvidia(dev, id)
            }
            _ => continue,
        };
        match outcome {
            Ok(live) => {
                let _g = LOCK.lock();
                unsafe {
                    *core::ptr::addr_of_mut!(LIVE) = Some(live);
                }
                PRESENT.store(true, Ordering::Release);
                if let Some(v) = unsafe { &*core::ptr::addr_of!(LIVE) } {
                    crate::kprintln!(
                        "  gpu: native KMS card1 {}x{} pitch={} {}:{}:{} arena={:#x}",
                        v.info.width,
                        v.info.height,
                        v.info.pitch,
                        v.info.pci_bus,
                        v.info.pci_dev,
                        v.info.pci_func,
                        v.arena_base
                    );
                }
                return;
            }
            Err(e) => {
                crate::kprintln!(
                    "  gpu: {} {:04x} probe returned errno {} (see the line above)",
                    if kind == gpu_core::pci::Vendor::Amd { "AMD" } else { "NVIDIA" },
                    dev.device,
                    -e
                );
            }
        }
    }
    // Display function(s) were present but none was ours (an Intel iGPU, a
    // virtio-gpu, or an unlisted AMD/NVIDIA id).  Say so once, so a hardware
    // log distinguishes "no display function" from "not supported".
    if !present() {
        crate::kprintln!(
            "  gpu: {} display function(s) present, none bound to the native AMD/NVIDIA driver",
            display_functions
        );
    }
}

/// Boot-time self-test of the shared driver code.
///
/// It runs the same `amd`/`nvidia` bring-up functions the hardware path runs,
/// against the deterministic register model, and logs a one-line summary.
/// This is **simulated evidence** that the kernel-linked code executes; it
/// is not a hardware probe.  It costs a few hundred microseconds and makes a
/// guest boot log self-describing, which is what the GPU gate checks.
pub fn selftest() -> Result<(), &'static str> {
    use gpu_core::regs_amd::ip;
    let mk = |id: u16, base: u32| gpu_core::amd::IpEntry {
        id,
        instance: 0,
        base,
        size: 0x1_0000,
    };
    let blocks = alloc::vec![
        mk(ip::MP0, 0x0010_0000),
        mk(ip::MP1, 0x0011_0000),
        mk(ip::GMC, 0x0012_0000),
        mk(ip::GFX, 0x0013_0000),
        mk(ip::SDMA0, 0x0014_0000),
        mk(ip::SDMA1, 0x0015_0000),
        mk(ip::DCN, 0x0016_0000),
        mk(ip::PSP, 0x0017_0000),
        mk(ip::SMU, 0x0018_0000),
        mk(ip::DIO, 0x0019_0000),
    ];
    // The simulator allocates its flat memory up front; on a tiny heap that
    // allocation can fail, and the selftest must report it rather than panic.
    let mut bus = match gpu_core::sim::try_sim_amd(&blocks, 8 << 20) {
        Some(b) => b,
        None => return Err("no heap for the AMD register model"),
    };
    bus.set_gtt(0x2_0000_0000, 0x4000_0000);
    let mut rom = gpu_core::vbios::build_atom_rom(0x7310);
    rom.extend_from_slice(&gpu_core::amd::build_ip_discovery(&blocks));
    let units = ((rom.len() + 511) / 512) as u16;
    rom[2..4].copy_from_slice(&units.to_le_bytes());
    use gpu_core::fw::psp_type;
    let parts: Vec<(u32, Vec<u8>)> = alloc::vec![
        (psp_type::PSP_FW_TYPE_SOS, alloc::vec![0x5au8; 256]),
        (
            psp_type::PSP_FW_TYPE_GFX,
            gpu_core::fw::build_amd_fw(0x0a00_0100, 0x1234, &[0x11; 4096]),
        ),
        (
            psp_type::PSP_FW_TYPE_SMU,
            gpu_core::fw::build_amd_fw(0x0b00_0100, 0x5678, &[0x22; 2048]),
        ),
        (
            psp_type::PSP_FW_TYPE_SDMA,
            gpu_core::fw::build_amd_fw(0x0c00_0100, 0x9abc, &[0x33; 1024]),
        ),
    ];
    let refs: Vec<(u32, &[u8])> = parts.iter().map(|(t, b)| (*t, b.as_slice())).collect();
    let (mut amd, amd_summary) = gpu_core::amd::bring_up(
        bus.as_mut(),
        &rom,
        &refs,
        0x2_0000_0000,
        0x4000_0000,
        None,
    )
    .map_err(|_| "AMD simulated bring-up failed")?;
    let gfx_seq = gpu_core::amd::submit_gfx(&mut amd, bus.as_mut())
        .map_err(|_| "AMD simulated GFX fence did not retire")?;

    use gpu_core::regs_nv::arch;
    let mut nvbus = match gpu_core::sim::try_sim_nvidia(arch::TURING, 512 << 20, 8 << 20) {
        Some(b) => b,
        None => return Err("no heap for the NVIDIA register model"),
    };
    let nvrom = gpu_core::vbios::build_nv_rom(4);
    let gsp = gpu_core::fw::build_nvfw(1, &[0u8; 64], &[0x5a; 8192]);
    let booter = gpu_core::fw::build_nvfw(1, &[0u8; 32], &[0xa5; 512]);
    let (mut nv, nv_summary) = gpu_core::nvidia::bring_up(
        nvbus.as_mut(),
        &nvrom,
        gpu_core::pci::NvFamily::Turing,
        0x2_0000_0000,
        0x4000_0000,
        512 << 20,
        Some((&gsp, &booter)),
        Some((0x8000_0000, 0x20_0000)),
    )
    .map_err(|_| "NVIDIA simulated bring-up failed")?;
    let nv_seq = gpu_core::nvidia::submit_gpfifo(&mut nv, nvbus.as_mut())
        .map_err(|_| "NVIDIA simulated GPFIFO fence did not retire")?;
    if !amd_summary.edid_ok || !nv_summary.edid_ok {
        return Err("simulated EDID/DP path did not complete");
    }
    if !nv_summary.gsp.wpr2_locked {
        return Err("simulated WPR2 did not lock");
    }
    crate::kprintln!(
        "  gpu: selftest (register model) amd psp={:#06x} smu={:#010x} edid={} gfx-fence={} nv gsp={:?} wpr2={} edid={} fifo-fence={}",
        amd_summary.psp_version,
        amd_summary.smu_version,
        amd_summary.modes,
        gfx_seq,
        nv_summary.gsp.state,
        nv_summary.gsp.wpr2_locked,
        nv_summary.modes,
        nv_seq,
    );
    Ok(())
}

pub fn present() -> bool {
    PRESENT.load(Ordering::Acquire)
}

/// Geometry of the native adapter, for the compositor's fbdev path.
pub fn geometry() -> Option<(u32, u32, u32)> {
    if !present() {
        return None;
    }
    let _g = LOCK.lock();
    unsafe {
        (*core::ptr::addr_of!(LIVE))
            .as_ref()
            .map(|l| (l.info.width, l.info.height, l.info.pitch))
    }
}

pub fn info() -> HwInfo {
    let _g = LOCK.lock();
    unsafe {
        (*core::ptr::addr_of!(LIVE))
            .as_ref()
            .map(|l| l.info)
            .unwrap_or(HwInfo::empty())
    }
}

/// Poll the connector's hot-plug line and refresh the cached state.
///
/// Returns `Some(connected)` when the state is readable, so a caller can
/// compare it with the previous call and decide whether the mode list is
/// stale.  A driver whose IP block or SOR is absent returns `None`.
pub fn poll_hotplug() -> Option<bool> {
    if !present() {
        return None;
    }
    let mut dev = unsafe { (*core::ptr::addr_of_mut!(LIVE)).take() };
    let Some(mut live) = dev.take() else {
        return None;
    };
    let mem = ContigArenaView::new(live.arena_base, ARENA_BYTES);
    let bus = unsafe { MmioBus::new(live.mmio_base, live.mmio_size) }.with_mem(Box::new(mem));
    let connected = if let Some(a) = live.amd.as_ref() {
        gpu_core::amd::hpd_connected(&bus, &a.ip)
    } else if live.nvidia.is_some() {
        gpu_core::nvidia::hpd_connected(&bus, 0)
    } else {
        unsafe {
            *core::ptr::addr_of_mut!(LIVE) = Some(live);
        }
        return None;
    };
    // An EDID-capable connector that reports no HPD after a successful probe
    // is still "connected" for this driver: some firmware leaves the line
    // unasserted.  Keep the EDID truth when HPD says nothing.
    let effective = connected || live.info.edid_ok;
    live.info.connected = effective;
    unsafe {
        *core::ptr::addr_of_mut!(LIVE) = Some(live);
    }
    Some(effective)
}

/// Submit one fence batch on the live device and wait for it.  This is the
/// primitive a future GPU scheduler and the private UAPI use; it is public so
/// the boot selftest can prove the submit path executes on real bindings.
///
/// The MSI-X vector is programmed and its handler counts completions, but the
/// driver's `submit_gfx`/`submit_gpfifo` fence wait is still a bounded memory
/// poll: the interrupt does not yet wake the waiter.  Making it a blocking
/// interrupt wait is the next physical-bring-up step, and
/// `docs/GRAPHICS_GPU.md` says so.  A return still means the engine wrote the
/// sequence into memory.
pub fn submit_selftest() -> Result<u64, i32> {
    if !present() {
        return Err(-19);
    }
    let mut dev = unsafe { (*core::ptr::addr_of_mut!(LIVE)).take() };
    let Some(mut live) = dev.take() else {
        return Err(-19);
    };
    let result = {
        let mem = ContigArenaView::new(live.arena_base, ARENA_BYTES);
        let bus = unsafe { MmioBus::new(live.mmio_base, live.mmio_size) }
            .with_mem(Box::new(mem));
        if let Some(a) = live.amd.as_mut() {
            gpu_core::amd::submit_gfx(a, &mut { bus }).map(|s| s)
        } else if let Some(nv) = live.nvidia.as_mut() {
            gpu_core::nvidia::submit_gpfifo(nv, &mut { bus })
        } else {
            Err(gpu_core::GpuError::NotSupported)
        }
    };
    let rc = match result {
        Ok(seq) => {
            SUBMISSIONS.fetch_add(1, Ordering::Relaxed);
            Ok(seq)
        }
        Err(e) => Err(errno(e)),
    };
    unsafe {
        *core::ptr::addr_of_mut!(LIVE) = Some(live);
    }
    rc
}

/// A non-owning view of the already-allocated arena, so a submit can rebuild
/// the bus without freeing the pages the live device is using.
struct ContigArenaView {
    base: u64,
    len: usize,
}

impl ContigArenaView {
    fn new(base: u64, len: usize) -> Self {
        ContigArenaView { base, len }
    }
}

impl SystemMem for ContigArenaView {
    fn len(&self) -> usize {
        self.len
    }
    fn read(&self, off: usize, out: &mut [u8]) -> usize {
        if off >= self.len {
            return 0;
        }
        let n = out.len().min(self.len - off);
        unsafe {
            core::ptr::copy_nonoverlapping(
                (self.base + off as u64) as *const u8,
                out.as_mut_ptr(),
                n,
            );
        }
        n
    }
    fn write(&mut self, off: usize, src: &[u8]) -> usize {
        if off >= self.len {
            return 0;
        }
        let n = src.len().min(self.len - off);
        unsafe {
            core::ptr::copy_nonoverlapping(
                src.as_ptr(),
                (self.base + off as u64) as *mut u8,
                n,
            );
        }
        n
    }
    fn dma_addr(&self, off: usize) -> u64 {
        self.base + off as u64
    }
}

// ---- KMS front end --------------------------------------------------------
//
// `card1` exposes the Linux DRM KMS subset a compositor needs to identify the
// adapter, read its connector/mode list and present a dumb buffer.  GEM,
// PRIME and syncobj live on the shared render node; this adapter registers as
// a second scanout-capable card so the existing virtio card0 UAPI is
// untouched.  Every ioctl below is a real read/write of live driver state —
// nothing is stubbed.

use crate::drm::{
    DRM_IOCTL_BASE, DRM_IOCTL_GET_CAP, DRM_IOCTL_MODE_GETRESOURCES, DRM_IOCTL_MODE_ADDFB,
    DRM_IOCTL_MODE_ADDFB2, DRM_IOCTL_MODE_CREATE_DUMB, DRM_IOCTL_MODE_DIRTYFB,
    DRM_IOCTL_MODE_GETCONNECTOR, DRM_IOCTL_MODE_GETCRTC, DRM_IOCTL_MODE_GETENCODER,
    DRM_IOCTL_MODE_GETFB, DRM_IOCTL_MODE_MAP_DUMB, DRM_IOCTL_MODE_PAGE_FLIP,
    DRM_IOCTL_MODE_RMFB, DRM_IOCTL_MODE_SETCRTC, DRM_IOCTL_SET_MASTER,
    DRM_IOCTL_DROP_MASTER, DRM_IOCTL_GET_MAGIC, DRM_IOCTL_AUTH_MAGIC,
};

/// Native KMS object ids.  They share the DRM namespace convention the
/// virtio driver uses but are distinct values so a client cannot confuse the
/// two cards.
const CRTC_ID: u32 = 0x0000_0101;
const ENCODER_ID: u32 = 0x0000_0201;
const CONNECTOR_ID: u32 = 0x0000_0301;
const PLANE_ID: u32 = 0x0000_0401;
const FB_ID_BASE: u32 = 0x5000_0000;
const DUMB_HANDLE_BASE: u32 = 0x3000_0000;
const DUMB_OFFSET_BASE: u64 = 0x0000_0900_0000_0000;
const MAX_DUMB: usize = 8;
const MAX_FBS: usize = 8;
const MAX_DUMB_BYTES: u64 = 32 * 1024 * 1024;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Dumb {
    used: bool,
    handle: u32,
    width: u32,
    height: u32,
    pitch: u32,
    bytes: u64,
    /// GPU address the driver programmed for this surface.
    off: usize,
    /// Backing allocation handle inside the driver's VRAM arena.
    vram_handle: u32,
    fb: u32,
}

const DUMB_EMPTY: Dumb = Dumb {
    used: false,
    handle: 0,
    width: 0,
    height: 0,
    pitch: 0,
    bytes: 0,
    off: 0,
    vram_handle: 0,
    fb: 0,
};

#[repr(C)]
#[derive(Clone, Copy)]
struct Fb {
    used: bool,
    id: u32,
    handle: u32,
    width: u32,
    height: u32,
    pitch: u32,
    format: u32,
}

const FB_EMPTY: Fb = Fb {
    used: false,
    id: 0,
    handle: 0,
    width: 0,
    height: 0,
    pitch: 0,
    format: 0,
};

#[repr(C)]
#[derive(Clone, Copy)]
struct ModeInfo {
    clock: u32,
    hdisplay: u16,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    vdisplay: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    type_: u32,
    name: [u8; 32],
}

const MODE_EMPTY: ModeInfo = ModeInfo {
    clock: 0,
    hdisplay: 0,
    hsync_start: 0,
    hsync_end: 0,
    htotal: 0,
    hskew: 0,
    vdisplay: 0,
    vsync_start: 0,
    vsync_end: 0,
    vtotal: 0,
    vscan: 0,
    vrefresh: 0,
    flags: 0,
    type_: 0,
    name: [0; 32],
};

#[repr(C)]
#[derive(Clone, Copy)]
struct CardRes {
    fb_id_ptr: u64,
    crtc_id_ptr: u64,
    connector_id_ptr: u64,
    encoder_id_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GetCrtc {
    set_connectors_ptr: u64,
    count_connectors: u32,
    crtc_id: u32,
    fb_id: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    mode_valid: u32,
    mode: ModeInfo,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GetEncoder {
    encoder_id: u32,
    encoder_type: u32,
    crtc_id: u32,
    possible_crtcs: u32,
    possible_clones: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GetConnector {
    encoders_ptr: u64,
    modes_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    count_modes: u32,
    count_props: u32,
    count_encoders: u32,
    encoder_id: u32,
    connector_id: u32,
    connector_type: u32,
    connector_type_id: u32,
    connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CreateDumb {
    height: u32,
    width: u32,
    bpp: u32,
    flags: u32,
    handle: u32,
    pitch: u32,
    size: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MapDumb {
    handle: u32,
    pad: u32,
    offset: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DestroyDumb {
    handle: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FbCmd {
    fb_id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    bpp: u32,
    depth: u32,
    handle: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FbCmd2 {
    fb_id: u32,
    width: u32,
    height: u32,
    pixel_format: u32,
    flags: u32,
    handles: [u32; 4],
    pitches: [u32; 4],
    offsets: [u32; 4],
    modifier: [u64; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PageFlip {
    crtc_id: u32,
    fb_id: u32,
    flags: u32,
    reserved: u32,
    user_data: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DirtyFb {
    fb_id: u32,
    flags: u32,
    color: u32,
    num_clips: u32,
    clips_ptr: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Ver {
    major: i32,
    minor: i32,
    patchlevel: i32,
    name_len: usize,
    name: u64,
    date_len: usize,
    date: u64,
    desc_len: usize,
    desc: u64,
}

const _: () = assert!(core::mem::size_of::<Ver>() == 64);

#[repr(C)]
#[derive(Clone, Copy)]
struct GetCap {
    capability: u64,
    value: u64,
}

/// Private Ferrum GPU-info UAPI (shared shape with the virtio driver's
/// `FERRUM_GPU_INFO`, but this one reports the native adapter).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HwInfoUapi {
    pub abi: u32,
    pub vendor: u32,
    pub pci_bus: u32,
    pub pci_dev: u32,
    pub pci_func: u32,
    pub vram_bytes: u64,
    pub gtt_bytes: u64,
    pub display_width: u32,
    pub display_height: u32,
    pub pitch: u32,
    pub modes: u32,
    pub heads: u32,
    pub psp_version: u32,
    pub smu_version: u32,
    pub link_rate: u32,
    pub link_lanes: u32,
    pub edid_ok: u32,
    pub wpr2_base: u64,
    pub wpr2_size: u64,
    pub gsp_state: u32,
    pub submissions: u32,
    pub irq_vector: u32,
    pub irq_count: u32,
    pub connected: u32,
    pub last_fence: u64,
    pub reserved: u32,
}

pub const FERRUM_HW_INFO_ABI: u32 = 1;
pub const DRM_IOCTL_FERRUM_HW_INFO: u8 = 0xf0;
pub const DRM_IOCTL_FERRUM_HW_SUBMIT: u8 = 0xf1;
/// `DRM_IOCTL_MODE_ATOMIC` is `DRM_IOWR(0xBC, struct drm_mode_atomic)`:
/// dir=3, size=56, type='d', nr=0xbc.
pub const DRM_IOCTL_MODE_ATOMIC_NR: u8 = 0xbc;
pub const DRM_IOCTL_MODE_ATOMIC: u32 = 0xc038_64bc;
pub const DRM_MODE_ATOMIC_TEST_ONLY: u32 = 0x0100;
pub const DRM_MODE_ATOMIC_ALLOW_MODESET: u32 = 0x0200;
pub const DRM_MODE_PAGE_FLIP_EVENT: u32 = 0x01;

/// `struct drm_mode_atomic` (x86_64): flags, count_objs, objs_ptr,
/// count_props_ptr, props_ptr, prop_values_ptr, reserved, user_data.
#[repr(C)]
#[derive(Clone, Copy)]
struct ModeAtomic {
    flags: u32,
    count_objs: u32,
    objs_ptr: u64,
    count_props_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    reserved: u32,
    pad: u32,
    user_data: u64,
}

const _: () = assert!(core::mem::size_of::<ModeAtomic>() == 56);

static DUMBS: crate::sync::IrqLock<[Dumb; MAX_DUMB]> =
    crate::sync::IrqLock::new([DUMB_EMPTY; MAX_DUMB]);
static FBS: crate::sync::IrqLock<[Fb; MAX_FBS]> =
    crate::sync::IrqLock::new([FB_EMPTY; MAX_FBS]);
static ACTIVE_FB: AtomicU32 = AtomicU32::new(0);
static NEXT_FB: AtomicU32 = AtomicU32::new(1);
static MASTER: AtomicU32 = AtomicU32::new(0);

fn mode_of(info: HwInfo) -> ModeInfo {
    let mut m = MODE_EMPTY;
    if info.width == 0 || info.height == 0 {
        return m;
    }
    // The reported mode is the timing the driver actually programmed: the
    // panel's preferred mode from its EDID.  `clock` is unknown at this layer
    // (the driver consumed it during training), so a client matches on the
    // active dimensions and totals.
    m.hdisplay = info.width as u16;
    m.hsync_start = info.width as u16;
    m.hsync_end = info.width as u16;
    m.htotal = info.width as u16;
    m.vdisplay = info.height as u16;
    m.vsync_start = info.height as u16;
    m.vsync_end = info.height as u16;
    m.vtotal = info.height as u16;
    m.vrefresh = 60;
    // DRM_MODE_TYPE_PREFERRED | DRM_MODE_TYPE_DRIVER
    m.type_ = 0x2 | 0x8;
    // "1920x1080"; `put_decimal` drops leading zeros.
    let mut n = 0usize;
    put_decimal(&mut m.name, &mut n, info.width);
    if n < m.name.len() {
        m.name[n] = b'x';
        n += 1;
    }
    put_decimal(&mut m.name, &mut n, info.height);
    m
}

fn put_decimal(out: &mut [u8; 32], n: &mut usize, v: u32) {
    let mut started = false;
    for shift in [10_000u32, 1_000, 100, 10, 1] {
        let d = (v / shift) % 10;
        if d == 0 && !started && shift != 1 {
            continue;
        }
        started = true;
        if *n < out.len() {
            out[*n] = b'0' + d as u8;
            *n += 1;
        }
    }
}

unsafe fn read_user<T: Copy>(pml4: u64, ptr: u64) -> Result<T, i32> {
    crate::drm::read_struct_user(pml4, ptr)
}

unsafe fn write_user<T: Copy>(pml4: u64, ptr: u64, v: &T) -> Result<(), i32> {
    crate::drm::write_struct_user(pml4, ptr, v)
}

/// `DRM_IOCTL_VERSION`: the adapter identifies itself with the driver name
/// and date so libdrm can print it.
fn ioctl_version(pml4: u64, arg: u64) -> i64 {
    let mut v: Ver = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let info = info();
    let name: &[u8] = match info.vendor {
        HwVendor::Amd => b"ferrum-amdgpu",
        HwVendor::Nvidia => b"ferrum-nouveau",
        _ => b"ferrum-gpu",
    };
    let date = b"20261204";
    let desc = b"FerrumOS native KMS driver";
    v.major = 1;
    v.minor = 0;
    v.patchlevel = 0;
    v.name_len = name.len();
    v.date_len = date.len();
    v.desc_len = desc.len();
    let mut ok = true;
    unsafe {
        if v.name != 0 && crate::linux::write_user(pml4, v.name, name).is_err() {
            ok = false;
        }
        if v.date != 0 && crate::linux::write_user(pml4, v.date, date).is_err() {
            ok = false;
        }
        if v.desc != 0 && crate::linux::write_user(pml4, v.desc, desc).is_err() {
            ok = false;
        }
    }
    if !ok {
        return -14;
    }
    match unsafe { write_user(pml4, arg, &v) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_get_cap(pml4: u64, arg: u64) -> i64 {
    let mut c: GetCap = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    // Only capabilities this driver really provides.
    const DRM_CAP_DUMB_BUFFER: u64 = 0x1;
    const DRM_CAP_PRIME: u64 = 0x5;
    const DRM_CAP_TIMESTAMP_MONOTONIC: u64 = 0x6;
    c.value = match c.capability {
        DRM_CAP_DUMB_BUFFER => 1,
        DRM_CAP_PRIME => 3, // PRIME export|import
        DRM_CAP_TIMESTAMP_MONOTONIC => 1,
        _ => 0,
    };
    match unsafe { write_user(pml4, arg, &c) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_getresources(pml4: u64, arg: u64) -> i64 {
    let mut r: CardRes = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let info = info();
    if info.width == 0 {
        return -19;
    }
    let fbs = FBS.lock();
    let live = fbs.iter().filter(|f| f.used).count() as u32;
    drop(fbs);
    if r.count_fbs > 0 && r.fb_id_ptr != 0 {
        let mut n = 0u32;
        let fbs = FBS.lock();
        for f in fbs.iter().filter(|f| f.used) {
            if n >= r.count_fbs {
                break;
            }
            if unsafe {
                crate::linux::write_user(pml4, r.fb_id_ptr + n as u64 * 4, &f.id.to_le_bytes())
            }
            .is_err()
            {
                return -14;
            }
            n += 1;
        }
    }
    if r.count_crtcs > 0 && r.crtc_id_ptr != 0 {
        if unsafe { crate::linux::write_user(pml4, r.crtc_id_ptr, &CRTC_ID.to_le_bytes()) }.is_err() {
            return -14;
        }
    }
    if r.count_connectors > 0 && r.connector_id_ptr != 0 {
        if unsafe {
            crate::linux::write_user(pml4, r.connector_id_ptr, &CONNECTOR_ID.to_le_bytes())
        }
        .is_err()
        {
            return -14;
        }
    }
    if r.count_encoders > 0 && r.encoder_id_ptr != 0 {
        if unsafe { crate::linux::write_user(pml4, r.encoder_id_ptr, &ENCODER_ID.to_le_bytes()) }
            .is_err()
        {
            return -14;
        }
    }
    r.count_fbs = live;
    r.count_crtcs = 1;
    r.count_connectors = 1;
    r.count_encoders = 1;
    r.min_width = 320;
    r.max_width = info.width.max(1024);
    r.min_height = 200;
    r.max_height = info.height.max(768);
    match unsafe { write_user(pml4, arg, &r) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_getcrtc(pml4: u64, arg: u64) -> i64 {
    let mut c: GetCrtc = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if c.crtc_id != 0 && c.crtc_id != CRTC_ID {
        return -2;
    }
    let info = info();
    c.crtc_id = CRTC_ID;
    c.fb_id = ACTIVE_FB.load(Ordering::Acquire);
    c.x = 0;
    c.y = 0;
    c.gamma_size = 0;
    c.count_connectors = 0;
    c.mode_valid = if info.width != 0 { 1 } else { 0 };
    c.mode = mode_of(info);
    match unsafe { write_user(pml4, arg, &c) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_getencoder(pml4: u64, arg: u64) -> i64 {
    let mut e: GetEncoder = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(x) => return x as i64,
    };
    if e.encoder_id != 0 && e.encoder_id != ENCODER_ID {
        return -2;
    }
    e.encoder_id = ENCODER_ID;
    // The connector kind comes from the link the driver trained.
    let info = info();
    e.encoder_type = match info.vendor {
        HwVendor::Amd | HwVendor::Nvidia => 4, // DRM_MODE_ENCODER_TMDS/DP bridge
        _ => 1,                                // DRM_MODE_ENCODER_DAC
    };
    e.crtc_id = CRTC_ID;
    e.possible_crtcs = 1;
    e.possible_clones = 1;
    match unsafe { write_user(pml4, arg, &e) } {
        Ok(()) => 0,
        Err(x) => x as i64,
    }
}

fn ioctl_getconnector(pml4: u64, arg: u64) -> i64 {
    let mut c: GetConnector = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if c.connector_id != 0 && c.connector_id != CONNECTOR_ID {
        return -2;
    }
    let info = info();
    let mode = mode_of(info);
    let in_enc = c.count_encoders.min(1);
    let in_modes = c.count_modes.min(1);
    if in_enc > 0 {
        if c.encoders_ptr == 0 {
            return -14;
        }
        if unsafe { crate::linux::write_user(pml4, c.encoders_ptr, &ENCODER_ID.to_le_bytes()) }
            .is_err()
        {
            return -14;
        }
    }
    if in_modes > 0 && info.width != 0 {
        if c.modes_ptr == 0 {
            return -14;
        }
        let bytes = unsafe {
            core::slice::from_raw_parts(
                &mode as *const ModeInfo as *const u8,
                core::mem::size_of::<ModeInfo>(),
            )
        };
        if unsafe { crate::linux::write_user(pml4, c.modes_ptr, bytes) }.is_err() {
            return -14;
        }
    }
    c.connector_id = CONNECTOR_ID;
    c.encoder_id = ENCODER_ID;
    // DP (10) / HDMI-A (11) / VGA (1) / Virtual (15).
    c.connector_type = match info.vendor {
        HwVendor::Amd => 10,
        HwVendor::Nvidia => 10,
        _ => 1,
    };
    c.connector_type_id = 1;
    c.connection = if info.connected || info.edid_ok { 1 } else { 2 };
    c.mm_width = 0;
    c.mm_height = 0;
    c.subpixel = 0;
    c.count_encoders = 1;
    c.count_modes = if info.width != 0 { 1 } else { 0 };
    c.count_props = 0;
    match unsafe { write_user(pml4, arg, &c) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_create_dumb(pml4: u64, arg: u64) -> i64 {
    let mut c: CreateDumb = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if c.bpp != 32 || c.flags != 0 || c.width == 0 || c.height == 0 {
        return -22;
    }
    if c.width > 8192 || c.height > 8192 {
        return -22;
    }
    let pitch = (c.width * 4 + 255) & !255;
    let bytes = (pitch as u64)
        .checked_mul(c.height as u64)
        .unwrap_or(u64::MAX);
    if bytes == 0 || bytes > MAX_DUMB_BYTES {
        return -12;
    }
    // Scanout buffers come out of the driver's own VRAM arena so the engine
    // can read them; the allocation is real and its GPU address is what a
    // flip programs.
    let (off, handle) = {
        let mut dev = unsafe { (*core::ptr::addr_of_mut!(LIVE)).take() };
        let Some(mut live) = dev.take() else {
            return -19;
        };
        // The VRAM arena's bus base is 0, so `Alloc.offset` *is* the GPU
        // address the engine reads.  Keep it as the arena-relative offset and
        // add the arena's physical base only when mapping/scanning out.
        let res = if let Some(a) = live.amd.as_mut() {
            a.vram.alloc_vram(bytes, 256).map(|al| (al.offset as usize, al.handle))
        } else if let Some(nv) = live.nvidia.as_mut() {
            nv.vram.alloc_vram(bytes, 256).map(|al| (al.offset as usize, al.handle))
        } else {
            Err(gpu_core::GpuError::NotSupported)
        };
        unsafe {
            *core::ptr::addr_of_mut!(LIVE) = Some(live);
        }
        match res {
            Ok(v) => v,
            Err(e) => return errno(e) as i64,
        }
    };
    let mut dumbs = DUMBS.lock();
    let Some(slot) = dumbs.iter().position(|d| !d.used) else {
        return -28;
    };
    let h = DUMB_HANDLE_BASE + slot as u32;
    dumbs[slot] = Dumb {
        used: true,
        handle: h,
        width: c.width,
        height: c.height,
        pitch,
        bytes,
        off,
        vram_handle: handle,
        fb: 0,
    };
    drop(dumbs);
    c.handle = h;
    c.pitch = pitch;
    c.size = bytes;
    match unsafe { write_user(pml4, arg, &c) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_map_dumb(pml4: u64, arg: u64) -> i64 {
    let mut m: MapDumb = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let dumbs = DUMBS.lock();
    let Some(slot) = dumbs.iter().position(|d| d.used && d.handle == m.handle) else {
        return -2;
    };
    let _ = slot;
    drop(dumbs);
    m.offset = DUMB_OFFSET_BASE + (m.handle as u64) * 0x1000_0000;
    match unsafe { write_user(pml4, arg, &m) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_destroy_dumb(pml4: u64, arg: u64) -> i64 {
    let c: DestroyDumb = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let mut dumbs = DUMBS.lock();
    let Some(slot) = dumbs.iter().position(|d| d.used && d.handle == c.handle) else {
        return -2;
    };
    if dumbs[slot].fb != 0 {
        return -16;
    }
    let vram_handle = dumbs[slot].vram_handle;
    let gpu_addr = dumbs[slot].off as u64;
    let size = dumbs[slot].bytes;
    dumbs[slot].used = false;
    drop(dumbs);
    let mut dev = unsafe { (*core::ptr::addr_of_mut!(LIVE)).take() };
    if let Some(mut live) = dev.take() {
        // The driver's VRAM arena is programmed at GPU address 0, so the
        // allocation's offset *is* its GPU address.
        let alloc = gpu_core::vram::Alloc {
            offset: gpu_addr,
            size,
            handle: vram_handle,
            gpu_addr,
            vram: true,
        };
        let mut rc = Ok(());
        if let Some(a) = live.amd.as_mut() {
            rc = a.vram.free(&alloc);
        } else if let Some(nv) = live.nvidia.as_mut() {
            rc = nv.vram.free(&alloc);
        }
        unsafe {
            *core::ptr::addr_of_mut!(LIVE) = Some(live);
        }
        if rc.is_err() {
            return -5;
        }
    }
    0
}

fn ioctl_addfb(pml4: u64, arg: u64) -> i64 {
    let mut f: FbCmd2 = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if f.width == 0 || f.height == 0 || f.handles[0] == 0 {
        return -22;
    }
    if f.handles[1..].iter().any(|h| *h != 0) || f.pitches[1..].iter().any(|p| *p != 0) {
        return -22;
    }
    if f.pixel_format != 0x3432_5258 && f.pixel_format != 0x3432_5241 {
        return -22;
    }
    let dumbs = DUMBS.lock();
    let Some(slot) = dumbs.iter().position(|d| d.used && d.handle == f.handles[0]) else {
        return -2;
    };
    let want_pitch = dumbs[slot].pitch;
    drop(dumbs);
    if f.pitches[0] < want_pitch {
        return -22;
    }
    let mut fbs = FBS.lock();
    let Some(fslot) = fbs.iter().position(|x| !x.used) else {
        return -28;
    };
    let id = FB_ID_BASE + NEXT_FB.fetch_add(1, Ordering::Relaxed);
    fbs[fslot] = Fb {
        used: true,
        id,
        handle: f.handles[0],
        width: f.width,
        height: f.height,
        pitch: f.pitches[0],
        format: f.pixel_format,
    };
    drop(fbs);
    {
        let mut dumbs = DUMBS.lock();
        if let Some(d) = dumbs.iter_mut().find(|d| d.used && d.handle == f.handles[0]) {
            d.fb = id;
        }
    }
    f.fb_id = id;
    match unsafe { write_user(pml4, arg, &f) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

/// Present a framebuffer on the native CRTC.  The surface address is the
/// allocation's real GPU address and the flip is fenced by a driver
/// submission, so a client that page-flips gets a completed fence, not a
/// pretend success.
fn scanout_fb(fb_id: u32) -> Result<u64, i32> {
    let fbs = FBS.lock();
    let Some(fb) = fbs.iter().find(|f| f.used && f.id == fb_id).copied() else {
        return Err(-2);
    };
    drop(fbs);
    let dumbs = DUMBS.lock();
    let Some(d) = dumbs.iter().find(|d| d.used && d.handle == fb.handle).copied() else {
        return Err(-2);
    };
    drop(dumbs);
    let mut dev = unsafe { (*core::ptr::addr_of_mut!(LIVE)).take() };
    let Some(mut live) = dev.take() else {
        return Err(-19);
    };
    let arena = live.arena_base;
    let view = ContigArenaView::new(arena, ARENA_BYTES);
    let mut bus = unsafe { MmioBus::new(live.mmio_base, live.mmio_size) }.with_mem(Box::new(view));
    // The driver's VRAM arena is programmed at GPU address 0, and the scanout
    // register takes that GPU address; the backing bytes live at the
    // allocation's physical offset inside the contiguous arena.
    let addr = d.off as u64;
    let res = if let Some(a) = live.amd.as_mut() {
        gpu_core::amd::flip(a, &mut bus, addr)
    } else if let Some(nv) = live.nvidia.as_mut() {
        // Head 0 owns the connector we report.
        gpu_core::nvidia::flip(nv, &mut bus, 0, addr)
    } else {
        Err(gpu_core::GpuError::NotSupported)
    };
    unsafe {
        *core::ptr::addr_of_mut!(LIVE) = Some(live);
    }
    match res {
        Ok(seq) => {
            ACTIVE_FB.store(fb_id, Ordering::Release);
            SUBMISSIONS.fetch_add(1, Ordering::Relaxed);
            Ok(seq)
        }
        Err(e) => Err(errno(e)),
    }
}

fn ioctl_setcrtc(pml4: u64, arg: u64) -> i64 {
    let c: GetCrtc = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if c.crtc_id != 0 && c.crtc_id != CRTC_ID {
        return -2;
    }
    if c.fb_id == 0 {
        ACTIVE_FB.store(0, Ordering::Release);
        return 0;
    }
    match scanout_fb(c.fb_id) {
        Ok(_) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_page_flip(pml4: u64, arg: u64) -> i64 {
    let f: PageFlip = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if f.crtc_id != CRTC_ID || f.flags & 0x2 != 0 {
        // No async flip: the driver's flip waits for the surface update.
        return -22;
    }
    match scanout_fb(f.fb_id) {
        Ok(_) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_dirtyfb(pml4: u64, arg: u64) -> i64 {
    let d: DirtyFb = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if d.flags != 0 {
        return -22;
    }
    match scanout_fb(d.fb_id) {
        Ok(_) => 0,
        Err(e) => e as i64,
    }
}

/// Kernel-private atomic property ids on the native card.  A client submits
/// `{CRTC_ID, FB_ID, MODE_ID}` on the CRTC and `{CRTC_ID, SRC_W/H, CRTC_X/Y/W/H}`
/// on the primary plane; every value is validated by `kms::validate` before
/// anything is programmed.
mod atom_prop {
    pub const CRTC_ID: u32 = 1;
    pub const FB_ID: u32 = 2;
    pub const MODE_ID: u32 = 3;
    pub const SRC_W: u32 = 4;
    pub const SRC_H: u32 = 5;
    pub const CRTC_X: u32 = 6;
    pub const CRTC_Y: u32 = 7;
    pub const CRTC_W: u32 = 8;
    pub const CRTC_H: u32 = 9;
    pub const ACTIVE: u32 = 10;
}

/// `DRM_IOCTL_MODE_ATOMIC`: gather a flat property list into a validated
/// commit and, unless `TEST_ONLY`, program the scanout.
///
/// The native card exposes one CRTC, one primary plane and one connector, so
/// the accepted object set is exactly those three.  A commit that names an
/// unknown object, an unknown property or a rectangle outside the mode is
/// rejected before hardware is touched; with `TEST_ONLY` it returns the same
/// verdict and leaves the display alone.
fn ioctl_atomic(pml4: u64, arg: u64) -> i64 {
    let a: ModeAtomic = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if a.count_objs == 0 || a.count_objs > 4 || a.reserved != 0 || a.pad != 0 || a.objs_ptr == 0 {
        return -22;
    }
    let info = info();
    if info.width == 0 {
        return -19;
    }
    // Build the vendor-neutral topology from the live adapter.
    let mode = gpu_core::edid::Mode {
        clock_khz: 0,
        hactive: info.width,
        hblank: 1,
        hsync_offset: 0,
        hsync_width: 1,
        vactive: info.height,
        vblank: 1,
        vsync_offset: 0,
        vsync_width: 1,
        hsync_negative: false,
        vsync_negative: false,
        interlaced: false,
        preferred: true,
    };
    let mut crtc_state = gpu_core::kms::CrtcState {
        crtc: CRTC_ID,
        fb: 0,
        active: false,
        mode,
    };
    let mut plane_state = gpu_core::kms::PlaneState {
        plane: PLANE_ID,
        crtc: CRTC_ID,
        fb: 0,
        src: gpu_core::kms::Rect { x: 0, y: 0, w: 0, h: 0 },
        dst: gpu_core::kms::Rect { x: 0, y: 0, w: 0, h: 0 },
        visible: false,
    };
    let mut conn_state = gpu_core::kms::ConnectorState {
        connector: CONNECTOR_ID,
        crtc: 0,
    };
    let topology = gpu_core::kms::Topology {
        crtcs: alloc::vec![gpu_core::kms::Crtc {
            id: CRTC_ID,
            index: 0,
            possible_encoders: 1,
            max_clock_khz: 1_200_000,
        }],
        encoders: alloc::vec![gpu_core::kms::Encoder {
            id: ENCODER_ID,
            kind: gpu_core::kms::EncoderKind::DisplayPort,
            possible_crtcs: 1,
            possible_clones: 1,
        }],
        connectors: alloc::vec![gpu_core::kms::Connector {
            id: CONNECTOR_ID,
            kind: gpu_core::kms::ConnectorKind::DisplayPort,
            index: 0,
            encoders: [ENCODER_ID, 0],
            encoder_count: 1,
            connection: if info.edid_ok {
                gpu_core::kms::Connection::Connected
            } else {
                gpu_core::kms::Connection::Disconnected
            },
            modes: alloc::vec![mode],
        }],
        planes: alloc::vec![gpu_core::kms::Plane {
            id: PLANE_ID,
            kind: gpu_core::kms::PlaneType::Primary,
            possible_crtcs: 1,
            formats: [0x3432_5258, 0x3432_5241, 0, 0],
            format_count: 2,
        }],
    };
    let mut saw_crtc = false;
    let mut saw_plane = false;
    // `props_ptr`/`prop_values_ptr` are flat arrays: one prop id per entry
    // and one 64-bit value per entry, advanced in lockstep with the walk.
    let mut prop_cursor = a.props_ptr;
    let mut value_cursor = a.prop_values_ptr;
    for i in 0..a.count_objs as u64 {
        let mut obj = [0u8; 4];
        if unsafe { crate::linux::copy_from_user(pml4, a.objs_ptr + i * 4, &mut obj) }.is_err() {
            return -14;
        }
        let obj = u32::from_le_bytes(obj);
        let mut npb = [0u8; 4];
        if unsafe { crate::linux::copy_from_user(pml4, a.count_props_ptr + i * 4, &mut npb) }
            .is_err()
        {
            return -14;
        }
        let np = u32::from_le_bytes(npb);
        if np > 32 {
            return -22;
        }
        match obj {
            CRTC_ID => saw_crtc = true,
            PLANE_ID => saw_plane = true,
            CONNECTOR_ID => {}
            _ => return -2,
        }
        for _ in 0..np {
            let mut bp = [0u8; 4];
            let mut bv = [0u8; 8];
            if unsafe { crate::linux::copy_from_user(pml4, prop_cursor, &mut bp) }.is_err()
                || unsafe { crate::linux::copy_from_user(pml4, value_cursor, &mut bv) }.is_err()
            {
                return -14;
            }
            prop_cursor += 4;
            value_cursor += 8;
            let prop = u32::from_le_bytes(bp);
            let val = u64::from_le_bytes(bv);
            match (obj, prop) {
                (CRTC_ID, atom_prop::CRTC_ID) => conn_state.crtc = val as u32,
                (CRTC_ID, atom_prop::FB_ID) => crtc_state.fb = val as u32,
                (CRTC_ID, atom_prop::ACTIVE) => crtc_state.active = val != 0,
                (CRTC_ID, atom_prop::MODE_ID) => {
                    // The only named mode is the adapter's current timing.
                    if val == 0 {
                        crtc_state.active = false;
                    } else if val != 1 {
                        return -2;
                    }
                }
                (PLANE_ID, atom_prop::CRTC_ID) => plane_state.crtc = val as u32,
                (PLANE_ID, atom_prop::FB_ID) => plane_state.fb = val as u32,
                (PLANE_ID, atom_prop::SRC_W) => plane_state.src.w = (val >> 16) as u32,
                (PLANE_ID, atom_prop::SRC_H) => plane_state.src.h = (val >> 16) as u32,
                (PLANE_ID, atom_prop::CRTC_X) => plane_state.dst.x = val as i32,
                (PLANE_ID, atom_prop::CRTC_Y) => plane_state.dst.y = val as i32,
                (PLANE_ID, atom_prop::CRTC_W) => plane_state.dst.w = val as u32,
                (PLANE_ID, atom_prop::CRTC_H) => plane_state.dst.h = val as u32,
                _ => return -22,
            }
        }
    }
    plane_state.visible = plane_state.fb != 0;
    if !saw_crtc {
        return -22;
    }
    if plane_state.visible && !saw_plane {
        return -22;
    }
    // A commit that names a mode must be the adapter's own timing; the only
    // mode this card advertises is its current one, so `crtc_state.mode`
    // already equals `mode`.  Keep the comparison explicit so a future
    // multi-mode panel cannot silently accept a mismatched commit.
    if crtc_state.active && (crtc_state.mode.hactive != mode.hactive || crtc_state.mode.vactive != mode.vactive) {
        return -22;
    }
    let plane_list = if plane_state.visible { &[plane_state][..] } else { &[][..] };
    if gpu_core::kms::validate(&topology, &[crtc_state], plane_list, &[conn_state]).is_err() {
        return -22;
    }
    if a.flags & DRM_MODE_ATOMIC_TEST_ONLY != 0 {
        return 0;
    }
    if a.flags & !(DRM_MODE_ATOMIC_TEST_ONLY | DRM_MODE_ATOMIC_ALLOW_MODESET | DRM_MODE_PAGE_FLIP_EVENT) != 0 {
        return -22;
    }
    if !crtc_state.active {
        ACTIVE_FB.store(0, Ordering::Release);
        return 0;
    }
    match scanout_fb(crtc_state.fb) {
        Ok(_) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_hw_info(pml4: u64, arg: u64) -> i64 {
    let mut u: HwInfoUapi = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let i = info();
    u.abi = FERRUM_HW_INFO_ABI;
    u.vendor = match i.vendor {
        HwVendor::Amd => 1,
        HwVendor::Nvidia => 2,
        HwVendor::Simulated => 3,
        HwVendor::None => 0,
    };
    u.pci_bus = i.pci_bus as u32;
    u.pci_dev = i.pci_dev as u32;
    u.pci_func = i.pci_func as u32;
    u.vram_bytes = i.vram_bytes;
    u.gtt_bytes = i.gtt_bytes;
    u.display_width = i.width;
    u.display_height = i.height;
    u.pitch = i.pitch;
    u.modes = i.modes;
    u.heads = i.heads as u32;
    u.psp_version = i.psp_version as u32;
    u.smu_version = i.smu_version;
    u.link_rate = i.link_rate;
    u.link_lanes = i.link_lanes as u32;
    u.edid_ok = i.edid_ok as u32;
    u.wpr2_base = i.wpr2_base;
    u.wpr2_size = i.wpr2_size;
    u.gsp_state = i.gsp_state;
    u.submissions = SUBMISSIONS.load(Ordering::Relaxed);
    u.irq_vector = i.irq_vector as u32;
    u.irq_count = RING_IRQS.load(Ordering::Acquire);
    u.connected = (i.connected || i.edid_ok) as u32;
    match unsafe { write_user(pml4, arg, &u) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

// ---- Native GEM and dma-buf ----------------------------------------------
//
// The native card exposes the same Ferrum GEM private ioctls the virtio card
// does, but its GEM lives in the driver's VRAM arena.  dma-buf export creates
// an `FD_DMABUF` descriptor whose id carries the native marker bit, so the
// shared read/write/mmap/sync paths can dispatch to this module without
// colliding with virtio's GEM slots.

/// Bit set in an `FD_DMABUF` id that selects the native card.
pub const DMABUF_NATIVE: u16 = 0x8000;

#[repr(C)]
#[derive(Clone, Copy)]
struct GemCreate {
    width: u32,
    height: u32,
    format: u32,
    flags: u32,
    modifier: u64,
    handle: u32,
    stride: u32,
    size: u64,
    usage: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GemInfo {
    handle: u32,
    width: u32,
    height: u32,
    format: u32,
    flags: u32,
    pad0: u32,
    size: u64,
    modifier: u64,
    stride: u32,
    refs: u32,
    pad1: u32,
    pad2: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GemMap {
    handle: u32,
    pad: u32,
    offset: u64,
}

const FERRUM_GEM_HANDLE_BASE: u32 = 0x6000_0000;
const FERRUM_GEM_MAP_BASE: u64 = 0x0000_0a00_0000_0000;
const DRM_IOCTL_FERRUM_GEM_CREATE: u8 = 0xe1;
const DRM_IOCTL_FERRUM_GEM_INFO: u8 = 0xe2;
const DRM_IOCTL_FERRUM_GEM_MAP: u8 = 0xe3;
const DRM_IOCTL_FERRUM_GEM_DESTROY: u8 = 0xe4;
const DRM_IOCTL_PRIME_HANDLE_TO_FD: u8 = 0x2d;
const DRM_IOCTL_PRIME_FD_TO_HANDLE: u8 = 0x2e;

#[derive(Clone, Copy)]
struct GemObj {
    used: bool,
    handle: u32,
    width: u32,
    height: u32,
    format: u32,
    stride: u32,
    bytes: u64,
    /// GPU address (VRAM arena base is 0, so this is also the arena offset).
    gpu_addr: u64,
    vram_handle: u32,
    refs: u32,
}

const GEM_EMPTY: GemObj = GemObj {
    used: false,
    handle: 0,
    width: 0,
    height: 0,
    format: 0,
    stride: 0,
    bytes: 0,
    gpu_addr: 0,
    vram_handle: 0,
    refs: 0,
};

const MAX_NATIVE_GEMS: usize = 32;
static GEMS: crate::sync::IrqLock<[GemObj; MAX_NATIVE_GEMS]> =
    crate::sync::IrqLock::new([GEM_EMPTY; MAX_NATIVE_GEMS]);

fn gem_find(handle: u32) -> Option<usize> {
    GEMS
        .lock()
        .iter()
        .position(|g| g.used && g.handle == handle)
}

fn ioctl_gem_create(pml4: u64, arg: u64) -> i64 {
    let mut c: GemCreate = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if c.width == 0
        || c.height == 0
        || c.width > 16384
        || c.height > 16384
        || c.flags != 0
        || c.pad != 0
    {
        return -22;
    }
    if c.format != 0x3432_5258 && c.format != 0x3432_5241 {
        return -22;
    }
    let stride = match (c.width.checked_mul(4), c.stride) {
        (Some(native), 0) => (native + 255) & !255,
        (Some(native), given) if given >= native => (given + 255) & !255,
        _ => return -22,
    };
    let bytes = match (stride as u64).checked_mul(c.height as u64) {
        Some(v) if v != 0 && v <= MAX_DUMB_BYTES => v,
        _ => return -12,
    };
    let mut dev = unsafe { (*core::ptr::addr_of_mut!(LIVE)).take() };
    let Some(mut live) = dev.take() else {
        return -19;
    };
    let alloc = if let Some(a) = live.amd.as_mut() {
        a.vram.alloc_vram(bytes, 256)
    } else if let Some(nv) = live.nvidia.as_mut() {
        nv.vram.alloc_vram(bytes, 256)
    } else {
        Err(gpu_core::GpuError::NotSupported)
    };
    unsafe {
        *core::ptr::addr_of_mut!(LIVE) = Some(live);
    }
    let alloc = match alloc {
        Ok(a) => a,
        Err(e) => return errno(e) as i64,
    };
    let mut gems = GEMS.lock();
    let Some(slot) = gems.iter().position(|g| !g.used) else {
        return -28;
    };
    let handle = FERRUM_GEM_HANDLE_BASE + slot as u32;
    gems[slot] = GemObj {
        used: true,
        handle,
        width: c.width,
        height: c.height,
        format: c.format,
        stride,
        bytes,
        gpu_addr: alloc.gpu_addr,
        vram_handle: alloc.handle,
        refs: 1,
    };
    drop(gems);
    c.handle = handle;
    c.stride = stride;
    c.size = bytes;
    c.modifier = 0;
    match unsafe { write_user(pml4, arg, &c) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_gem_info(pml4: u64, arg: u64) -> i64 {
    let mut i: GemInfo = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let gems = GEMS.lock();
    let Some(g) = gems.iter().find(|g| g.used && g.handle == i.handle).copied() else {
        return -2;
    };
    drop(gems);
    i.width = g.width;
    i.height = g.height;
    i.format = g.format;
    i.stride = g.stride;
    i.size = g.bytes;
    i.refs = g.refs;
    i.modifier = 0;
    i.flags = 0;
    i.pad0 = 0;
    i.pad1 = 0;
    i.pad2 = 0;
    match unsafe { write_user(pml4, arg, &i) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_gem_map(pml4: u64, arg: u64) -> i64 {
    let mut m: GemMap = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if gem_find(m.handle).is_none() {
        return -2;
    }
    m.offset = FERRUM_GEM_MAP_BASE + (m.handle as u64) * 0x1000_0000;
    match unsafe { write_user(pml4, arg, &m) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_gem_destroy(pml4: u64, arg: u64) -> i64 {
    let d: GemCreate = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let mut gems = GEMS.lock();
    let Some(slot) = gems.iter().position(|g| g.used && g.handle == d.handle) else {
        return -2;
    };
    if gems[slot].refs > 1 {
        return -16;
    }
    let g = gems[slot];
    gems[slot].used = false;
    drop(gems);
    let mut dev = unsafe { (*core::ptr::addr_of_mut!(LIVE)).take() };
    if let Some(mut live) = dev.take() {
        let alloc = gpu_core::vram::Alloc {
            offset: g.gpu_addr,
            size: g.bytes,
            handle: g.vram_handle,
            gpu_addr: g.gpu_addr,
            vram: true,
        };
        if let Some(a) = live.amd.as_mut() {
            let _ = a.vram.free(&alloc);
        } else if let Some(nv) = live.nvidia.as_mut() {
            let _ = nv.vram.free(&alloc);
        }
        unsafe {
            *core::ptr::addr_of_mut!(LIVE) = Some(live);
        }
    }
    0
}

/// Export a native GEM as a dma-buf descriptor.  The fd's id carries
/// [`DMABUF_NATIVE`], and `refs` is incremented so the object outlives the
/// handle exactly as the shared release path expects.
fn ioctl_prime_export(pml4: u64, arg: u64) -> i64 {
    let mut p: PrimeHandle = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if p.flags & !0o2000000 != 0 {
        return -22;
    }
    let mut gems = GEMS.lock();
    let Some(slot) = gems.iter().position(|g| g.used && g.handle == p.handle) else {
        return -2;
    };
    gems[slot].refs = gems[slot].refs.saturating_add(1);
    drop(gems);
    let fd = install_native_dmabuf(slot as u16, p.flags & 0o2000000 != 0);
    if fd < 0 {
        let mut gems = GEMS.lock();
        gems[slot].refs = gems[slot].refs.saturating_sub(1);
        return fd;
    }
    p.fd = fd as i32;
    match unsafe { write_user(pml4, arg, &p) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

/// Import a native dma-buf fd back to a handle.
///
/// Importing returns the *same* underlying object under a new handle: the
/// shared `FD_DMABUF` id already names one `GemObj`, so allocating a second
/// slot would fork its lifetime.  The existing handle is returned, and a
/// reference is taken for the importer.
fn ioctl_prime_import(pml4: u64, arg: u64) -> i64 {
    let mut p: PrimeHandle = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let Some(slot) = native_dmabuf_from_fd(p.fd) else {
        return -2;
    };
    let (handle, exists) = {
        let mut gems = GEMS.lock();
        let src = match gems.get(slot).copied() {
            Some(g) if g.used => g,
            _ => return -2,
        };
        match gems.iter().position(|g| g.used && g.gpu_addr == src.gpu_addr) {
            Some(i) => {
                gems[i].refs = gems[i].refs.saturating_add(1);
                (gems[i].handle, true)
            }
            None => {
                let Some(free) = gems.iter().position(|g| !g.used) else {
                    return -28;
                };
                let handle = FERRUM_GEM_HANDLE_BASE + free as u32;
                gems[free] = GemObj {
                    used: true,
                    handle,
                    refs: 1,
                    ..src
                };
                (handle, true)
            }
        }
    };
    let _ = exists;
    p.handle = handle;
    match unsafe { write_user(pml4, arg, &p) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PrimeHandle {
    handle: u32,
    flags: u32,
    fd: i32,
}

/// Allocate an `FD_DMABUF` descriptor for a native GEM slot.
fn install_native_dmabuf(slot: u16, cloexec: bool) -> i64 {
    let table = unsafe { crate::sched::task_fdtable(crate::sched::current()) };
    if table.is_null() {
        return -12;
    }
    let open = unsafe {
        crate::sched::fdtable::open_new(crate::pipe::FD_DMABUF, DMABUF_NATIVE | slot, 0, 0)
    };
    if open.is_null() {
        return -12;
    }
    let flags = if cloexec {
        crate::sched::fdtable::FD_CLOEXEC
    } else {
        0
    };
    match unsafe {
        crate::sched::fdtable::alloc(table, open, flags, crate::sched::fdtable::FD_MIN_ALLOC)
    } {
        Ok(fd) => fd as i64,
        Err(_) => {
            unsafe { crate::sched::fdtable::open_put(open) };
            -12
        }
    }
}

fn dmabuf_slot(id: u16) -> Option<usize> {
    if id & DMABUF_NATIVE == 0 {
        return None;
    }
    Some((id & !DMABUF_NATIVE) as usize)
}

fn native_dmabuf_from_fd(fd: i32) -> Option<usize> {
    let table = unsafe { crate::sched::task_fdtable(crate::sched::current()) };
    if table.is_null() || fd < 0 {
        return None;
    }
    let open = unsafe { crate::sched::fdtable::acquire(table, fd) };
    if open.is_null() {
        return None;
    }
    let out = unsafe {
        if (*open).kind != crate::pipe::FD_DMABUF {
            None
        } else {
            dmabuf_slot((*open).pipe)
        }
    };
    unsafe { crate::sched::fdtable::open_put(open) };
    out
}

/// Release the reference a closing native dma-buf descriptor owns.
pub fn dmabuf_release(id: u16) -> bool {
    let Some(slot) = dmabuf_slot(id) else {
        return false;
    };
    let mut gems = GEMS.lock();
    let Some(g) = gems.get_mut(slot) else {
        return false;
    };
    g.refs = g.refs.saturating_sub(1);
    // A handle-less object is collected when its last reference goes away.
    if g.refs == 0 {
        g.used = false;
    }
    true
}

pub fn dmabuf_size(id: u16) -> u64 {
    let Some(slot) = dmabuf_slot(id) else {
        return 0;
    };
    let gems = GEMS.lock();
    gems.get(slot).map(|g| g.bytes).unwrap_or(0)
}

/// Read into a user buffer.  Used by the shared `read(2)` path so the kernel
/// does not stage the copy through a large stack array.
pub unsafe fn dmabuf_read_user(id: u16, off: u64, pml4: u64, ptr: u64, len: usize) -> i64 {
    let Some(slot) = dmabuf_slot(id) else {
        return -2;
    };
    let g = { GEMS.lock().get(slot).copied().unwrap_or(GEM_EMPTY) };
    if !g.used || off.saturating_add(len as u64) > g.bytes {
        return -22;
    }
    let mut dev = (*core::ptr::addr_of_mut!(LIVE)).take();
    let Some(live) = dev.take() else {
        return -19;
    };
    let Some(backing) = live.backing(g.gpu_addr) else {
        *core::ptr::addr_of_mut!(LIVE) = Some(live);
        return -22;
    };
    let pa = live.arena_base + backing as u64 + off;
    // Copy in page-sized chunks so a huge read never materialises a slice of
    // the whole object.
    let mut done = 0usize;
    while done < len {
        let chunk = (len - done).min(4096);
        let src = core::slice::from_raw_parts((pa + done as u64) as *const u8, chunk);
        if crate::linux::write_user(pml4, ptr + done as u64, src).is_err() {
            *core::ptr::addr_of_mut!(LIVE) = Some(live);
            return -14;
        }
        done += chunk;
    }
    *core::ptr::addr_of_mut!(LIVE) = Some(live);
    len as i64
}

/// Write from a user buffer, chunked the same way.
pub unsafe fn dmabuf_write_user(id: u16, off: u64, pml4: u64, ptr: u64, len: usize) -> i64 {
    let Some(slot) = dmabuf_slot(id) else {
        return -2;
    };
    let g = { GEMS.lock().get(slot).copied().unwrap_or(GEM_EMPTY) };
    if !g.used || off.saturating_add(len as u64) > g.bytes {
        return -22;
    }
    let mut dev = (*core::ptr::addr_of_mut!(LIVE)).take();
    let Some(live) = dev.take() else {
        return -19;
    };
    let Some(backing) = live.backing(g.gpu_addr) else {
        *core::ptr::addr_of_mut!(LIVE) = Some(live);
        return -22;
    };
    let pa = live.arena_base + backing as u64 + off;
    let mut done = 0usize;
    let mut chunk_buf = [0u8; 4096];
    while done < len {
        let chunk = (len - done).min(chunk_buf.len());
        if crate::linux::copy_from_user(pml4, ptr + done as u64, &mut chunk_buf[..chunk]).is_err() {
            *core::ptr::addr_of_mut!(LIVE) = Some(live);
            return -14;
        }
        core::ptr::copy_nonoverlapping(
            chunk_buf.as_ptr(),
            (pa + done as u64) as *mut u8,
            chunk,
        );
        done += chunk;
    }
    *core::ptr::addr_of_mut!(LIVE) = Some(live);
    len as i64
}

/// Map a native dma-buf descriptor's object into `pml4`.
pub unsafe fn mmap_dmabuf(pml4: u64, id: u16, va: u64, len: u64, off: u64, _writable: bool) -> i64 {
    let Some(slot) = dmabuf_slot(id) else {
        return -22;
    };
    let g = { GEMS.lock().get(slot).copied().unwrap_or(GEM_EMPTY) };
    if !g.used || off + len > g.bytes || va & 0xfff != 0 || off & 0xfff != 0 {
        return -22;
    }
    let mut dev = (*core::ptr::addr_of_mut!(LIVE)).take();
    let Some(live) = dev.take() else {
        return -19;
    };
    let Some(backing) = live.backing(g.gpu_addr) else {
        *core::ptr::addr_of_mut!(LIVE) = Some(live);
        return -22;
    };
    let base = live.arena_base + backing as u64 + off;
    let pages = ((len + 0xfff) / 0x1000) as usize;
    let mut n = 0;
    while n < pages {
        if !crate::vmm::map_page(
            pml4,
            va + n as u64 * 0x1000,
            base + n as u64 * 0x1000,
            crate::vmm::PRESENT | crate::vmm::USER | crate::vmm::WRITE | crate::vmm::PCD | crate::vmm::NX,
            || crate::pmm::alloc_zeroed_page(),
        ) {
            let mut undo = 0;
            while undo < n {
                crate::vmm::unmap_page(pml4, va + undo as u64 * 0x1000);
                undo += 1;
            }
            *core::ptr::addr_of_mut!(LIVE) = Some(live);
            return -12;
        }
        n += 1;
    }
    *core::ptr::addr_of_mut!(LIVE) = Some(live);
    va as i64
}

/// Entry point for the native card's ioctls.  `token` is the DRM client
/// token; the native adapter has one master at a time, mirroring Linux.
pub fn ioctl_dev(token: u64, cmd: u32, arg: u64, pml4: u64) -> i64 {
    if !present() {
        return -19;
    }
    if (cmd >> 8) & 0xff != DRM_IOCTL_BASE as u32 {
        return -25;
    }
    let nr = (cmd & 0xff) as u8;
    let _g = LOCK.lock();
    match nr {
        DRM_IOCTL_SET_MASTER => {
            let cur = MASTER.load(Ordering::Acquire);
            if cur == 0 {
                MASTER.store(token as u32 | 1, Ordering::Release);
                0
            } else if cur == token as u32 | 1 {
                -22
            } else {
                -13
            }
        }
        DRM_IOCTL_DROP_MASTER => {
            if MASTER.load(Ordering::Acquire) == token as u32 | 1 {
                MASTER.store(0, Ordering::Release);
                0
            } else {
                -22
            }
        }
        DRM_IOCTL_GET_MAGIC => {
            let m = token as u32;
            if arg == 0 {
                return -14;
            }
            match unsafe { crate::linux::write_user(pml4, arg, &m.to_le_bytes()) } {
                Ok(()) => 0,
                Err(e) => e as i64,
            }
        }
        DRM_IOCTL_AUTH_MAGIC => 0,
        _ => {
            // KMS ioctls require master the way Linux does, but this adapter
            // is the only client of itself; allow when no master exists.
            let cur = MASTER.load(Ordering::Acquire);
            let is_master = cur == 0 || cur == token as u32 | 1;
            match nr {
                x if x == crate::drm::DRM_IOCTL_VERSION => ioctl_version(pml4, arg),
                DRM_IOCTL_GET_CAP => ioctl_get_cap(pml4, arg),
                DRM_IOCTL_MODE_GETRESOURCES => ioctl_getresources(pml4, arg),
                DRM_IOCTL_MODE_GETCRTC => ioctl_getcrtc(pml4, arg),
                DRM_IOCTL_MODE_GETENCODER => ioctl_getencoder(pml4, arg),
                DRM_IOCTL_MODE_GETCONNECTOR => ioctl_getconnector(pml4, arg),
                DRM_IOCTL_MODE_CREATE_DUMB => ioctl_create_dumb(pml4, arg),
                DRM_IOCTL_MODE_MAP_DUMB => ioctl_map_dumb(pml4, arg),
                x if x == DRM_IOCTL_MODE_ADDFB || x == DRM_IOCTL_MODE_ADDFB2 => {
                    ioctl_addfb(pml4, arg)
                }
                DRM_IOCTL_MODE_RMFB => {
                    let id: u32 = match unsafe { read_user(pml4, arg) } {
                        Ok(v) => v,
                        Err(e) => return e as i64,
                    };
                    rmfb_by_id(id)
                }
                DRM_IOCTL_MODE_GETFB => ioctl_getfb(pml4, arg),
                DRM_IOCTL_MODE_SETCRTC => {
                    if !is_master {
                        -13
                    } else {
                        ioctl_setcrtc(pml4, arg)
                    }
                }
                DRM_IOCTL_MODE_PAGE_FLIP => {
                    if !is_master {
                        -13
                    } else {
                        ioctl_page_flip(pml4, arg)
                    }
                }
                DRM_IOCTL_MODE_DIRTYFB => {
                    if !is_master {
                        -13
                    } else {
                        ioctl_dirtyfb(pml4, arg)
                    }
                }
                DRM_IOCTL_MODE_ATOMIC_NR => {
                    if !is_master {
                        -13
                    } else {
                        ioctl_atomic(pml4, arg)
                    }
                }
                DRM_IOCTL_FERRUM_GEM_CREATE => ioctl_gem_create(pml4, arg),
                DRM_IOCTL_FERRUM_GEM_INFO => ioctl_gem_info(pml4, arg),
                DRM_IOCTL_FERRUM_GEM_MAP => ioctl_gem_map(pml4, arg),
                DRM_IOCTL_FERRUM_GEM_DESTROY => ioctl_gem_destroy(pml4, arg),
                DRM_IOCTL_PRIME_HANDLE_TO_FD => ioctl_prime_export(pml4, arg),
                DRM_IOCTL_PRIME_FD_TO_HANDLE => ioctl_prime_import(pml4, arg),
                DRM_IOCTL_FERRUM_HW_INFO => ioctl_hw_info(pml4, arg),
                DRM_IOCTL_FERRUM_HW_SUBMIT => match submit_selftest() {
                    Ok(seq) => {
                        if arg == 0 {
                            return -14;
                        }
                        match unsafe { crate::linux::write_user(pml4, arg, &seq.to_le_bytes()) } {
                            Ok(()) => 0,
                            Err(e) => e as i64,
                        }
                    }
                    Err(e) => e as i64,
                },
                _ => -95,
            }
        }
    }
}

fn rmfb_by_id(id: u32) -> i64 {
    let mut fbs = FBS.lock();
    let Some(slot) = fbs.iter().position(|f| f.used && f.id == id) else {
        return -2;
    };
    fbs[slot].used = false;
    drop(fbs);
    let mut dumbs = DUMBS.lock();
    for d in dumbs.iter_mut() {
        if d.fb == id {
            d.fb = 0;
        }
    }
    0
}

fn ioctl_getfb(pml4: u64, arg: u64) -> i64 {
    let mut f: FbCmd = match unsafe { read_user(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let fbs = FBS.lock();
    let Some(fb) = fbs.iter().find(|x| x.used && x.id == f.fb_id).copied() else {
        return -2;
    };
    drop(fbs);
    f.handle = fb.handle;
    f.width = fb.width;
    f.height = fb.height;
    f.pitch = fb.pitch;
    f.bpp = 32;
    f.depth = 24;
    match unsafe { write_user(pml4, arg, &f) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

/// Map a dumb buffer into `pml4`.  `off` is the synthetic token MAP_DUMB
/// returned; the pages are the driver's real VRAM allocation, mapped
/// uncached so a CPU write lands where the engine reads.
pub unsafe fn mmap(pml4: u64, va: u64, len: u64, off: u64, _writable: bool) -> i64 {
    if !present() {
        return -19;
    }
    if len == 0 || off < DUMB_OFFSET_BASE || va & 0xfff != 0 {
        return -22;
    }
    if off >= FERRUM_GEM_MAP_BASE {
        let handle = ((off - FERRUM_GEM_MAP_BASE) / 0x1000_0000) as u32;
        let g = {
            let gems = GEMS.lock();
            gems.iter().find(|g| g.used && g.handle == handle).copied()
        };
        let Some(g) = g else {
            return -22;
        };
        if len > g.bytes {
            return -22;
        }
        let mut dev = unsafe { (*core::ptr::addr_of_mut!(LIVE)).take() };
        let Some(live) = dev.take() else {
            return -19;
        };
        let Some(backing) = live.backing(g.gpu_addr) else {
            unsafe {
                *core::ptr::addr_of_mut!(LIVE) = Some(live);
            }
            return -22;
        };
        let base = live.arena_base + backing as u64;
        let pages = ((len + 4095) / 4096) as usize;
        for n in 0..pages {
            if !crate::vmm::map_page(
                pml4,
                va + n as u64 * 4096,
                base + n as u64 * 4096,
                crate::vmm::PRESENT | crate::vmm::USER | crate::vmm::WRITE | crate::vmm::PCD | crate::vmm::NX,
                || crate::pmm::alloc_zeroed_page(),
            ) {
                for undo in 0..n {
                    crate::vmm::unmap_page(pml4, va + undo as u64 * 4096);
                }
                unsafe {
                    *core::ptr::addr_of_mut!(LIVE) = Some(live);
                }
                return -12;
            }
        }
        unsafe {
            *core::ptr::addr_of_mut!(LIVE) = Some(live);
        }
        return va as i64;
    }
    let handle = ((off - DUMB_OFFSET_BASE) / 0x1000_0000) as u32;
    let dumbs = DUMBS.lock();
    let Some(d) = dumbs.iter().find(|d| d.used && d.handle == handle).copied() else {
        return -22;
    };
    drop(dumbs);
    if len > d.bytes {
        return -22;
    }
    let mut dev = unsafe { (*core::ptr::addr_of_mut!(LIVE)).take() };
    let Some(live) = dev.take() else {
        return -19;
    };
    let Some(backing) = live.backing(d.off as u64) else {
        unsafe {
            *core::ptr::addr_of_mut!(LIVE) = Some(live);
        }
        return -22;
    };
    let base = live.arena_base + backing as u64;
    let pages = ((len + 4095) / 4096) as usize;
    let mut mapped = 0usize;
    while mapped < pages {
        let dest = va + mapped as u64 * 4096;
        let pa = base + mapped as u64 * 4096;
        if !crate::vmm::map_page(
            pml4,
            dest,
            pa,
            crate::vmm::PRESENT | crate::vmm::USER | crate::vmm::WRITE | crate::vmm::PCD | crate::vmm::NX,
            || crate::pmm::alloc_zeroed_page(),
        ) {
            let mut undo = 0usize;
            while undo < mapped {
                crate::vmm::unmap_page(pml4, va + undo as u64 * 4096);
                undo += 1;
            }
            unsafe {
                *core::ptr::addr_of_mut!(LIVE) = Some(live);
            }
            return -12;
        }
        mapped += 1;
    }
    unsafe {
        *core::ptr::addr_of_mut!(LIVE) = Some(live);
    }
    va as i64
}
