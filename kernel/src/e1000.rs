//! Intel e1000/e1000e driver: poll-mode RX/TX by default, optional one-vector
//! MSI-X, MMIO BARs and descriptor rings in PMM memory, MAC from RAL/RAH.
//!
//! QEMU's `-device e1000` exposes an 82540EM at a 128 KiB memory BAR below
//! 4 GiB, so the kernel's identity map can be used directly. A BAR above the
//! 8 GiB identity window is mapped into the kernel device window instead.
//!
//! MSI-X M1 is bounded: the 82574L/e1000e capability gets one table entry and
//! one IDT vector, all five interrupt-cause groups point at that entry, and the
//! handler only reads ICR (acknowledge), counts causes and records link events.
//! Packet processing stays in `netd`/poll context.  The boot state is polled;
//! `irq on` enables the vector.  There is no per-queue vector or steering.
//!
//! IPv4 TCP/UDP checksum offload uses one advanced context descriptor plus one
//! advanced data descriptor.  The TCP/UDP checksum field is prefilled with the
//! folded IPv4 pseudo-header sum; the device folds the L4 header and payload
//! and writes the result.  Frames that are fragmented, non-IPv4, truncated or
//! otherwise outside the validated shape fall back to the software checksum
//! that `net.rs` already wrote.  RX checksum validation is enabled through
//! RXCSUM.TUOFL; descriptor status/error bits are trusted only for whole,
//! unfragmented IPv4 TCP/UDP frames.

use crate::msi;
use crate::pci::{self, PciDevice};
use crate::pmm;
use crate::vmm;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Receive descriptors.  A scaled TCP peer may keep 98 KiB in flight (the
/// 96 KiB receive ring advertised with shift 1), which does not fit the old
/// 32-buffer (64 KiB) ring; a permitted burst could outrun it and the capture
/// showed duplicate segments and a stalled download.  128 buffers (256 KiB)
/// cover the whole advertised window with headroom.
pub const RX_RING: usize = 128;
/// Descriptor slots, not packets: an offloaded TCP/UDP frame consumes a
/// context descriptor plus a data descriptor.  64 slots keep the effective
/// in-flight depth at 32 whole frames (the old ring size).
pub const TX_RING: usize = 64;
pub const BUFFER_SIZE: usize = 2048;
pub const MAX_FRAME: usize = 1518;
/// Only a nearly full TX ring (fewer than two free descriptor slots) waits,
/// and only this long.  Completion is reclaimed lazily (on the next
/// poll/transmit), so the normal path posts the descriptor and returns instead
/// of spinning for the DD bit under the global network lock.
const TX_FULL_WAIT_MS: u64 = 2;

const DEVICE_WINDOW: u64 = 0xFFFF_C000_0000_0000;
/// A second kernel device window for a high MSI-X table BAR (the 82574L uses
/// BAR3 for the table/PBA).  The e1000 BAR0 mapping is capped at 64 MiB, so
/// this leaves a large gap.
const MSIX_WINDOW: u64 = DEVICE_WINDOW + 0x1000_0000;

// Register offsets
const CTRL: u32 = 0x0000;
const STATUS: u32 = 0x0008;
const EERD: u32 = 0x0014;
const ICR: u32 = 0x00C0;
const IMS: u32 = 0x00D0;
const IMC: u32 = 0x00D8;
const IVAR: u32 = 0x00E4;
const RCTL: u32 = 0x0100;
const RXCSUM: u32 = 0x05000;
const MPC: u32 = 0x04010;
const RNBC: u32 = 0x04020;
const TCTL: u32 = 0x0400;
const RDBAL: u32 = 0x2800;
const RDBAH: u32 = 0x2804;
const RDLEN: u32 = 0x2808;
const RDH: u32 = 0x2810;
const RDT: u32 = 0x2818;
const TDBAL: u32 = 0x3800;
const TDBAH: u32 = 0x3804;
const TDLEN: u32 = 0x3808;
const TDH: u32 = 0x3810;
const TDT: u32 = 0x3818;
const RAL0: u32 = 0x5400;
const RAH0: u32 = 0x5404;
const MTA: u32 = 0x5200;

const CTRL_RST: u32 = 1 << 26;
const CTRL_SLU: u32 = 1 << 6;
const CTRL_ASDE: u32 = 1 << 5;
const CTRL_PHY_RST: u32 = 1 << 31;

const RCTL_EN: u32 = 1 << 1;
const RCTL_SBP: u32 = 1 << 2;
const RCTL_UPE: u32 = 1 << 3;
const RCTL_MPE: u32 = 1 << 4;
const RCTL_LPE: u32 = 1 << 5;
const RCTL_BAM: u32 = 1 << 15;
const RCTL_SECRC: u32 = 1 << 26;

const RXCSUM_TUOFLD: u32 = 0x200;

const TCTL_EN: u32 = 1 << 1;
const TCTL_PSP: u32 = 1 << 3;
const TCTL_CT: u32 = 0x0F << 4;
const TCTL_COLD: u32 = 0x40 << 12;

// Interrupt cause/mask bits.  The 82574L uses the queue-group names; the same
// low-order bits are the legacy TXDW/LSC causes on 8254x parts.
const ICR_TXDW: u32 = 0x0000_0001;
const ICR_LSC: u32 = 0x0000_0004;
const ICR_RXT0: u32 = 0x0000_0080;
const ICR_RXQ0: u32 = 0x0010_0000;
const ICR_TXQ0: u32 = 0x0040_0000;
const ICR_OTHER: u32 = 0x0100_0000;
/// One MSI-X vector shared by RX queue 0, TX queue 0 and "other" causes
/// (link status).  IVAR entries [3:0]..[19:16] = valid|vector 0.
const IVAR_ALL_ENTRY0: u32 = 0x0008_8888;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RxDesc {
    pub addr: u64,
    pub length: u16,
    pub checksum: u16,
    pub status: u8,
    pub errors: u8,
    pub special: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct TxDesc {
    pub addr: u64,
    pub length: u16,
    pub cso: u8,
    pub cmd: u8,
    pub status: u8,
    pub css: u8,
    pub special: u16,
}

/// Advanced transmit context descriptor.  It shares the 16-byte slot with
/// `TxDesc` but has a different layout (Linux e1000/e1000e use the same one).
#[repr(C)]
#[derive(Clone, Copy)]
struct TxCtxDesc {
    lower_setup: u32,
    upper_setup: u32,
    cmd_and_length: u32,
    tcp_seg_setup: u32,
}

const RX_STATUS_DD: u8 = 0x01;
const RX_STATUS_EOP: u8 = 0x02;
const RX_STATUS_IXSM: u8 = 0x04;
const RX_STATUS_UDPCS: u8 = 0x10;
const RX_STATUS_TCPCS: u8 = 0x20;
const RX_ERR_TCPE: u8 = 0x20;
const TX_CMD_EOP: u8 = 0x01;
const TX_CMD_IFCS: u8 = 0x02;
const TX_CMD_RS: u8 = 0x08;
/// Advanced data descriptor bits.  DEXT (bit 29) is in the `cmd` byte; DTYP_D
/// (bit 20) is in the `cso` byte (descriptor bits 16..23), not in `cmd`.
const TX_CMD_DEXT: u8 = 0x20;
const TX_CSO_DTYP_D: u8 = 0x10;
const TX_STATUS_DD: u8 = 0x01;
/// `upper.data >> 8` popt: insert TCP/UDP checksum.
const TX_POPTS_TXSM: u8 = 0x02;
const TX_CTX_DEXT: u32 = 0x2000_0000;
const TX_CTX_TCP: u32 = 0x0100_0000;

// A descriptor is 16 bytes on the wire. Getting this wrong shifts cmd/status
// and the hardware never sets DD.
const _: () = assert!(core::mem::size_of::<RxDesc>() == 16);
const _: () = assert!(core::mem::size_of::<TxDesc>() == 16);
const _: () = assert!(core::mem::size_of::<TxCtxDesc>() == 16);

/// Per-frame RX checksum verdict from descriptor status bits.  `Unknown` means
/// the frame is not an eligible unfragmented IPv4 TCP/UDP datagram, or the
/// device did not report a validated L4 checksum; the stack then does the
/// software check exactly as before.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RxCsum {
    Unknown = 0,
    Good = 1,
    Bad = 2,
}

/// Checksum offload counters, exposed by `net`.  RX counters cover only
/// eligible IPv4 TCP/UDP frames so ARP/ICMP do not inflate "unknown".
#[derive(Clone, Copy)]
pub struct OffloadStats {
    pub rx_csum_good: u64,
    pub rx_csum_bad: u64,
    pub rx_csum_unknown: u64,
    pub tx_csum_offload: u64,
    pub tx_csum_fallback: u64,
}

impl OffloadStats {
    pub const fn empty() -> Self {
        OffloadStats {
            rx_csum_good: 0,
            rx_csum_bad: 0,
            rx_csum_unknown: 0,
            tx_csum_offload: 0,
            tx_csum_fallback: 0,
        }
    }
}

/// Truthful MSI-X state for `irq`/`net`: capability, current mode, the one
/// allocated vector, delivered cause count and the global EOI count.  This is
/// not a per-queue accounting claim.
#[derive(Clone, Copy)]
pub struct NicIrqStats {
    pub msix_supported: bool,
    pub msix_vectors: u16,
    pub enabled: bool,
    pub vector: u8,
    /// IDT dispatcher count for `vector` (`irq::count`).
    pub vector_count: u64,
    /// Device causes acknowledged by the registered ISR.
    pub cause_count: u64,
    /// OR of every cause value read by the ISR.
    pub causes: u32,
    /// Link-status-change causes observed by the ISR.
    pub link_events: u64,
}

impl NicIrqStats {
    pub const fn empty() -> Self {
        NicIrqStats {
            msix_supported: false,
            msix_vectors: 0,
            enabled: false,
            vector: 0,
            vector_count: 0,
            cause_count: 0,
            causes: 0,
            link_events: 0,
        }
    }
}

static NIC_IRQ_MMIO: AtomicUsize = AtomicUsize::new(0);
static NIC_IRQ_COUNT: AtomicU64 = AtomicU64::new(0);
static NIC_IRQ_CAUSES: AtomicU32 = AtomicU32::new(0);
static NIC_IRQ_LINK: AtomicU64 = AtomicU64::new(0);

/// Minimal device ISR: acknowledge by reading ICR, count the cause and record
/// link-status events.  It never touches the VFS, scheduler, NET_LOCK or any
/// blocking path; the IDT dispatcher performs the LAPIC EOI.
fn e1000_irq() {
    let mmio = NIC_IRQ_MMIO.load(Ordering::Relaxed);
    if mmio == 0 {
        return;
    }
    let cause = unsafe { read_volatile((mmio + ICR as usize) as *const u32) };
    NIC_IRQ_COUNT.fetch_add(1, Ordering::Relaxed);
    NIC_IRQ_CAUSES.fetch_or(cause, Ordering::Relaxed);
    if cause & ICR_LSC != 0 {
        NIC_IRQ_LINK.fetch_add(1, Ordering::Relaxed);
    }
}

/// Clear only the NIC-side interrupt counters (used by `irq reset`).  The
/// allocated vector and its IDT count are owned by `irq.rs`.
pub fn reset_irq_stats() {
    NIC_IRQ_COUNT.store(0, Ordering::Relaxed);
    NIC_IRQ_CAUSES.store(0, Ordering::Relaxed);
    NIC_IRQ_LINK.store(0, Ordering::Relaxed);
}

/// Milliseconds elapsed since `start`, measured with the TSC. The NIC probe
/// runs before the scheduler with interrupts disabled (the kernel console
/// leaves IF clear until `sched::start`), so PIT ticks cannot be used here.
#[inline]
fn tsc_elapsed_ms(start: u64) -> u64 {
    let hz = crate::pit::tsc_hz().max(1);
    crate::pit::tsc().wrapping_sub(start).wrapping_mul(1000) / hz
}

#[derive(Clone, Copy)]
pub struct NetStats {
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_errors: u64,
    pub tx_errors: u64,
}

impl NetStats {
    pub const fn empty() -> Self {
        NetStats {
            rx_packets: 0,
            tx_packets: 0,
            rx_bytes: 0,
            tx_bytes: 0,
            rx_errors: 0,
            tx_errors: 0,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum NetError {
    NoDevice,
    LinkDown,
    NoRoute,
    FrameTooLarge,
    NoBuffers,
    Timeout,
    NotReady,
}

/// The interface the stack talks to. Frame buffers are full Ethernet frames
/// without a CRC (the NIC appends/strips it).
pub trait NetDevice {
    fn mac(&self) -> [u8; 6];
    fn link(&self) -> bool;
    fn send_frame(&mut self, frame: &[u8]) -> Result<(), NetError>;
    fn recv_frame(&mut self, out: &mut [u8]) -> Option<usize>;
    fn stats(&self) -> NetStats;
}

#[inline]
fn rd16_at(frame: &[u8], off: usize) -> Option<u16> {
    let b = frame.get(off..off.checked_add(2)?)?;
    Some(u16::from_be_bytes([b[0], b[1]]))
}

#[inline]
fn rd32_at(frame: &[u8], off: usize) -> Option<u32> {
    let b = frame.get(off..off.checked_add(4)?)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

#[inline]
fn fold_sum(mut sum: u32) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum as u16
}

/// Folded IPv4 pseudo-header sum (not the complemented checksum).  Hardware
/// TX checksum insertion adds the L4 bytes and complements the total, so the
/// checksum field is seeded with this raw sum.
#[inline]
fn pseudo_sum_v4(src: u32, dst: u32, proto: u8, len: u16) -> u16 {
    let mut sum = 0u32;
    for v in [src, dst] {
        sum += (v >> 16) & 0xffff;
        sum += v & 0xffff;
    }
    sum += proto as u32;
    sum += len as u32;
    fold_sum(sum)
}

/// Parsed IPv4 TCP/UDP frame that is eligible for TX checksum insertion.
#[derive(Clone, Copy)]
pub struct TxCsumPlan {
    /// Offset of the L4 header from the start of the Ethernet frame.
    pub l4_off: u16,
    /// Offset of the 16-bit checksum field from the frame start.
    pub csum_off: u16,
    /// True for TCP, false for UDP.
    pub tcp: bool,
    /// Length covered by the L4 pseudo-header.
    pub l4_len: u16,
    /// Raw folded pseudo-header sum to seed the checksum field.
    pub pseudo: u16,
}

/// Validate an already-copied Ethernet frame and return the TX offload plan.
/// Every access is bounds-checked; IPv4 fragments, non-TCP/UDP protocols,
/// malformed header lengths and frames whose IP/UDP length exceeds the buffer
/// are rejected so the caller keeps the software checksum.
pub fn analyze_tx_frame(frame: &[u8]) -> Option<TxCsumPlan> {
    if frame.len() < 34 {
        return None;
    }
    if rd16_at(frame, 12)? != 0x0800 {
        return None;
    }
    let ver_ihl = *frame.get(14)?;
    if ver_ihl >> 4 != 4 {
        return None;
    }
    let ihl = ((ver_ihl & 0x0f) as usize) * 4;
    if ihl < 20 || ihl > frame.len() - 14 {
        return None;
    }
    let ip_total = rd16_at(frame, 16)? as usize;
    let l4_off = 14 + ihl;
    if ip_total < ihl + 8 || ip_total > frame.len() - 14 {
        return None;
    }
    let flags_off = rd16_at(frame, 20)?;
    if flags_off & 0x3fff != 0 {
        return None; // MF or non-zero fragment offset
    }
    let proto = *frame.get(23)?;
    let l4_len = ip_total - ihl;
    let l4 = &frame[l4_off..l4_off + l4_len];
    let (csum_off, tcp) = match proto {
        6 => {
            if l4.len() < 20 {
                return None;
            }
            let data_off = ((l4[12] >> 4) as usize) * 4;
            if data_off < 20 || data_off > l4.len() {
                return None;
            }
            (l4_off + 16, true)
        }
        17 => {
            if l4.len() < 8 {
                return None;
            }
            let udp_len = rd16_at(l4, 4)? as usize;
            if udp_len < 8 || udp_len != l4_len {
                return None;
            }
            (l4_off + 6, false)
        }
        _ => return None,
    };
    let src = rd32_at(frame, 14 + 12)?;
    let dst = rd32_at(frame, 14 + 16)?;
    Some(TxCsumPlan {
        l4_off: l4_off as u16,
        csum_off: csum_off as u16,
        tcp,
        l4_len: l4_len as u16,
        pseudo: pseudo_sum_v4(src, dst, proto, l4_len as u16),
    })
}

/// RX status classifier shared by the driver and its bounds self-test.
/// `None` means the frame is outside the offload contract (not counted).
pub fn classify_rx_frame(status: u8, errors: u8, frame: &[u8]) -> Option<RxCsum> {
    if frame.len() < 34 || rd16_at(frame, 12)? != 0x0800 {
        return None;
    }
    let ver_ihl = *frame.get(14)?;
    if ver_ihl >> 4 != 4 {
        return None;
    }
    let ihl = ((ver_ihl & 0x0f) as usize) * 4;
    if ihl < 20 || ihl > frame.len() - 14 {
        return None;
    }
    let ip_total = rd16_at(frame, 16)? as usize;
    if ip_total < ihl + 8 || ip_total > frame.len() - 14 {
        return None;
    }
    let flags_off = rd16_at(frame, 20)?;
    if flags_off & 0x3fff != 0 {
        return None;
    }
    let proto = *frame.get(23)?;
    if proto != 6 && proto != 17 {
        return None;
    }
    if errors & RX_ERR_TCPE != 0 {
        return Some(RxCsum::Bad);
    }
    if status & RX_STATUS_IXSM != 0 {
        return Some(RxCsum::Unknown);
    }
    if status & (RX_STATUS_TCPCS | RX_STATUS_UDPCS) != 0 {
        if proto == 17 {
            let l4 = 14 + ihl;
            if rd16_at(frame, l4 + 6)? == 0 {
                // Zero means "no checksum" for IPv4 UDP.  It is legal, but
                // the device did not validate anything.
                return Some(RxCsum::Unknown);
            }
        }
        return Some(RxCsum::Good);
    }
    Some(RxCsum::Unknown)
}

/// Synthetic parser/classifier bounds test used by `net offload selftest`.
/// It exercises the same functions as the packet path without a device:
/// valid TCP/UDP plans, malformed/truncated headers, IPv4 fragments, unknown
/// protocols, bad data offsets and the RX good/bad/unknown classifications.
pub fn offload_selftest() -> (u32, u32) {
    fn base(proto: u8) -> [u8; 64] {
        let mut f = [0u8; 64];
        f[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        f[14] = 0x45;
        let total: u16 = if proto == 6 { 40 } else { 28 };
        f[16..18].copy_from_slice(&total.to_be_bytes());
        f[20..22].copy_from_slice(&0x4000u16.to_be_bytes());
        f[22] = 64;
        f[23] = proto;
        f[26..30].copy_from_slice(&0x0a00_020fu32.to_be_bytes());
        f[30..34].copy_from_slice(&0x0a00_0202u32.to_be_bytes());
        if proto == 6 {
            f[34..36].copy_from_slice(&1234u16.to_be_bytes());
            f[36..38].copy_from_slice(&80u16.to_be_bytes());
            f[46] = 0x50; // TCP data offset 5
            f[47] = 0x02; // SYN
            f[48..50].copy_from_slice(&65535u16.to_be_bytes());
        } else {
            f[34..36].copy_from_slice(&1234u16.to_be_bytes());
            f[36..38].copy_from_slice(&53u16.to_be_bytes());
            f[38..40].copy_from_slice(&8u16.to_be_bytes());
            f[40..42].copy_from_slice(&0x1234u16.to_be_bytes());
        }
        f
    }
    let tcp = base(6);
    let udp = base(17);
    let mut pass = 0u32;
    let mut fail = 0u32;
    let mut check = |ok: bool| {
        if ok {
            pass += 1;
        } else {
            fail += 1;
        }
    };
    check(analyze_tx_frame(&tcp[..54])
        .map(|p| p.tcp && p.l4_off == 34 && p.csum_off == 50 && p.l4_len == 20 && p.pseudo == 0x182b)
        .unwrap_or(false));
    check(analyze_tx_frame(&udp[..42])
        .map(|p| !p.tcp && p.l4_off == 34 && p.csum_off == 40 && p.l4_len == 8 && p.pseudo == 0x182a)
        .unwrap_or(false));
    check(analyze_tx_frame(&tcp[..33]).is_none());
    let mut f = tcp;
    f[14] = 0x65;
    check(analyze_tx_frame(&f[..54]).is_none());
    let mut f = tcp;
    f[14] = 0x44;
    check(analyze_tx_frame(&f[..54]).is_none());
    let mut f = tcp;
    f[14] = 0x4f;
    check(analyze_tx_frame(&f[..54]).is_none());
    let mut f = tcp;
    f[20..22].copy_from_slice(&0x2000u16.to_be_bytes());
    check(analyze_tx_frame(&f[..54]).is_none());
    let mut f = tcp;
    f[20..22].copy_from_slice(&1u16.to_be_bytes());
    check(analyze_tx_frame(&f[..54]).is_none());
    let mut f = tcp;
    f[23] = 1;
    check(analyze_tx_frame(&f[..54]).is_none());
    let mut f = tcp;
    f[16..18].copy_from_slice(&60u16.to_be_bytes());
    check(analyze_tx_frame(&f[..54]).is_none());
    let mut f = tcp;
    f[46] = 0x40;
    check(analyze_tx_frame(&f[..54]).is_none());
    let mut f = udp;
    f[38..40].copy_from_slice(&16u16.to_be_bytes());
    check(analyze_tx_frame(&f[..42]).is_none());
    let mut f = udp;
    f[38..40].copy_from_slice(&7u16.to_be_bytes());
    check(analyze_tx_frame(&f[..42]).is_none());
    check(classify_rx_frame(0x20, 0, &tcp[..54]) == Some(RxCsum::Good));
    check(classify_rx_frame(0x04, 0, &tcp[..54]) == Some(RxCsum::Unknown));
    check(classify_rx_frame(0x20, 0x20, &tcp[..54]) == Some(RxCsum::Bad));
    let mut f = udp;
    f[40..42].copy_from_slice(&0u16.to_be_bytes());
    check(classify_rx_frame(0x10, 0, &f[..42]) == Some(RxCsum::Unknown));
    let mut f = tcp;
    f[20..22].copy_from_slice(&0x2000u16.to_be_bytes());
    check(classify_rx_frame(0x20, 0, &f[..54]).is_none());
    let mut f = tcp;
    f[23] = 1;
    check(classify_rx_frame(0x20, 0, &f[..54]).is_none());
    (pass, fail)
}

pub struct E1000 {
    mmio: *mut u8,
    mapped: bool,
    mac: [u8; 6],
    link: bool,
    rx_ring_phys: u64,
    tx_ring_phys: u64,
    rx_buf_phys: u64,
    tx_buf_phys: u64,
    rx_cur: usize,
    tx_cur: usize,
    /// Oldest descriptor whose completion has not been reclaimed yet, and the
    /// number of descriptors currently owned by the device.
    tx_head: usize,
    tx_count: usize,
    /// True when the slot holds an advanced context descriptor, which is not
    /// written back with DD; it is reclaimed together with the following data
    /// descriptor.
    tx_is_ctx: [bool; TX_RING],
    stats: NetStats,
    offload: OffloadStats,
    offload_enabled: bool,
    caps: msi::Caps,
    msix_table: Option<msi::MsixTable>,
    irq_vector: u8,
    irq_enabled: bool,
    dev: PciDevice,
    present: bool,
}

impl E1000 {
    pub const fn empty() -> Self {
        E1000 {
            mmio: core::ptr::null_mut(),
            mapped: false,
            mac: [0; 6],
            link: false,
            rx_ring_phys: 0,
            tx_ring_phys: 0,
            rx_buf_phys: 0,
            tx_buf_phys: 0,
            rx_cur: 0,
            tx_cur: 0,
            tx_head: 0,
            tx_count: 0,
            tx_is_ctx: [false; TX_RING],
            stats: NetStats::empty(),
            offload: OffloadStats::empty(),
            offload_enabled: true,
            caps: msi::Caps::none(),
            msix_table: None,
            irq_vector: 0,
            irq_enabled: false,
            dev: PciDevice::empty(),
            present: false,
        }
    }

    #[inline]
    fn reg_read(&self, offset: u32) -> u32 {
        unsafe { read_volatile(self.mmio.add(offset as usize) as *const u32) }
    }

    #[inline]
    fn reg_write(&self, offset: u32, value: u32) {
        unsafe { write_volatile(self.mmio.add(offset as usize) as *mut u32, value) }
    }

    fn rx_desc(&self, i: usize) -> *mut RxDesc {
        unsafe { (self.rx_ring_phys as *mut RxDesc).add(i) }
    }

    fn tx_desc(&self, i: usize) -> *mut TxDesc {
        unsafe { (self.tx_ring_phys as *mut TxDesc).add(i) }
    }

    fn rx_buffer(&self, i: usize) -> u64 {
        self.rx_buf_phys + (i * BUFFER_SIZE) as u64
    }

    fn tx_buffer(&self, i: usize) -> u64 {
        self.tx_buf_phys + (i * BUFFER_SIZE) as u64
    }

    /// Probe the PCI bus, map the BAR, reset the NIC and bring up the rings.
    pub unsafe fn init(&mut self) -> Result<(), NetError> {
        let Some(dev) = pci::find_e1000() else {
            self.present = false;
            return Err(NetError::NoDevice);
        };
        self.init_dev(dev)
    }

    /// Bring up one specific enumerated function.  `net.rs` uses this to own
    /// two independent e1000/e1000e NICs without `find_e1000` returning the
    /// same function twice.
    pub unsafe fn init_dev(&mut self, dev: PciDevice) -> Result<(), NetError> {
        self.dev = dev;
        pci::enable_device(&dev);

        let bar = dev.bar[0];
        if bar == 0 {
            return Err(NetError::NoDevice);
        }
        let bar_size = if dev.bar_size[0] != 0 {
            dev.bar_size[0] as u64
        } else {
            0x2_0000
        };
        if bar_size == 0 || bar_size > 64 * 1024 * 1024 {
            return Err(NetError::NoDevice);
        }
        let Some(bar_end) = bar.checked_add(bar_size) else {
            return Err(NetError::NoDevice);
        };
        if bar_end > (1u64 << 52) {
            return Err(NetError::NoDevice);
        }
        self.mmio = if bar_end <= vmm::PHYS_MAX {
            bar as *mut u8
        } else {
            // BAR above the identity map: map it uncached in the kernel
            // device window (one PML4 slot well clear of stacks).
            let pages = ((bar_size + 4095) / 4096).max(1);
            let mut p = 0;
            while p < pages {
                let Some(pa) = (bar & !0xfff).checked_add(p * 4096) else {
                    return Err(NetError::NoDevice);
                };
                if pa >= (1u64 << 52) {
                    return Err(NetError::NoDevice);
                }
                if !vmm::map_page(
                    vmm::kernel_pml4_phys(),
                    DEVICE_WINDOW + p * 4096,
                    pa,
                    vmm::PRESENT | vmm::WRITE | vmm::PCD | vmm::NX,
                    || pmm::alloc_zeroed_page(),
                ) {
                    return Err(NetError::NoDevice);
                }
                p += 1;
            }
            vmm::flush_tlb();
            self.mapped = true;
            DEVICE_WINDOW as *mut u8
        };

        // Reset. The device clears CTRL.RST when it is done.
        self.reg_write(IMC, 0xFFFF_FFFF);
        self.reg_write(CTRL, self.reg_read(CTRL) | CTRL_RST);
        let start = crate::pit::tsc();
        while self.reg_read(CTRL) & CTRL_RST != 0 {
            if tsc_elapsed_ms(start) > 1000 {
                return Err(NetError::Timeout);
            }
            core::hint::spin_loop();
        }
        // Default to polled: mask every interrupt.  `irq on` programs the
        // MSI-X capability when present.
        self.reg_write(IMC, 0xFFFF_FFFF);
        let _ = self.reg_read(ICR);
        self.caps = msi::probe(&dev);
        self.irq_vector = 0;
        self.irq_enabled = false;
        self.msix_table = None;

        // The MAC address registers are reloaded from the EEPROM after reset;
        // give the device a couple of milliseconds before sampling them.
        let settle = crate::pit::tsc();
        while tsc_elapsed_ms(settle) < 2 {
            core::hint::spin_loop();
        }

        // Clear the multicast table array.
        for i in 0..128 {
            self.reg_write(MTA + i * 4, 0);
        }

        self.mac = self.read_mac();
        // Set the receive address registers to our MAC.
        self.reg_write(RAL0, (self.mac[0] as u32)
            | ((self.mac[1] as u32) << 8)
            | ((self.mac[2] as u32) << 16)
            | ((self.mac[3] as u32) << 24));
        self.reg_write(
            RAH0,
            (self.mac[4] as u32) | ((self.mac[5] as u32) << 8) | (1 << 31),
        );

        // DMA memory: one page per ring, 32 contiguous pages per direction.
        let rx_ring = pmm::alloc_zeroed_page().ok_or(NetError::NoBuffers)?;
        let tx_ring = pmm::alloc_zeroed_page().ok_or(NetError::NoBuffers)?;
        let rx_buf = pmm::alloc_contig((RX_RING * BUFFER_SIZE) / 4096)
            .ok_or(NetError::NoBuffers)?;
        let tx_buf = pmm::alloc_contig((TX_RING * BUFFER_SIZE) / 4096)
            .ok_or(NetError::NoBuffers)?;
        core::ptr::write_bytes(rx_buf as *mut u8, 0, RX_RING * BUFFER_SIZE);
        core::ptr::write_bytes(tx_buf as *mut u8, 0, TX_RING * BUFFER_SIZE);
        self.rx_ring_phys = rx_ring;
        self.tx_ring_phys = tx_ring;
        self.rx_buf_phys = rx_buf;
        self.tx_buf_phys = tx_buf;

        for i in 0..RX_RING {
            let d = self.rx_desc(i);
            (*d).addr = self.rx_buffer(i);
            (*d).status = 0;
        }
        for i in 0..TX_RING {
            let d = self.tx_desc(i);
            (*d).addr = self.tx_buffer(i);
            (*d).status = TX_STATUS_DD;
            (*d).cmd = 0;
        }

        // Receive ring: 2048-byte buffers, broadcast + our address, strip CRC.
        self.reg_write(RDBAL, rx_ring as u32);
        self.reg_write(RDBAH, (rx_ring >> 32) as u32);
        self.reg_write(RDLEN, (RX_RING * core::mem::size_of::<RxDesc>()) as u32);
        self.reg_write(RDH, 0);
        self.reg_write(RDT, (RX_RING - 1) as u32);
        self.rx_cur = 0;
        // Enable IPv4 TCP/UDP receive checksum validation before RCTL.  On an
        // 8254x this sets descriptor TCPCS/UDPCS/TCPE; on an 82574L it also
        // populates the same legacy status bits.  Unsupported models that do
        // not implement RXCSUM simply leave the bits clear, and the stack's
        // software check remains the fallback.
        self.reg_write(RXCSUM, RXCSUM_TUOFLD);
        self.reg_write(
            RCTL,
            RCTL_EN | RCTL_SBP | RCTL_UPE | RCTL_MPE | RCTL_BAM | RCTL_SECRC,
        );

        // Transmit ring.
        self.reg_write(TDBAL, tx_ring as u32);
        self.reg_write(TDBAH, (tx_ring >> 32) as u32);
        self.reg_write(TDLEN, (TX_RING * core::mem::size_of::<TxDesc>()) as u32);
        self.reg_write(TDH, 0);
        self.reg_write(TDT, 0);
        self.tx_cur = 0;
        self.tx_head = 0;
        self.tx_count = 0;
        self.tx_is_ctx = [false; TX_RING];
        self.reg_write(TCTL, TCTL_EN | TCTL_PSP | TCTL_CT | TCTL_COLD);

        // Link up (QEMU's emulated PHY links immediately, but give the
        // status register a moment and a manual SLU nudge).
        self.reg_write(CTRL, (self.reg_read(CTRL) | CTRL_SLU | CTRL_ASDE) & !CTRL_PHY_RST);
        let start = crate::pit::tsc();
        loop {
            let status = self.reg_read(STATUS);
            if status & 0x2 != 0 {
                // Link up; use the speed/duplex bits if they are sane.
                self.link = true;
                break;
            }
            if tsc_elapsed_ms(start) > 2000 {
                self.link = false;
                break;
            }
            core::hint::spin_loop();
        }

        self.present = true;
        Ok(())
    }

    fn read_mac(&mut self) -> [u8; 6] {
        let ral = self.reg_read(RAL0);
        let rah = self.reg_read(RAH0);
        let mut mac = [
            (ral & 0xff) as u8,
            ((ral >> 8) & 0xff) as u8,
            ((ral >> 16) & 0xff) as u8,
            ((ral >> 24) & 0xff) as u8,
            (rah & 0xff) as u8,
            ((rah >> 8) & 0xff) as u8,
        ];
        let valid = mac.iter().any(|&b| b != 0) && mac.iter().any(|&b| b != 0xff);
        if !valid {
            // Fall back to the EEPROM words 0..2.
            for word in 0..3u32 {
                if let Some(v) = self.eeprom_read(word as u8) {
                    mac[(word * 2) as usize] = (v & 0xff) as u8;
                    mac[(word * 2 + 1) as usize] = (v >> 8) as u8;
                }
            }
        }
        mac
    }

    fn eeprom_read(&self, addr: u8) -> Option<u16> {
        // 82540 EERD: address in bits 15:8, start in bit 0, done in bit 1,
        // data in bits 31:16.
        self.reg_write(EERD, ((addr as u32) << 8) | 1);
        let start = crate::pit::tsc();
        loop {
            let v = self.reg_read(EERD);
            if v & 0x2 != 0 {
                return Some((v >> 16) as u16);
            }
            if tsc_elapsed_ms(start) > 100 {
                return None;
            }
            core::hint::spin_loop();
        }
    }

    pub fn present(&self) -> bool {
        self.present
    }

    pub fn pci(&self) -> PciDevice {
        self.dev
    }

    /// Marketing family name for the shell and boot log.  The register-level
    /// driver is shared, but an 82574L/I219 is an e1000e part and must not be
    /// labelled e1000.
    pub fn driver_name(&self) -> &'static str {
        match self.dev.device {
            0x10D3 | 0x10D5 | 0x10D6 | 0x150C | 0x153A | 0x153B | 0x15A0
            | 0x15A1 | 0x15A2 | 0x15A3 | 0x15B8 | 0x15D8 | 0x15E3 => "e1000e",
            _ => "e1000",
        }
    }

    fn is_e1000e(&self) -> bool {
        self.driver_name() == "e1000e"
    }

    /// Virtual base and size of the BAR that holds the MSI-X table.  BARs
    /// above the identity map are mapped in a dedicated kernel window.
    fn msix_bar(&mut self, bir: u8) -> Result<(u64, u64), &'static str> {
        let i = bir as usize;
        if i >= 6 {
            return Err("MSI-X BAR index out of range");
        }
        let bar = self.dev.bar[i];
        let size = self.dev.bar_size[i] as u64;
        if bar == 0 || size == 0 {
            return Err("MSI-X BAR missing or unsized");
        }
        let end = bar.checked_add(size).ok_or("MSI-X BAR overflow")?;
        if end > (1u64 << 52) {
            return Err("MSI-X BAR outside PCI address space");
        }
        if end <= vmm::PHYS_MAX {
            return Ok((bar, size));
        }
        let pages = ((size + 4095) / 4096).max(1);
        let mut p = 0u64;
        while p < pages {
            let Some(pa) = (bar & !0xfff).checked_add(p * 4096) else {
                return Err("MSI-X BAR mapping overflow");
            };
            if pa >= (1u64 << 52) {
                return Err("MSI-X BAR page outside PCI address space");
            }
            let mapped = unsafe {
                vmm::map_page(
                    vmm::kernel_pml4_phys(),
                    MSIX_WINDOW + p * 4096,
                    pa,
                    vmm::PRESENT | vmm::WRITE | vmm::PCD | vmm::NX,
                    || pmm::alloc_zeroed_page(),
                )
            };
            if !mapped {
                return Err("cannot map MSI-X BAR");
            }
            p += 1;
        }
        unsafe { vmm::flush_tlb() };
        Ok((MSIX_WINDOW, size))
    }

    /// Enable the single MSI-X vector.  Program IVAR before the function is
    /// enabled so every cause group points at table entry 0.  The vector is
    /// allocated once and kept across `irq off` for diagnostics.
    pub unsafe fn enable_irq(&mut self) -> Result<(), &'static str> {
        if !self.present {
            return Err("no NIC");
        }
        if self.irq_enabled {
            return Ok(());
        }
        if !crate::apic::initialized() {
            return Err("local APIC is not enabled");
        }
        let cap = self.caps.msix.ok_or("no MSI-X capability")?;
        let had_vector = self.irq_vector != 0;
        let vector = if had_vector {
            self.irq_vector
        } else {
            match crate::irq::alloc_vector(self.driver_name()) {
                Some(v) => {
                    self.irq_vector = v;
                    v
                }
                None => return Err("no free MSI vector"),
            }
        };
        let setup = (|| -> Result<msi::MsixTable, &'static str> {
            let (bar_virt, bar_size) = self.msix_bar(cap.table_bir)?;
            let table = msi::msix_table(&self.caps, cap.table_bir, bar_virt, bar_size)?;
            if self.is_e1000e() {
                // All five IVAR entries: valid bit + table index 0.  This is
                // one shared vector; it does not claim one vector per queue.
                self.reg_write(IVAR, IVAR_ALL_ENTRY0);
            }
            msi::enable_msix(&self.dev, &self.caps, &table, vector, crate::apic::id())?;
            Ok(table)
        })();
        let table = match setup {
            Ok(t) => t,
            Err(e) => {
                if !had_vector {
                    crate::irq::free_vector(self.irq_vector);
                    self.irq_vector = 0;
                }
                let _ = self.reg_read(ICR);
                return Err(e);
            }
        };
        self.msix_table = Some(table);
        msi::register(vector, self.driver_name(), e1000_irq);
        NIC_IRQ_MMIO.store(self.mmio as usize, Ordering::Release);
        // Clear stale causes, then enable the cause groups this one vector
        // serves.  The 82574L reports RXQ0/TXQ0 and folds link status into
        // OTHER; the 8254x legacy names are used for any other MSI-X part.
        let _ = self.reg_read(ICR);
        let ims = if self.is_e1000e() {
            ICR_RXQ0 | ICR_TXQ0 | ICR_OTHER
        } else {
            ICR_TXDW | ICR_LSC | ICR_RXT0
        };
        self.reg_write(IMS, ims);
        // Clear PCI Interrupt Disable (bit 10) so MSI/MSI-X can assert.
        let cur = self.dev.read32(0x04);
        self.dev
            .write32(0x04, (cur & 0xFFFF_0000) | ((cur as u16) & !(1 << 10)) as u32);
        self.irq_enabled = true;
        Ok(())
    }

    /// Mask all device causes and disable the MSI-X function.  The vector and
    /// its counters stay allocated; the network stack keeps polling.
    pub unsafe fn disable_irq(&mut self) {
        if !self.irq_enabled {
            return;
        }
        self.reg_write(IMC, 0xFFFF_FFFF);
        let _ = self.reg_read(ICR);
        msi::disable(&self.dev, &self.caps);
        self.irq_enabled = false;
    }

    pub fn irq_stats(&self) -> NicIrqStats {
        let (supported, vectors) = match self.caps.msix {
            Some(c) => (true, c.table_size),
            None => (false, 0),
        };
        NicIrqStats {
            msix_supported: supported,
            msix_vectors: vectors,
            enabled: self.irq_enabled,
            vector: self.irq_vector,
            vector_count: if self.irq_vector != 0 {
                crate::irq::count(self.irq_vector)
            } else {
                0
            },
            cause_count: NIC_IRQ_COUNT.load(Ordering::Relaxed),
            causes: NIC_IRQ_CAUSES.load(Ordering::Relaxed),
            link_events: NIC_IRQ_LINK.load(Ordering::Relaxed),
        }
    }

    pub fn offload_stats(&self) -> OffloadStats {
        self.offload
    }

    pub fn offload_enabled(&self) -> bool {
        self.offload_enabled
    }

    pub fn set_offload(&mut self, enabled: bool) {
        self.offload_enabled = enabled;
    }

    /// Read one TX descriptor status bit.  Volatile: the NIC sets DD by DMA
    /// and the compiler must not hoist the read out of a wait loop.
    #[inline]
    fn tx_status(&self, i: usize) -> u8 {
        unsafe { read_volatile(&(*self.tx_desc(i)).status) }
    }

    /// Return completed TX descriptors to the free pool.  Never waits: a
    /// descriptor whose DD bit is clear is still owned by the device.
    pub fn reclaim_tx(&mut self) {
        if !self.present {
            return;
        }
        while self.tx_count > 0 {
            let head = self.tx_head;
            if self.tx_is_ctx[head] {
                // A context descriptor has no DD of its own.  It is complete
                // once the following data descriptor is complete, and the two
                // are always posted (and therefore reclaimed) as a pair.
                if self.tx_count < 2 {
                    break;
                }
                let next = (head + 1) % TX_RING;
                if self.tx_status(next) & TX_STATUS_DD == 0 {
                    break;
                }
                unsafe {
                    let d = self.tx_desc(head) as *mut TxCtxDesc;
                    (*d).lower_setup = 0;
                    (*d).upper_setup = 0;
                    (*d).cmd_and_length = 0;
                    (*d).tcp_seg_setup = 0;
                }
                self.tx_is_ctx[head] = false;
                self.tx_head = next;
                self.tx_count -= 1;
                continue;
            }
            if self.tx_status(head) & TX_STATUS_DD == 0 {
                break;
            }
            unsafe {
                (*self.tx_desc(head)).status = 0;
            }
            self.tx_is_ctx[head] = false;
            self.tx_head = (head + 1) % TX_RING;
            self.tx_count -= 1;
        }
    }

    /// Classify one whole RX frame from descriptor status/errors.  Returns
    /// `None` for frames that are not eligible unfragmented IPv4 TCP/UDP, so
    /// those do not inflate the "unknown" counter.  A zero UDP checksum is
    /// legal on IPv4 and is reported as unknown (the stack's software path
    /// accepts it) rather than as a hardware-validated good checksum.
    fn classify_rx(&mut self, status: u8, errors: u8, frame: &[u8]) -> RxCsum {
        let Some(verdict) = classify_rx_frame(status, errors, frame) else {
            return RxCsum::Unknown;
        };
        match verdict {
            RxCsum::Good => self.offload.rx_csum_good = self.offload.rx_csum_good.saturating_add(1),
            RxCsum::Bad => self.offload.rx_csum_bad = self.offload.rx_csum_bad.saturating_add(1),
            RxCsum::Unknown => {
                self.offload.rx_csum_unknown = self.offload.rx_csum_unknown.saturating_add(1)
            }
        }
        verdict
    }

    /// Drain up to `max` completed RX frames.  Each frame is copied to
    /// `out[i * stride ..]` and its length stored in `lens[i]`; the return
    /// value is the number of frames.  Descriptors that do not hold a whole
    /// in-range frame are released and counted as errors, never silently
    /// dropped while a later frame in the same ring pass is discarded.
    pub fn poll_batch(
        &mut self,
        out: &mut [u8],
        stride: usize,
        max: usize,
        lens: &mut [usize],
    ) -> usize {
        self.poll_batch_csum(out, stride, max, lens, &mut [])
    }

    /// Same as `poll_batch`, but also records each frame's `RxCsum` verdict in
    /// `csums[i]` when that slice has room.  `net.rs` uses the verdict to skip
    /// its software L4 checksum only when the device validated the frame.
    pub fn poll_batch_csum(
        &mut self,
        out: &mut [u8],
        stride: usize,
        max: usize,
        lens: &mut [usize],
        csums: &mut [u8],
    ) -> usize {
        if !self.present || stride > BUFFER_SIZE || out.len() < stride * max {
            return 0;
        }
        self.reclaim_tx();
        let mut got = 0usize;
        let mut guard = 0usize;
        while guard < RX_RING * 2 && got < max {
            guard += 1;
            let d = self.rx_desc(self.rx_cur);
            let status = unsafe { read_volatile(&(*d).status) };
            if status & RX_STATUS_DD == 0 {
                break;
            }
            let len = unsafe { read_volatile(&(*d).length) } as usize;
            let errors = unsafe { read_volatile(&(*d).errors) };
            if len > 0 {
                self.stats.rx_packets += 1;
                self.stats.rx_bytes += len as u64;
            }
            if status & RX_STATUS_EOP != 0 && len > 0 && len <= stride && len <= BUFFER_SIZE {
                let frame = unsafe {
                    core::slice::from_raw_parts(self.rx_buffer(self.rx_cur) as *const u8, len)
                };
                let verdict = self.classify_rx(status, errors, frame);
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        frame.as_ptr(),
                        out.as_mut_ptr().add(got * stride),
                        len,
                    );
                }
                lens[got] = len;
                if let Some(slot) = csums.get_mut(got) {
                    *slot = verdict as u8;
                }
                got += 1;
            } else if len > 0 {
                // Multi-descriptor or oversized frame: the stack has no
                // reassembly, so account it as an error and continue.
                self.stats.rx_errors += 1;
            }
            if errors != 0 {
                self.stats.rx_errors += 1;
            }
            unsafe {
                (*d).status = 0;
                (*d).length = 0;
                (*d).addr = self.rx_buffer(self.rx_cur);
            }
            // Hand the descriptor back to the NIC.
            self.reg_write(RDT, self.rx_cur as u32);
            self.rx_cur = (self.rx_cur + 1) % RX_RING;
        }
        got
    }

    /// Single-frame compatibility wrapper used by `NetDevice::recv_frame`.
    pub fn poll(&mut self, out: &mut [u8]) -> Option<usize> {
        let mut lens = [0usize; 1];
        if self.poll_batch(out, out.len().min(BUFFER_SIZE), 1, &mut lens) == 1 {
            Some(lens[0])
        } else {
            None
        }
    }

    /// Validate the frame just copied into TX slot `idx` and seed its L4
    /// checksum field with the IPv4 pseudo-header sum.  Returns the plan when
    /// hardware insertion will be used.  An eligible frame with offload
    /// disabled is counted as a software fallback; an ineligible frame keeps
    /// the checksum `net.rs` already computed and is not counted either way.
    fn prepare_tx_offload(&mut self, idx: usize, total: usize) -> Option<TxCsumPlan> {
        let ptr = self.tx_buffer(idx) as *mut u8;
        let plan = unsafe {
            analyze_tx_frame(core::slice::from_raw_parts(ptr as *const u8, total))
        };
        let plan = plan?;
        if !self.offload_enabled {
            self.offload.tx_csum_fallback = self.offload.tx_csum_fallback.saturating_add(1);
            return None;
        }
        unsafe {
            let field = plan.pseudo.to_be_bytes();
            core::ptr::copy_nonoverlapping(field.as_ptr(), ptr.add(plan.csum_off as usize), 2);
        }
        self.offload.tx_csum_offload = self.offload.tx_csum_offload.saturating_add(1);
        Some(plan)
    }

    /// Copy header/payload pieces into one TX buffer and post it.  Payload is
    /// copied exactly once and the completion is not waited for; the ring is
    /// reclaimed on the next transmit/poll, and only a nearly full ring waits
    /// (bounded) for the oldest descriptor.  IPv4 TCP/UDP frames get a context
    /// descriptor and an advanced data descriptor; everything else keeps the
    /// legacy descriptor shape.
    pub fn transmit_parts(&mut self, parts: &[&[u8]]) -> Result<(), NetError> {
        if !self.present {
            return Err(NetError::NoDevice);
        }
        let total: usize = parts.iter().map(|p| p.len()).sum();
        if total == 0 || total > MAX_FRAME || total > BUFFER_SIZE {
            return Err(NetError::FrameTooLarge);
        }
        if !self.link {
            return Err(NetError::LinkDown);
        }
        self.reclaim_tx();
        // Two slots are reserved even for the legacy path so the decision to
        // insert a context descriptor cannot run the ring over.
        if self.tx_count + 2 > TX_RING {
            let start = crate::pit::tsc();
            loop {
                self.reclaim_tx();
                if self.tx_count + 2 <= TX_RING {
                    break;
                }
                if tsc_elapsed_ms(start) > TX_FULL_WAIT_MS {
                    self.stats.tx_errors += 1;
                    return Err(NetError::Timeout);
                }
                core::hint::spin_loop();
            }
        }
        let idx = self.tx_cur;
        unsafe {
            let mut dst = self.tx_buffer(idx) as *mut u8;
            for p in parts {
                core::ptr::copy_nonoverlapping(p.as_ptr(), dst, p.len());
                dst = dst.add(p.len());
            }
        }
        let plan = self.prepare_tx_offload(idx, total);
        let slots = if plan.is_some() { 2usize } else { 1usize };
        let data_idx = (idx + slots - 1) % TX_RING;
        unsafe {
            if let Some(p) = plan {
                let c = self.tx_desc(idx) as *mut TxCtxDesc;
                (*c).lower_setup = 0;
                (*c).upper_setup =
                    p.l4_off as u32 | ((p.csum_off as u32) << 8);
                (*c).cmd_and_length = TX_CTX_DEXT | if p.tcp { TX_CTX_TCP } else { 0 };
                (*c).tcp_seg_setup = 0;
                self.tx_is_ctx[idx] = true;
            } else {
                self.tx_is_ctx[idx] = false;
            }
            let d = self.tx_desc(data_idx);
            (*d).addr = self.tx_buffer(idx);
            (*d).length = total as u16;
            (*d).cso = if plan.is_some() { TX_CSO_DTYP_D } else { 0 };
            (*d).cmd = if plan.is_some() {
                TX_CMD_EOP | TX_CMD_IFCS | TX_CMD_RS | TX_CMD_DEXT
            } else {
                TX_CMD_EOP | TX_CMD_IFCS | TX_CMD_RS
            };
            (*d).status = 0;
            (*d).css = if plan.is_some() { TX_POPTS_TXSM } else { 0 };
            (*d).special = 0;
            self.tx_is_ctx[data_idx] = false;
        }
        self.reg_write(TDT, ((idx + slots) % TX_RING) as u32);
        self.tx_cur = (idx + slots) % TX_RING;
        self.tx_count += slots;
        self.stats.tx_packets += 1;
        self.stats.tx_bytes += total as u64;
        Ok(())
    }

    /// Single-buffer form used by ARP/NDP and the `NetDevice` trait.
    pub fn transmit(&mut self, frame: &[u8]) -> Result<(), NetError> {
        self.transmit_parts(&[frame])
    }

    pub fn link_up(&self) -> bool {
        self.present && self.link
    }

    /// Live STATUS.LU sample, used by the stack's link debouncer.  `link_up`
    /// reports the value latched at probe/refresh; this method never hides a
    /// cable change behind that cache.
    pub fn current_link(&self) -> bool {
        self.present && self.reg_read(STATUS) & 0x2 != 0
    }

    pub fn mac_address(&self) -> [u8; 6] {
        self.mac
    }

    pub fn statistics(&self) -> NetStats {
        self.stats
    }

    /// Hardware "missed packets" and "received no buffers" counters.  They are
    /// the only way to see an RX-ring overrun: QEMU drops the frame before a
    /// descriptor exists, so `stats.rx_errors` stays zero.
    pub fn missed_packets(&self) -> u32 {
        if !self.present {
            return 0;
        }
        self.reg_read(MPC)
    }

    pub fn rx_no_buffers(&self) -> u32 {
        if !self.present {
            return 0;
        }
        self.reg_read(RNBC)
    }

    /// Re-read the link bit; QEMU user networking comes up after boot.  Also
    /// reaps completed TX descriptors so the ring does not stay full while the
    /// stack is idle.
    pub fn refresh_link(&mut self) -> bool {
        if !self.present {
            return false;
        }
        self.reclaim_tx();
        let status = self.reg_read(STATUS);
        self.link = status & 0x2 != 0;
        self.link
    }
}

impl NetDevice for E1000 {
    fn mac(&self) -> [u8; 6] {
        self.mac
    }

    fn link(&self) -> bool {
        self.link_up()
    }

    fn send_frame(&mut self, frame: &[u8]) -> Result<(), NetError> {
        self.transmit(frame)
    }

    fn recv_frame(&mut self, out: &mut [u8]) -> Option<usize> {
        self.poll(out)
    }

    fn stats(&self) -> NetStats {
        self.stats
    }
}
