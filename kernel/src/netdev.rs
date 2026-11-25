//! Bounded network-device model shared by the native Ethernet drivers.
//!
//! This is the NET-M1a slice of `docs/NETWORKING.md`: a single logical
//! interface (`Nic`) that dispatches to e1000/e1000e, virtio-net or RTL8139,
//! a truthful `LinkState`, and a two-sample debouncer for carrier edges.
//!
//! It is deliberately not a multi-interface/VLAN/offload framework.  There is
//! one interface, one socket table and one global `NET_LOCK`; `netd` is a
//! low-priority BSP kernel task that drains RX, reclaims TX and samples link
//! state.  The optional e1000e MSI-X vector is notification-only: packet work
//! remains in `netd`/poll context.

use crate::e1000::{
    E1000, NetError, NetStats, NicIrqStats, OffloadStats, RxCsum, MAX_FRAME,
};
use crate::pci::PciDevice;
use crate::rtl8139::Rtl8139;
use crate::virtio_net::VirtioNet;

/// Number of consecutive 250 ms `netd` samples a new link state must persist
/// before it becomes visible to the stack.  The same two-sample rule applies
/// to stack-driven samples, so a QMP `set_link` change is reflected after two
/// polls instead of a single transient register read.
pub const LINK_DEBOUNCE_SAMPLES: u8 = 2;
/// `netd` carrier poll interval in milliseconds.
pub const LINK_POLL_MS: u64 = 250;

/// Duplex reported by a driver.  M1a does not program or claim PHY
/// autonegotiation, so drivers currently report `Unknown`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Duplex {
    Unknown,
    Half,
    Full,
}

/// Truthful carrier state of the single interface.  `speed_mbps == 0` means
/// the driver does not expose a validated speed yet.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct LinkState {
    pub up: bool,
    pub speed_mbps: u32,
    pub duplex: Duplex,
}

impl LinkState {
    pub const fn down() -> Self {
        LinkState {
            up: false,
            speed_mbps: 0,
            duplex: Duplex::Unknown,
        }
    }

    pub const fn from_up(up: bool) -> Self {
        LinkState {
            up,
            speed_mbps: 0,
            duplex: Duplex::Unknown,
        }
    }
}

/// Two-sample link debouncer.  One instance per interface, owned by the
/// network state and only touched under `NET_LOCK`.
#[derive(Clone, Copy)]
pub struct LinkTracker {
    up: bool,
    initialized: bool,
    candidate: bool,
    candidate_samples: u8,
    changes: u32,
    last_change_ms: u32,
    up_since_ms: u32,
}

impl LinkTracker {
    pub const fn new() -> Self {
        LinkTracker {
            up: false,
            initialized: false,
            candidate: false,
            candidate_samples: 0,
            changes: 0,
            last_change_ms: 0,
            up_since_ms: 0,
        }
    }

    pub fn seed(&mut self, up: bool, now_ms: u32) {
        self.up = up;
        self.initialized = true;
        self.candidate = up;
        self.candidate_samples = 0;
        self.changes = 0;
        self.last_change_ms = now_ms;
        self.up_since_ms = if up { now_ms } else { 0 };
    }

    pub fn initialized(&self) -> bool {
        self.initialized
    }

    pub fn up(&self) -> bool {
        self.up
    }

    pub fn changes(&self) -> u32 {
        self.changes
    }

    pub fn last_change_ms(&self) -> u32 {
        self.last_change_ms
    }

    pub fn up_since_ms(&self) -> u32 {
        self.up_since_ms
    }

    /// Feed one raw hardware sample.  Returns `Some(new_up)` exactly when the
    /// debounced state changes; the initial seed never counts as a change.
    pub fn sample(&mut self, raw_up: bool, now_ms: u32, samples: u8) -> Option<bool> {
        if !self.initialized {
            self.seed(raw_up, now_ms);
            return None;
        }
        if raw_up == self.up {
            self.candidate = raw_up;
            self.candidate_samples = 0;
            return None;
        }
        if raw_up != self.candidate {
            self.candidate = raw_up;
            self.candidate_samples = 1;
            return None;
        }
        self.candidate_samples = self.candidate_samples.saturating_add(1);
        if self.candidate_samples < samples.max(1) {
            return None;
        }
        self.up = raw_up;
        self.candidate_samples = 0;
        self.changes = self.changes.saturating_add(1);
        self.last_change_ms = now_ms;
        if raw_up {
            self.up_since_ms = now_ms;
        } else {
            self.up_since_ms = 0;
        }
        Some(raw_up)
    }
}

/// Recognised native Ethernet drivers.  This is the bounded registry the
/// `pci` shell command and driver-name reporting use; it is not a Linux
/// driver-model registration API.
#[derive(Clone, Copy)]
pub struct DriverEntry {
    pub name: &'static str,
    pub vendor: u16,
    pub device: u16,
    pub dma_mask: u64,
}

const DMA32: u64 = 0xFFFF_FFFF;
const DMA64: u64 = u64::MAX;

pub const DRIVERS: [DriverEntry; 8] = [
    DriverEntry { name: "e1000", vendor: 0x8086, device: 0x100E, dma_mask: DMA32 },
    DriverEntry { name: "e1000", vendor: 0x8086, device: 0x100F, dma_mask: DMA32 },
    DriverEntry { name: "e1000", vendor: 0x8086, device: 0x1004, dma_mask: DMA32 },
    DriverEntry { name: "e1000e", vendor: 0x8086, device: 0x10D3, dma_mask: DMA32 },
    DriverEntry { name: "e1000e", vendor: 0x8086, device: 0x153A, dma_mask: DMA32 },
    DriverEntry { name: "virtio-net", vendor: 0x1AF4, device: 0x1041, dma_mask: DMA64 },
    DriverEntry { name: "virtio-net", vendor: 0x1AF4, device: 0x1000, dma_mask: DMA64 },
    DriverEntry { name: "rtl8139", vendor: 0x10EC, device: 0x8139, dma_mask: DMA32 },
];

pub fn driver_for(vendor: u16, device: u16) -> Option<DriverEntry> {
    DRIVERS
        .iter()
        .find(|d| d.vendor == vendor && d.device == device)
        .copied()
}

/// Single-interface device dispatcher used by `net.rs`.  Kept as an enum so
/// every driver is statically linked and no dynamic dispatch or allocation is
/// needed in the packet path.
pub enum Nic {
    E1000(E1000),
    Virtio(VirtioNet),
    Rtl8139(Rtl8139),
}

impl Nic {
    pub const fn empty() -> Self {
        Nic::E1000(E1000::empty())
    }

    pub fn present(&self) -> bool {
        match self {
            Nic::E1000(d) => d.present(),
            Nic::Virtio(d) => d.present(),
            Nic::Rtl8139(d) => d.present(),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Nic::E1000(d) => d.driver_name(),
            Nic::Virtio(_) => "virtio-net",
            Nic::Rtl8139(_) => "rtl8139",
        }
    }

    pub fn pci(&self) -> PciDevice {
        match self {
            Nic::E1000(d) => d.pci(),
            Nic::Virtio(d) => d.pci(),
            Nic::Rtl8139(d) => d.pci(),
        }
    }

    pub fn mac_address(&self) -> [u8; 6] {
        match self {
            Nic::E1000(d) => d.mac_address(),
            Nic::Virtio(d) => d.mac_address(),
            Nic::Rtl8139(d) => d.mac_address(),
        }
    }

    pub fn link_state(&self) -> LinkState {
        let up = match self {
            Nic::E1000(d) => d.current_link(),
            Nic::Virtio(d) => d.link_up(),
            Nic::Rtl8139(d) => d.link_up(),
        };
        // Speed/duplex sampling is a M1b item (e1000 STATUS, RTL MSR); do not
        // invent values here.
        LinkState::from_up(up)
    }

    pub fn link_up(&self) -> bool {
        self.link_state().up
    }

    pub fn dma_mask(&self) -> u64 {
        match self {
            Nic::E1000(_) | Nic::Rtl8139(_) => DMA32,
            Nic::Virtio(_) => DMA64,
        }
    }

    pub fn poll(&mut self, out: &mut [u8]) -> Option<usize> {
        match self {
            Nic::E1000(d) => d.poll(out),
            Nic::Virtio(d) => d.poll(out),
            Nic::Rtl8139(d) => d.poll(out),
        }
    }

    /// Drain up to `max` completed RX frames into `out` at `stride` spacing,
    /// recording each frame length in `lens`.  Returns the frame count.
    pub fn poll_batch(
        &mut self,
        out: &mut [u8],
        stride: usize,
        max: usize,
        lens: &mut [usize],
    ) -> usize {
        match self {
            Nic::E1000(d) => d.poll_batch(out, stride, max, lens),
            Nic::Virtio(d) => d.poll_batch(out, stride, max, lens),
            Nic::Rtl8139(d) => d.poll_batch(out, stride, max, lens),
        }
    }

    /// RX batch with a per-frame checksum verdict.  Only e1000/e1000e exposes
    /// hardware validation; the other native drivers keep their existing
    /// software-checksum behaviour and report `Unknown`.
    pub fn poll_batch_csum(
        &mut self,
        out: &mut [u8],
        stride: usize,
        max: usize,
        lens: &mut [usize],
        csums: &mut [u8],
    ) -> usize {
        match self {
            Nic::E1000(d) => d.poll_batch_csum(out, stride, max, lens, csums),
            Nic::Virtio(d) => {
                let n = d.poll_batch(out, stride, max, lens);
                for slot in csums.iter_mut().take(n) {
                    *slot = RxCsum::Unknown as u8;
                }
                n
            }
            Nic::Rtl8139(d) => {
                let n = d.poll_batch(out, stride, max, lens);
                for slot in csums.iter_mut().take(n) {
                    *slot = RxCsum::Unknown as u8;
                }
                n
            }
        }
    }

    pub fn transmit(&mut self, frame: &[u8]) -> Result<(), NetError> {
        match self {
            Nic::E1000(d) => d.transmit(frame),
            Nic::Virtio(d) => d.transmit(frame),
            Nic::Rtl8139(d) => d.transmit(frame),
        }
    }

    /// Copy the header/payload pieces once into the NIC's DMA buffer and post
    /// one frame.  Avoids the old assemble-then-copy double copy.
    pub fn transmit_parts(&mut self, parts: &[&[u8]]) -> Result<(), NetError> {
        match self {
            Nic::E1000(d) => d.transmit_parts(parts),
            Nic::Virtio(d) => d.transmit_parts(parts),
            Nic::Rtl8139(d) => d.transmit_parts(parts),
        }
    }

    pub fn reclaim_tx(&mut self) {
        match self {
            Nic::E1000(d) => d.reclaim_tx(),
            Nic::Virtio(d) => d.reclaim_tx(),
            Nic::Rtl8139(d) => d.reclaim_tx(),
        }
    }

    pub fn statistics(&self) -> NetStats {
        match self {
            Nic::E1000(d) => d.statistics(),
            Nic::Virtio(d) => d.statistics(),
            Nic::Rtl8139(d) => d.statistics(),
        }
    }

    /// Checksum offload counters.  virtio-net/RTL8139 do not implement these
    /// paths in FerrumOS and report zeros.
    pub fn offload_stats(&self) -> OffloadStats {
        match self {
            Nic::E1000(d) => d.offload_stats(),
            Nic::Virtio(_) | Nic::Rtl8139(_) => OffloadStats::empty(),
        }
    }

    pub fn offload_enabled(&self) -> bool {
        match self {
            Nic::E1000(d) => d.offload_enabled(),
            Nic::Virtio(_) | Nic::Rtl8139(_) => false,
        }
    }

    /// True when the driver enabled hardware RX L4 checksum validation.  The
    /// stack still falls back per frame when the descriptor does not report a
    /// validated whole IPv4 TCP/UDP datagram.
    pub fn rx_offload_enabled(&self) -> bool {
        matches!(self, Nic::E1000(_))
    }

    pub fn set_offload(&mut self, enabled: bool) -> bool {
        match self {
            Nic::E1000(d) => {
                d.set_offload(enabled);
                true
            }
            Nic::Virtio(_) | Nic::Rtl8139(_) => false,
        }
    }

    /// One-vector MSI-X state.  Only the Intel path implements it; the other
    /// drivers report no capability so callers can keep the polled fallback.
    pub fn irq_stats(&self) -> NicIrqStats {
        match self {
            Nic::E1000(d) => d.irq_stats(),
            Nic::Virtio(_) | Nic::Rtl8139(_) => NicIrqStats::empty(),
        }
    }

    pub fn enable_irq(&mut self) -> Result<(), &'static str> {
        match self {
            Nic::E1000(d) => unsafe { d.enable_irq() },
            Nic::Virtio(_) | Nic::Rtl8139(_) => Err("driver has no MSI-X interrupt path"),
        }
    }

    pub fn disable_irq(&mut self) {
        if let Nic::E1000(d) = self {
            unsafe { d.disable_irq() }
        }
    }

    /// `(missed_packets, rx_no_buffers)` hardware counters; virtio has no
    /// equivalent and RTL8139 has no no-buffer counter, so those report zeros
    /// and the stack-side counters still apply.
    pub fn rx_missed(&self) -> (u32, u32) {
        match self {
            Nic::E1000(d) => (d.missed_packets(), d.rx_no_buffers()),
            Nic::Virtio(_) => (0, 0),
            Nic::Rtl8139(d) => (d.missed_packets(), d.rx_no_buffers()),
        }
    }

    pub fn max_frame(&self) -> usize {
        MAX_FRAME
    }
}

/// Stack-facing device interface.  The enum inherent methods are the actual
/// packet path; this trait names the bounded contract for NET-M1a and keeps
/// future interface code independent of a specific chip.
pub trait NetDevice {
    fn name(&self) -> &'static str;
    fn mac(&self) -> [u8; 6];
    fn link(&self) -> LinkState;
    fn dma_mask(&self) -> u64;
    fn poll_rx(&mut self, out: &mut [u8], stride: usize, max: usize, lens: &mut [usize]) -> usize;
    fn send_parts(&mut self, parts: &[&[u8]]) -> Result<(), NetError>;
    fn reclaim_tx(&mut self);
    fn stats(&self) -> NetStats;
}

impl NetDevice for Nic {
    fn name(&self) -> &'static str {
        Nic::name(self)
    }

    fn mac(&self) -> [u8; 6] {
        Nic::mac_address(self)
    }

    fn link(&self) -> LinkState {
        Nic::link_state(self)
    }

    fn dma_mask(&self) -> u64 {
        Nic::dma_mask(self)
    }

    fn poll_rx(&mut self, out: &mut [u8], stride: usize, max: usize, lens: &mut [usize]) -> usize {
        Nic::poll_batch(self, out, stride, max, lens)
    }

    fn send_parts(&mut self, parts: &[&[u8]]) -> Result<(), NetError> {
        Nic::transmit_parts(self, parts)
    }

    fn reclaim_tx(&mut self) {
        Nic::reclaim_tx(self)
    }

    fn stats(&self) -> NetStats {
        Nic::statistics(self)
    }
}
