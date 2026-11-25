//! Shared virtio 1.0 PCI modern transport.
//!
//! This module implements the **modern** virtio PCI interface described by
//! the virtio 1.0/1.1 specification: the common configuration capability,
//! notification capability, ISR capability and device configuration
//! capability are located through the PCI capability list and resolved inside
//! one of the device's memory BARs.
//!
//! Design constraints of FerrumOS:
//!
//! * one BSP, polled drivers, interrupts masked.  Every queue completion is
//!   drained from the used ring; no MSI/MSI-X vector is requested.
//! * no allocator with >16-byte alignment, so every DMA structure is a
//!   page-aligned PMM allocation (`desc`, `avail`, `used` each in its own
//!   page).
//! * MMIO is either the kernel identity map (physical address below the 64 GiB
//!   RAM ceiling) or a dedicated kernel-only high window.  High-window PTEs
//!   are supervisor, writable, cache-disabled and NX.
//!
//! Legacy I/O BAR programming (`0x1000`-style transitional config space) is
//! deliberately **not** implemented: a transitional device is accepted only
//! when it exposes the modern PCI capabilities.  `disable-modern=on` devices
//! are reported as unsupported instead of being probed through I/O ports.

use crate::pci::{self, PciDevice};
use crate::pmm;
use crate::vmm;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{fence, Ordering};

pub const VIRTIO_VENDOR: u16 = 0x1AF4;

/// Modern PCI device IDs are `0x1040 + virtio device id`.
pub const PCI_MODERN_NET: u16 = 0x1041;
pub const PCI_MODERN_BLOCK: u16 = 0x1042;

/// Transitional IDs (modern capabilities may still be present).
pub const PCI_LEGACY_NET: u16 = 0x1000;
pub const PCI_LEGACY_BLOCK: u16 = 0x1001;

pub const VIRTIO_ID_NET: u16 = 1;
pub const VIRTIO_ID_BLOCK: u16 = 2;

/// True when an enumerated PCI function is a virtio network device (modern or
/// transitional ID).  The driver still rejects legacy-only transports.
pub fn is_net(dev: &PciDevice) -> bool {
    dev.vendor == VIRTIO_VENDOR
        && (dev.device == PCI_MODERN_NET || dev.device == PCI_LEGACY_NET)
}

/// Device status bits (virtio 1.1 section 2.4.1).
pub const STATUS_ACKNOWLEDGE: u8 = 1;
pub const STATUS_DRIVER: u8 = 2;
pub const STATUS_DRIVER_OK: u8 = 4;
pub const STATUS_FEATURES_OK: u8 = 8;
pub const STATUS_NEEDS_RESET: u8 = 64;
pub const STATUS_FAILED: u8 = 128;

/// `VIRTIO_F_VERSION_1`: feature bit 32.
pub const FEATURE_VERSION_1: u64 = 1 << 32;

/// Queue descriptor flag: device writes into the buffer.
pub const VIRTQ_DESC_F_WRITE: u16 = 2;
/// Queue descriptor flag: `next` names another descriptor in the chain.
pub const VIRTQ_DESC_F_NEXT: u16 = 1;

/// PCI capability types.
const CAP_VENDOR: u8 = 0x09;
const CAP_COMMON: u8 = 1;
const CAP_NOTIFY: u8 = 2;
const CAP_ISR: u8 = 3;
const CAP_DEVICE: u8 = 4;

/// Highest queue size accepted.  The descriptor table is 16 bytes per entry;
/// 256 entries fill exactly one 4 KiB page.
pub const MAX_QUEUE: u16 = 256;

/// Kernel-only MMIO windows.  Each virtio device gets a 16 MiB slot and the
/// driver table uses a 4 GiB stride per device index.  The Linux PML4 builder
/// copies PML4 slots 384..=394 (`0xFFFF_C000_0000_0000` ..= `0xFFFF_C5FF...`)
/// into every Linux address space; slot 385 (`0xFFFF_C080...`) is unused by
/// the other drivers (e1000 384, xHCI 386, NVMe 388, AHCI 390, virtio-gpu 392,
/// HDA 394), so it is the only safe range.  The old C6 base
/// (`0xFFFF_C600...`, PML4 index 396) was outside that copy and faulted at
/// common-config offset 0x14 as soon as a Linux task issued block I/O.
pub const WINDOW_BASE: u64 = 0xFFFF_C080_0000_0000;
pub const WINDOW_STRIDE: u64 = 0x0000_0001_0000_0000;

/// The device windows must stay inside the range copied into Linux PML4s.
/// `virtio_net` uses slot 8; check both ends at compile time so a future base
/// move cannot silently reintroduce the UEFI Linux-task #PF.
const WINDOW_FIRST_PML4: usize = ((WINDOW_BASE >> 39) & 0x1FF) as usize;
const WINDOW_LAST_PML4: usize =
    (((WINDOW_BASE + 8 * WINDOW_STRIDE) >> 39) & 0x1FF) as usize;
const _: () = assert!(WINDOW_FIRST_PML4 >= 384);
const _: () = assert!(WINDOW_LAST_PML4 <= 394);

#[derive(Clone, Copy, Default)]
struct Cap {
    bar: u8,
    offset: u32,
    length: u32,
    notify_mult: u32,
}

#[derive(Clone, Copy)]
pub struct Queue {
    pub index: u16,
    pub size: u16,
    pub desc_va: u64,
    pub avail_va: u64,
    pub used_va: u64,
    pub notify_off: u16,
    /// Last used-ring index consumed by the driver.
    pub last_used: u16,
}

impl Queue {
    pub const fn empty() -> Self {
        Queue {
            index: 0,
            size: 0,
            desc_va: 0,
            avail_va: 0,
            used_va: 0,
            notify_off: 0,
            last_used: 0,
        }
    }

    #[inline]
    pub fn used_index(&self) -> u16 {
        unsafe { rd16(self.used_va + 2) }
    }

    #[inline]
    pub fn used_elem(&self, slot: usize) -> (u32, u32) {
        let base = self.used_va + 4 + (slot % self.size as usize) as u64 * 8;
        unsafe { (rd32(base), rd32(base + 4)) }
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct Desc {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

impl Desc {
    pub const fn zero() -> Self {
        Desc {
            addr: 0,
            len: 0,
            flags: 0,
            next: 0,
        }
    }
}

/// One probed virtio 1.0 PCI function.  The structure is `Copy` so a driver can
/// keep it in a static table; the mapped addresses remain valid for the
/// lifetime of the machine.
#[derive(Clone, Copy)]
pub struct Transport {
    pub pci: PciDevice,
    common: u64,
    notify: u64,
    isr: u64,
    device: u64,
    notify_len: u32,
    notify_mult: u32,
    device_len: u32,
    features_lo: u32,
    features_hi: u32,
    bar_va: [u64; 6],
    window: u64,
}

impl Transport {
    pub const fn empty() -> Self {
        Transport {
            pci: PciDevice::empty(),
            common: 0,
            notify: 0,
            isr: 0,
            device: 0,
            notify_len: 0,
            notify_mult: 0,
            device_len: 0,
            features_lo: 0,
            features_hi: 0,
            bar_va: [0; 6],
            window: 0,
        }
    }

    pub fn device_cfg(&self) -> u64 {
        self.device
    }

    pub fn device_cfg_len(&self) -> u32 {
        self.device_len
    }

    pub fn negotiated_features(&self) -> (u32, u32) {
        (self.features_lo, self.features_hi)
    }

    pub fn notify_multiplier(&self) -> u32 {
        self.notify_mult
    }

    /// Parse the PCI capability list, map the BARs and enable memory decode +
    /// bus mastering.  Does not touch the device status yet.
    ///
    /// `window` must be a unique 16 MiB-aligned kernel virtual slot.
    pub unsafe fn probe(dev: &PciDevice, virtio_id: u16, window: u64) -> Option<Transport> {
        if dev.vendor != VIRTIO_VENDOR {
            return None;
        }
        let modern = 0x1040u16.checked_add(virtio_id)?;
        let legacy = match virtio_id {
            VIRTIO_ID_NET => PCI_LEGACY_NET,
            VIRTIO_ID_BLOCK => PCI_LEGACY_BLOCK,
            _ => 0,
        };
        if dev.device != modern && (legacy == 0 || dev.device != legacy) {
            return None;
        }
        // Status register bit 4: capability list present.
        if dev.read32(0x04) >> 16 & 0x10 == 0 {
            crate::kprintln!(
                "  virtio: {:02x}:{:02x}.{} PCI status {:#06x} has no capability list",
                dev.bus,
                dev.dev,
                dev.func,
                dev.read32(0x04) >> 16
            );
            return None;
        }
        let mut t = Transport::empty();
        t.pci = *dev;
        t.window = window;

        let mut common = Cap::default();
        let mut notify = Cap::default();
        let mut isr = Cap::default();
        let mut device = Cap::default();
        let mut found = false;
        let mut ptr = pci::read8(dev.bus, dev.dev, dev.func, 0x34) & !3;
        // The PCI capability list is a linked list, not necessarily sorted by
        // offset (QEMU puts MSI-X at 0x98 and the virtio caps at 0x84).  Only
        // reject self-loops and out-of-window pointers.
        for _ in 0..64 {
            if ptr < 0x40 {
                break;
            }
            let id = pci::read8(dev.bus, dev.dev, dev.func, ptr);
            let next = pci::read8(dev.bus, dev.dev, dev.func, ptr + 1);
            let len = pci::read8(dev.bus, dev.dev, dev.func, ptr + 2);
            if id == CAP_VENDOR && len >= 16 {
                let cap_type = pci::read8(dev.bus, dev.dev, dev.func, ptr + 3);
                let bar = pci::read8(dev.bus, dev.dev, dev.func, ptr + 4);
                let offset = pci::read32(dev.bus, dev.dev, dev.func, ptr + 8);
                let length = pci::read32(dev.bus, dev.dev, dev.func, ptr + 12);
                let mult = if cap_type == CAP_NOTIFY && len >= 20 {
                    pci::read32(dev.bus, dev.dev, dev.func, ptr + 16)
                } else {
                    1
                };
                let cap = Cap {
                    bar,
                    offset,
                    length,
                    notify_mult: mult,
                };
                match cap_type {
                    CAP_COMMON => {
                        common = cap;
                        found = true;
                    }
                    CAP_NOTIFY => notify = cap,
                    CAP_ISR => isr = cap,
                    CAP_DEVICE => device = cap,
                    _ => {}
                }
            }
            let next = next & !3;
            if next == 0 || next == ptr || next < 0x40 {
                break;
            }
            ptr = next;
        }
        if !found || common.length < 0x34 || notify.length < 2 {
            crate::kprintln!(
                "  virtio: {:02x}:{:02x}.{} missing modern caps (found={} common_len={} notify_len={})",
                dev.bus,
                dev.dev,
                dev.func,
                found as u8,
                common.length,
                notify.length
            );
            return None;
        }
        if common.bar as usize >= 6 || notify.bar as usize >= 6 {
            crate::kprintln!(
                "  virtio: {:02x}:{:02x}.{} invalid cap BAR (common={} notify={})",
                dev.bus,
                dev.dev,
                dev.func,
                common.bar,
                notify.bar
            );
            return None;
        }
        if device.length != 0 && device.bar as usize >= 6 {
            crate::kprintln!(
                "  virtio: {:02x}:{:02x}.{} invalid device-cap BAR {}",
                dev.bus,
                dev.dev,
                dev.func,
                device.bar
            );
            return None;
        }

        // A device may put several capabilities in the same BAR, so map each
        // BAR at most once.
        for cap in [common, notify, isr, device] {
            if cap.length == 0 {
                continue;
            }
            let index = cap.bar as usize;
            if index >= 6 {
                return None;
            }
            let end = (cap.offset as u64).checked_add(cap.length as u64)?;
            if (dev.bar_size[index] as u64) < end || end == 0 {
                crate::kprintln!(
                    "  virtio: {:02x}:{:02x}.{} cap bar{} off={:#x} len={:#x} exceeds bar size {:#x}",
                    dev.bus,
                    dev.dev,
                    dev.func,
                    index,
                    cap.offset,
                    cap.length,
                    dev.bar_size[index]
                );
                return None;
            }
            if t.bar_va[index] == 0 {
                t.bar_va[index] = t.map_bar(index)?;
            }
        }

        t.common = t.bar_va[common.bar as usize].checked_add(common.offset as u64)?;
        t.notify = t.bar_va[notify.bar as usize].checked_add(notify.offset as u64)?;
        if isr.length != 0 {
            t.isr = t.bar_va[isr.bar as usize].checked_add(isr.offset as u64)?;
        }
        if device.length != 0 {
            t.device = t.bar_va[device.bar as usize].checked_add(device.offset as u64)?;
        }
        t.notify_len = notify.length;
        t.notify_mult = notify.notify_mult.max(1);
        t.device_len = device.length;

        // Enable memory decode and bus mastering.  The kernel identity map has
        // no cache-disable bit for low MMIO, but QEMU's low virtio BARs are
        // already UC through the MTRR/BIOS setup; high windows are mapped PCD.
        pci::enable_device(dev);
        Some(t)
    }

    unsafe fn map_bar(&mut self, index: usize) -> Option<u64> {
        let bar = self.pci.bar[index];
        let size = self.pci.bar_size[index] as u64;
        // Virtio PCI BARs are small (QEMU: 4 KiB/16 KiB).  Reserve a 1 MiB
        // sub-slot per BAR inside the device's 16 MiB window so six BARs can
        // never spill into the next device's window.
        const BAR_SLOT: u64 = 0x0010_0000;
        if bar == 0 || size == 0 || size > BAR_SLOT {
            crate::kprintln!(
                "  virtio: BAR{} unusable (addr={:#x} size={:#x})",
                index,
                bar,
                size
            );
            return None;
        }
        let end = bar.checked_add(size)?;
        if end <= vmm::PHYS_MAX {
            // Same low identity-map path used by e1000/AHCI/NVMe.  High BARs
            // are mapped PCD/NX below.
            return Some(bar);
        }
        // A BAR is not necessarily page-aligned.  Map every page touched by
        // [bar, bar+size), not just ceil(size/4096) pages starting at the
        // aligned base: the last page of an offset BAR would otherwise be
        // left unmapped.
        let phys = bar & !0xfff;
        let end_page = end.checked_add(0xfff)? & !0xfff;
        let pages = (end_page - phys) / 4096;
        let base = self
            .window
            .checked_add(index as u64 * BAR_SLOT)?;
        if base.checked_add(pages * 4096)?
            > self.window.checked_add(WINDOW_STRIDE)?
        {
            crate::kprintln!(
                "  virtio: BAR{} {:#x}+{:#x} does not fit window {:#x}",
                index,
                bar,
                size,
                self.window
            );
            return None;
        }
        let mut mapped = 0u64;
        while mapped < pages {
            let pa = phys.checked_add(mapped * 4096)?;
            if pa >= (1u64 << 52)
                || !vmm::map_page(
                    vmm::kernel_pml4_phys(),
                    base + mapped * 4096,
                    pa,
                    vmm::PRESENT | vmm::WRITE | vmm::PCD | vmm::NX,
                    || pmm::alloc_zeroed_page(),
                )
            {
                crate::kprintln!(
                    "  virtio: high BAR{} map failed pa={:#x} va={:#x}",
                    index,
                    pa,
                    base + mapped * 4096
                );
                // Roll back a partial mapping.
                let mut q = 0;
                while q < mapped {
                    if let Some(old) =
                        vmm::unmap_page(vmm::kernel_pml4_phys(), base + q * 4096)
                    {
                        pmm::free_page(old);
                    }
                    q += 1;
                }
                vmm::flush_tlb();
                return None;
            }
            mapped += 1;
        }
        vmm::flush_tlb();
        // Verify the live page tables really expose the intended physical
        // pages.  A silent map_page failure used to surface much later as a
        // kernel #PF at common-config offset 0x14; fail the probe instead.
        for page in 0..pages {
            let va = base + page * 4096;
            let want = phys + page * 4096;
            match unsafe { vmm::translate(vmm::kernel_pml4_phys(), va) } {
                Some(pa) if pa & !0xfff == want => {}
                _ => {
                    crate::kprintln!(
                        "  virtio: high BAR{} verify failed va={:#x} want={:#x}",
                        index,
                        va,
                        want
                    );
                    let mut q = 0;
                    while q < pages {
                        if let Some(old) =
                            vmm::unmap_page(vmm::kernel_pml4_phys(), base + q * 4096)
                        {
                            pmm::free_page(old);
                        }
                        q += 1;
                    }
                    vmm::flush_tlb();
                    return None;
                }
            }
        }
        crate::kprintln!(
            "  virtio: high BAR{} {:#x}+{:#x} mapped at {:#x}",
            index,
            bar,
            size,
            base
        );
        Some(base + (bar & 0xfff))
    }

    // --- common configuration ------------------------------------------------

    pub fn status(&self) -> u8 {
        unsafe { rd8(self.common + 0x14) }
    }

    pub fn set_status(&self, value: u8) {
        unsafe { wr8(self.common + 0x14, value) }
    }

    /// Device reset handshake: write 0 and wait for the device to acknowledge
    /// by reading 0.  Returns false on timeout (the caller must not use the
    /// device afterwards).
    pub fn reset(&self) -> bool {
        if self.common == 0 {
            return false;
        }
        unsafe { wr8(self.common + 0x14, 0) };
        let start = crate::pit::tsc();
        loop {
            if self.status() == 0 {
                return true;
            }
            if elapsed_ms(start, 100) {
                return false;
            }
            crate::block::poll_yield();
        }
    }

    pub fn device_features(&self) -> (u32, u32) {
        unsafe {
            wr32(self.common, 0);
            let lo = rd32(self.common + 0x04);
            wr32(self.common, 1);
            let hi = rd32(self.common + 0x04);
            (lo, hi)
        }
    }

    fn set_driver_features(&self, lo: u32, hi: u32) {
        unsafe {
            wr32(self.common + 0x08, 0);
            wr32(self.common + 0x0C, lo);
            wr32(self.common + 0x08, 1);
            wr32(self.common + 0x0C, hi);
        }
    }

    pub fn num_queues(&self) -> u16 {
        unsafe { rd16(self.common + 0x12) }
    }

    /// ACK/DRIVER handshake, feature negotiation and FEATURES_OK.  The caller
    /// must call [`Transport::finish`] after programming its queues.
    pub fn begin(&mut self, want_lo: u32, want_hi: u32) -> bool {
        if !self.reset() {
            return false;
        }
        self.set_status(STATUS_ACKNOWLEDGE);
        self.set_status(STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        let (dev_lo, dev_hi) = self.device_features();
        // VIRTIO_F_VERSION_1 is mandatory for this modern transport.
        if dev_hi & 1 == 0 {
            self.set_status(STATUS_FAILED);
            return false;
        }
        // Never accept an unknown feature by accident: mask the caller's
        // request against what the device offers.
        let lo = dev_lo & want_lo;
        let hi = (dev_hi & want_hi) | 1;
        self.set_driver_features(lo, hi);
        self.set_status(STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK);
        let status = self.status();
        if status & STATUS_FEATURES_OK == 0 || status & STATUS_NEEDS_RESET != 0 {
            self.set_status(STATUS_FAILED);
            return false;
        }
        // Keep the negotiated bits for the driver's feature checks.
        self.features_lo = lo;
        self.features_hi = hi;
        true
    }

    pub fn finish(&self) {
        self.set_status(
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );
        fence(Ordering::SeqCst);
    }

    pub fn fail(&self) {
        self.set_status(
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_FAILED,
        );
    }

    // --- queue configuration -------------------------------------------------

    fn select_queue(&self, index: u16) {
        unsafe { wr16(self.common + 0x16, index) };
    }

    pub fn queue_max(&self, index: u16) -> u16 {
        self.select_queue(index);
        unsafe { rd16(self.common + 0x18) }
    }

    /// Program one split virtqueue.  Descriptor/avail/used rings are page
    /// aligned PMM pages, so they are contiguous DMA and need no IOMMU.  The
    /// queue size is bounded by `MAX_QUEUE` and must be a power of two.
    pub fn setup_queue(&self, index: u16, want: u16) -> Option<Queue> {
        self.select_queue(index);
        let max = unsafe { rd16(self.common + 0x18) };
        if max < 3 || want == 0 {
            return None;
        }
        let mut size = want.min(max).min(MAX_QUEUE);
        if !size.is_power_of_two() {
            size = 1 << (15 - size.leading_zeros() as u16);
        }
        if size < 3 {
            return None;
        }
        // Validate the notification address before touching queue memory or
        // enabling the queue; an invalid offset must fail cleanly without a
        // partially programmed device.
        let off = unsafe { rd16(self.common + 0x1E) };
        let end = (off as u64)
            .checked_mul(self.notify_mult as u64)?
            .checked_add(2)?;
        if end > self.notify_len as u64 {
            return None;
        }
        let Some(desc) = pmm::alloc_zeroed_page() else {
            return None;
        };
        let Some(avail) = pmm::alloc_zeroed_page() else {
            pmm::free_page(desc);
            return None;
        };
        let Some(used) = pmm::alloc_zeroed_page() else {
            pmm::free_page(desc);
            pmm::free_page(avail);
            return None;
        };
        // Queue addresses must be programmed before queue_enable; QEMU latches
        // them at the 0 -> 1 transition.
        unsafe {
            wr16(self.common + 0x18, size);
            wr16(self.common + 0x1A, 0xFFFF); // no MSI-X vector
            wr64(self.common + 0x20, desc);
            wr64(self.common + 0x28, avail);
            wr64(self.common + 0x30, used);
            wr16(self.common + 0x1C, 1); // queue_enable
        }
        // avail.flags = 0, avail.idx = 0, used.flags/idx = 0 (zeroed pages).
        Some(Queue {
            index,
            size,
            desc_va: desc,
            avail_va: avail,
            used_va: used,
            notify_off: off,
            last_used: 0,
        })
    }

    pub fn notify(&self, q: &Queue) {
        if self.notify == 0 || self.notify_mult == 0 {
            return;
        }
        let end = q.notify_off as u64 * self.notify_mult as u64 + 2;
        if end > self.notify_len as u64 {
            return;
        }
        let addr = self.notify + q.notify_off as u64 * self.notify_mult as u64;
        unsafe { wr16(addr, q.index) };
    }

    /// Acknowledge any device interrupt.  The drivers are polled, but reading
    /// the ISR byte prevents an INTx line from staying asserted on real
    /// hardware.
    pub fn irq_ack(&self) {
        if self.isr != 0 {
            unsafe {
                let _ = rd8(self.isr);
            }
        }
    }

    /// Add one descriptor head to the available ring and notify the device.
    pub fn add_avail(&self, q: &Queue, head: u16) {
        unsafe {
            let idx = rd16(q.avail_va + 2);
            let slot = (idx as usize) % q.size as usize;
            wr16(q.avail_va + 4 + slot as u64 * 2, head);
            fence(Ordering::SeqCst);
            wr16(q.avail_va + 2, idx.wrapping_add(1));
            fence(Ordering::SeqCst);
        }
        self.notify(q);
    }

    /// Pop one used-ring element, if the device has produced one.
    pub fn pop_used(&self, q: &mut Queue) -> Option<(u32, u32)> {
        fence(Ordering::SeqCst);
        let used = q.used_index();
        if used == q.last_used {
            return None;
        }
        // A malicious/buggy device may jump the index; resynchronise rather
        // than spinning for 65k iterations.
        if used.wrapping_sub(q.last_used) > q.size {
            q.last_used = used;
            return None;
        }
        let slot = q.last_used as usize % q.size as usize;
        let (id, len) = q.used_elem(slot);
        q.last_used = q.last_used.wrapping_add(1);
        Some((id, len))
    }

    /// Wait for one used-ring element, bounded by `timeout_ms`.
    ///
    /// The PIT wall clock is the primary bound.  The TSC fallback is
    /// frequency-clamped: TCG has reported 6..87 GHz for a host TSC below
    /// 4 GHz, and using that value would stretch the caller's timeout into
    /// minutes.  A fixed spin cap only matters if both clocks are frozen.
    pub fn wait_used(&self, q: &mut Queue, timeout_ms: u64) -> Option<(u32, u32)> {
        let start = crate::pit::tsc();
        let start_ms = crate::pit::uptime_ms();
        let mut spins: u64 = 0;
        loop {
            if let Some(e) = self.pop_used(q) {
                return Some(e);
            }
            spins = spins.wrapping_add(1);
            if spins >= 2_000_000_000 {
                return None;
            }
            if crate::pit::uptime_ms().wrapping_sub(start_ms) >= timeout_ms
                || elapsed_ms(start, timeout_ms)
            {
                // One last look: the device may have completed between the
                // pop above and the clock check.  Do not reset a queue whose
                // completion is already visible.
                if let Some(e) = self.pop_used(q) {
                    return Some(e);
                }
                return None;
            }
            crate::block::poll_yield();
        }
    }

    /// Queue diagnostics for a timeout: `(used_idx, last_used, avail_idx,
    /// queue_size, device_status)`.
    pub fn queue_state(&self, q: &Queue) -> (u16, u16, u16, u16, u8) {
        let avail = if q.avail_va != 0 {
            unsafe { rd16(q.avail_va + 2) }
        } else {
            0
        };
        (
            q.used_index(),
            q.last_used,
            avail,
            q.size,
            self.status(),
        )
    }

    /// Destroy a split virtqueue after a device reset: disable it first so a
    /// late DMA cannot target freed pages, then return all three rings.
    pub fn release_queue(&self, q: &Queue) {
        if q.size != 0 && self.common != 0 {
            self.select_queue(q.index);
            unsafe { wr16(self.common + 0x1C, 0) };
            fence(Ordering::SeqCst);
        }
        for pa in [q.desc_va, q.avail_va, q.used_va] {
            if pa != 0 {
                pmm::free_page(pa);
            }
        }
    }

    pub fn desc(&self, q: &Queue, index: u16) -> *mut Desc {
        if index >= q.size {
            return core::ptr::null_mut();
        }
        (q.desc_va + index as u64 * core::mem::size_of::<Desc>() as u64) as *mut Desc
    }

    pub fn write_desc(&self, q: &Queue, index: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let d = self.desc(q, index);
        if d.is_null() {
            return;
        }
        unsafe {
            write_volatile(
                d,
                Desc {
                    addr,
                    len,
                    flags,
                    next,
                },
            );
        }
    }

    /// Read the device configuration space with a capability-length bound.
    pub fn cfg8(&self, off: u32) -> Option<u8> {
        if self.device == 0 || off >= self.device_len {
            return None;
        }
        Some(unsafe { rd8(self.device + off as u64) })
    }

    pub fn cfg16(&self, off: u32) -> Option<u16> {
        if self.device == 0 || off.checked_add(2)? > self.device_len {
            return None;
        }
        Some(unsafe { rd16(self.device + off as u64) })
    }

    pub fn cfg32(&self, off: u32) -> Option<u32> {
        if self.device == 0 || off.checked_add(4)? > self.device_len {
            return None;
        }
        Some(unsafe { rd32(self.device + off as u64) })
    }

    pub fn cfg64(&self, off: u32) -> Option<u64> {
        if self.device == 0 || off.checked_add(8)? > self.device_len {
            return None;
        }
        Some(unsafe { rd64(self.device + off as u64) })
    }
}

/// Milliseconds since `start`, using the calibrated TSC.  Before the PIT has
/// calibrated the TSC, fall back to a conservative frequency so a broken
/// device cannot hang boot.  The measured frequency is clamped to a plausible
/// x86_64 range: TCG has reported 6..87 GHz for a host TSC below 4 GHz, which
/// would turn a 10 s timeout into several minutes.
pub fn elapsed_ms(start: u64, limit_ms: u64) -> bool {
    let hz = crate::pit::tsc_hz();
    let hz = if hz == 0 {
        1_000_000_000
    } else {
        hz.clamp(100_000_000, 4_000_000_000)
    };
    let per_ms = (hz / 1000).max(1);
    crate::pit::tsc()
        .wrapping_sub(start)
        / per_ms
        >= limit_ms
}

#[inline]
unsafe fn rd8(a: u64) -> u8 {
    read_volatile(a as *const u8)
}

#[inline]
unsafe fn rd16(a: u64) -> u16 {
    read_volatile(a as *const u16)
}

#[inline]
unsafe fn rd32(a: u64) -> u32 {
    read_volatile(a as *const u32)
}

#[inline]
unsafe fn rd64(a: u64) -> u64 {
    read_volatile(a as *const u64)
}

#[inline]
unsafe fn wr8(a: u64, v: u8) {
    write_volatile(a as *mut u8, v)
}

#[inline]
unsafe fn wr16(a: u64, v: u16) {
    write_volatile(a as *mut u16, v)
}

#[inline]
unsafe fn wr32(a: u64, v: u32) {
    write_volatile(a as *mut u32, v)
}

#[inline]
unsafe fn wr64(a: u64, v: u64) {
    write_volatile(a as *mut u64, v)
}
