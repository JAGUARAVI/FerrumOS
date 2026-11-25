//! Realtek RTL8139 PCI Fast Ethernet driver: poll-mode RX/TX over the
//! legacy I/O BAR, a 64 KiB receive ring, four transmit buffers and 32-bit
//! bus-master DMA.
//!
//! The RTL8139 is a conventional PCI function (vendor `0x10EC`, device
//! `0x8139`) with an I/O BAR and a 32-bit DMA address limit.  Its rings are
//! therefore allocated below 4 GiB with `pmm::alloc_contig_below`; MMIO is
//! not involved at all.  RX is a byte ring whose 4-byte packet headers and
//! payloads may wrap, so header reads and payload copies are split at the
//! ring end instead of assuming a contiguous packet.
//!
//! This is deliberately a bounded polled driver: no PCI interrupt, MSI,
//! NAPI, checksum/TSO offload, VLAN tag stripping, C+ descriptor mode or
//! multiple queues.  Link state is sampled from the Media Status register
//! and is reported by the network stack's link-change tracker.

use crate::e1000::{NetDevice, NetError, NetStats, MAX_FRAME};
use crate::io::{inb, inl, inw, outb, outl, outw};
use crate::pci::{self, PciDevice};
use crate::pmm;
use core::sync::atomic::{fence, Ordering};

pub const RTL8139_VENDOR: u16 = 0x10EC;
pub const RTL8139_DEVICE: u16 = 0x8139;

/// 64 KiB receive ring plus 16 bytes of the hardware's nominal wrap
/// allowance.  The ring itself is a power of two so all indexes use a mask.
const RX_RING_SIZE: usize = 64 * 1024;
const RX_ALLOC: usize = RX_RING_SIZE + 16;
const RX_PAGES: usize = (RX_ALLOC + 4095) / 4096;

const TX_SLOTS: usize = 4;
const TX_BUF_SIZE: usize = 2048;
const TX_PAGES: usize = TX_SLOTS * TX_BUF_SIZE / 4096;
/// A completely full TX ring waits at most this long for the oldest
/// descriptor.  The normal path never reaps synchronously.
const TX_FULL_WAIT_MS: u64 = 2;

// Register offsets (byte offsets from the I/O BAR).
const IDR0: u16 = 0x00;
const TSD0: u16 = 0x10;
const TSAD0: u16 = 0x20;
const RBSTART: u16 = 0x30;
const CR: u16 = 0x37;
const CAPR: u16 = 0x38;
const CBR: u16 = 0x3A;
const IMR: u16 = 0x3C;
const ISR: u16 = 0x3E;
const TCR: u16 = 0x40;
const RCR: u16 = 0x44;
const RX_MISSED: u16 = 0x4C;
const CFG9346: u16 = 0x50;
const CONFIG1: u16 = 0x52;
const MSR: u16 = 0x58;
const HLTCLK: u16 = 0x5B;

// Chip command bits.
const CR_RST: u8 = 0x10;
const CR_RX_EN: u8 = 0x08;
const CR_TX_EN: u8 = 0x04;

// Receive configuration: accept broadcast/multicast/our address/all, 64 KiB
// ring, WRAP enabled so a packet crossing the ring end continues at offset 0.
// The driver's header and payload readers split at the ring end, so both the
// wrapped and contiguous controller behaviours are handled.
const RCR_ACCEPT: u32 = 0x0F;
const RCR_RBLEN_64K: u32 = (1 << 11) | (1 << 12);
const RCR_WRAP: u32 = 1 << 7;
const RCR_VALUE: u32 = RCR_ACCEPT | RCR_RBLEN_64K | RCR_WRAP;

// Transmit configuration: 9.6 us inter-frame gap, 1024-byte DMA burst,
// 16 retries.  The device ignores writes while TX is disabled.
const TCR_VALUE: u32 = 0x0300_0700;

// Transmit status bits.
const TSD_TOK: u32 = 1 << 15;
const TSD_TUN: u32 = 1 << 14;
const TSD_HOST_OWNS: u32 = 1 << 13;
const TSD_TABT: u32 = 1 << 12;
const TSD_OUT_OF_WINDOW: u32 = 1 << 29;
const TSD_ABORTED: u32 = 1 << 30;
const TSD_CARRIER_LOST: u32 = 1 << 31;

// Media status: bit 2 is LINKB, set when the link has failed.
const MSR_LINKB: u8 = 0x04;

// Interrupt status bits.  The driver polls and keeps IMR zero; these are
// only read to accumulate diagnostics.
const ISR_RX_ERR: u16 = 0x02;
const ISR_TX_ERR: u16 = 0x08;
const ISR_RX_OVERFLOW: u16 = 0x10;
const ISR_RX_FIFO_OVER: u16 = 0x40;

// Packet header status bits inside the receive ring.
const RX_STATUS_OK: u16 = 0x0001;
const RX_STATUS_ERR: u16 = 0x003E; // alignment, CRC, too-long, runt, bad symbol

#[inline]
fn tsc_elapsed_ms(start: u64) -> u64 {
    let hz = crate::pit::tsc_hz().max(1);
    crate::pit::tsc().wrapping_sub(start).wrapping_mul(1000) / hz
}

#[derive(Clone, Copy)]
pub struct Rtl8139 {
    io: u16,
    mac: [u8; 6],
    rx_phys: u64,
    tx_phys: u64,
    /// Next unread packet offset in the RX ring (the driver's CAPR + 16).
    rx_pos: usize,
    tx_cur: usize,
    tx_head: usize,
    tx_count: usize,
    stats: NetStats,
    rx_missed: u64,
    dev: PciDevice,
    present: bool,
}

impl Rtl8139 {
    pub const fn empty() -> Self {
        Rtl8139 {
            io: 0,
            mac: [0; 6],
            rx_phys: 0,
            tx_phys: 0,
            rx_pos: 0,
            tx_cur: 0,
            tx_head: 0,
            tx_count: 0,
            stats: NetStats::empty(),
            rx_missed: 0,
            dev: PciDevice::empty(),
            present: false,
        }
    }

    #[inline]
    fn reg8(&self, offset: u16) -> u8 {
        unsafe { inb(self.io + offset) }
    }

    #[inline]
    fn reg16(&self, offset: u16) -> u16 {
        unsafe { inw(self.io + offset) }
    }

    #[inline]
    fn reg32(&self, offset: u16) -> u32 {
        unsafe { inl(self.io + offset) }
    }

    #[inline]
    fn write8(&self, offset: u16, value: u8) {
        unsafe { outb(self.io + offset, value) }
    }

    #[inline]
    fn write16(&self, offset: u16, value: u16) {
        unsafe { outw(self.io + offset, value) }
    }

    #[inline]
    fn write32(&self, offset: u16, value: u32) {
        unsafe { outl(self.io + offset, value) }
    }

    fn read_mac(&self) -> [u8; 6] {
        let mut mac = [0u8; 6];
        for (i, b) in mac.iter_mut().enumerate() {
            *b = self.reg8(IDR0 + i as u16);
        }
        mac
    }

    /// Probe the PCI bus, claim the I/O BAR and bring the receiver and
    /// transmitter up.  The device is left with every interrupt masked.
    pub unsafe fn init(&mut self) -> Result<(), NetError> {
        let Some(dev) = pci::find_rtl8139() else {
            self.present = false;
            return Err(NetError::NoDevice);
        };
        self.init_dev(dev)
    }

    /// Bring up one specific enumerated RTL8139 function.
    pub unsafe fn init_dev(&mut self, dev: PciDevice) -> Result<(), NetError> {
        let Some(io) = pci::io_bar(&dev, 0) else {
            self.present = false;
            return Err(NetError::NoDevice);
        };
        // The register file is 256 bytes; the BAR must fit the 16-bit port
        // space.  A bare unassigned BAR or a memory BAR is not usable.
        if io == 0 || io > 0xFF00 {
            self.present = false;
            return Err(NetError::NoDevice);
        }
        pci::set_command(
            &dev,
            pci::command(&dev) | pci::COMMAND_IO | pci::COMMAND_BUS_MASTER,
        );
        self.dev = dev;
        self.io = io;

        // Soft reset.  The chip clears the RST bit when it is ready.
        self.write8(CR, CR_RST);
        let start = crate::pit::tsc();
        while self.reg8(CR) & CR_RST != 0 {
            if tsc_elapsed_ms(start) > 1000 {
                self.present = false;
                return Err(NetError::Timeout);
            }
            core::hint::spin_loop();
        }
        // Some boards gate the clock until this character is written.
        self.write8(HLTCLK, b'R');

        // Make sure the I/O decode is enabled in Config1 (PIO bit), since
        // this driver never touches the memory BAR window.
        self.write8(CFG9346, 0xC0);
        self.write8(CONFIG1, self.reg8(CONFIG1) | 0x0C);
        self.write8(CFG9346, 0x00);

        self.mac = self.read_mac();
        let valid = self.mac.iter().any(|&b| b != 0)
            && self.mac.iter().any(|&b| b != 0xff)
            && self.mac[0] & 1 == 0;
        if !valid {
            self.present = false;
            return Err(NetError::NoDevice);
        }

        // 32-bit DMA: both rings must be below 4 GiB even on a large machine.
        let rx = pmm::alloc_contig_below(RX_PAGES, 1u64 << 32)
            .ok_or(NetError::NoBuffers)?;
        let tx = pmm::alloc_contig_below(TX_PAGES, 1u64 << 32)
            .ok_or(NetError::NoBuffers)?;
        core::ptr::write_bytes(rx as *mut u8, 0, RX_PAGES * 4096);
        core::ptr::write_bytes(tx as *mut u8, 0, TX_PAGES * 4096);
        self.rx_phys = rx;
        self.tx_phys = tx;

        // Program the receive ring before enabling RX.  Writing RCR resets
        // the hardware's CBR/CAPR ring pointers.
        self.write32(RBSTART, rx as u32);
        self.write32(RCR, RCR_VALUE);

        // Mask interrupts and clear any latched status.
        self.write16(IMR, 0);
        self.write16(ISR, 0xFFFF);

        // Transmit descriptors point at four fixed 2 KiB buffers.
        for i in 0..TX_SLOTS {
            self.write32(TSAD0 + (i as u16) * 4, (tx as u32) + (i * TX_BUF_SIZE) as u32);
            // Host-owned, no pending frame.  On QEMU this also covers the
            // reset value; on real silicon it makes the ownership explicit.
            self.write32(TSD0 + (i as u16) * 4, TSD_HOST_OWNS);
        }

        // Enable receiver and transmitter, then program TX configuration
        // (the chip ignores TCR writes while TX is disabled).
        self.write8(CR, CR_RX_EN | CR_TX_EN);
        self.write32(TCR, TCR_VALUE);

        // CAPR is stored off by 16 by the hardware: 0xFFF0 means "read
        // pointer at start of ring".  rx_pos is the corresponding absolute
        // offset.
        self.rx_pos = 0;
        self.write16(CAPR, 0xFFF0);
        self.tx_cur = 0;
        self.tx_head = 0;
        self.tx_count = 0;
        self.stats = NetStats::empty();
        self.rx_missed = 0;
        self.present = true;
        Ok(())
    }

    pub fn present(&self) -> bool {
        self.present
    }

    pub fn pci(&self) -> PciDevice {
        self.dev
    }

    pub fn io_base(&self) -> u16 {
        self.io
    }

    pub fn mac_address(&self) -> [u8; 6] {
        self.mac
    }

    /// Media Status bit 2 is inverse link state: set means link failure.
    pub fn link_up(&self) -> bool {
        self.present && self.reg8(MSR) & MSR_LINKB == 0
    }

    pub fn refresh_link(&mut self) -> bool {
        self.link_up()
    }

    pub fn statistics(&self) -> NetStats {
        self.stats
    }

    /// Accumulated hardware "missed packet" counter.  Reading RxMissed
    /// clears it on the real chip, so the driver latches it into a monotonic
    /// counter instead of exposing a value that resets under observation.
    pub fn missed_packets(&self) -> u32 {
        self.rx_missed.min(u32::MAX as u64) as u32
    }

    /// RTL8139 has no "received no buffers" counter; ring overruns appear in
    /// RxMissed / ISR instead.
    pub fn rx_no_buffers(&self) -> u32 {
        0
    }

    #[inline]
    fn rx_addr(&self, offset: usize) -> *const u8 {
        (self.rx_phys + (offset & (RX_RING_SIZE - 1)) as u64) as *const u8
    }

    #[inline]
    fn rx_read_u8(&self, offset: usize) -> u8 {
        unsafe { core::ptr::read_volatile(self.rx_addr(offset)) }
    }

    fn rx_read_u16(&self, offset: usize) -> u16 {
        self.rx_read_u8(offset) as u16
            | ((self.rx_read_u8(offset.wrapping_add(1)) as u16) << 8)
    }

    fn rx_copy(&self, offset: usize, dst: &mut [u8]) {
        let mut done = 0usize;
        let mut pos = offset & (RX_RING_SIZE - 1);
        while done < dst.len() {
            let n = (dst.len() - done).min(RX_RING_SIZE - pos);
            unsafe {
                core::ptr::copy_nonoverlapping(
                    (self.rx_phys + pos as u64) as *const u8,
                    dst.as_mut_ptr().add(done),
                    n,
                );
            }
            done += n;
            pos = (pos + n) & (RX_RING_SIZE - 1);
        }
    }

    /// Latch and clear the device's missed-packet counter, and collect
    /// interrupt-status error bits.  Bounded: fixed register reads only.
    fn update_hw_counters(&mut self) {
        let missed = self.reg32(RX_MISSED) & 0x00FF_FFFF;
        if missed != 0 {
            self.rx_missed = self.rx_missed.saturating_add(missed as u64);
            // Writing the register clears it.
            self.write32(RX_MISSED, 0);
        }
        let isr = self.reg16(ISR);
        if isr != 0 {
            if isr & (ISR_RX_ERR | ISR_RX_OVERFLOW | ISR_RX_FIFO_OVER) != 0 {
                self.stats.rx_errors = self.stats.rx_errors.saturating_add(1);
            }
            if isr & ISR_TX_ERR != 0 {
                self.stats.tx_errors = self.stats.tx_errors.saturating_add(1);
            }
            // Write-one-to-clear for every latched bit.
            self.write16(ISR, isr);
        }
    }

    /// Reap completed transmit descriptors without waiting.  A descriptor is
    /// complete on TxStatOK, or on a terminal underrun/abort/carrier error.
    pub fn reclaim_tx(&mut self) {
        if !self.present {
            return;
        }
        while self.tx_count > 0 {
            let status = self.reg32(TSD0 + (self.tx_head as u16) * 4);
            let done = status
                & (TSD_TOK | TSD_TUN | TSD_TABT | TSD_OUT_OF_WINDOW
                    | TSD_ABORTED | TSD_CARRIER_LOST)
                != 0;
            if !done {
                break;
            }
            if status & TSD_TOK == 0 {
                self.stats.tx_errors = self.stats.tx_errors.saturating_add(1);
            }
            // Mark the slot host-owned so a later zero/size write cannot be
            // mistaken for an outstanding frame.
            self.write32(TSD0 + (self.tx_head as u16) * 4, TSD_HOST_OWNS);
            self.tx_head = (self.tx_head + 1) % TX_SLOTS;
            self.tx_count -= 1;
        }
    }

    #[inline]
    fn tx_buffer(&self, idx: usize) -> u64 {
        self.tx_phys + (idx * TX_BUF_SIZE) as u64
    }

    pub fn poll_batch(
        &mut self,
        out: &mut [u8],
        stride: usize,
        max: usize,
        lens: &mut [usize],
    ) -> usize {
        if !self.present
            || stride > MAX_FRAME
            || max > lens.len()
            || out.len() < stride.saturating_mul(max)
        {
            return 0;
        }
        self.reclaim_tx();
        self.update_hw_counters();
        let mut got = 0usize;
        let mut guard = 0usize;
        while got < max && guard < 64 {
            guard += 1;
            let cbr = self.reg16(CBR) as usize & (RX_RING_SIZE - 1);
            if cbr == self.rx_pos {
                break;
            }
            let start = self.rx_pos;
            let status = self.rx_read_u16(start);
            let pkt_len = self.rx_read_u16(start.wrapping_add(2)) as usize;
            if status == 0 && pkt_len == 0 {
                // A header is only considered ready once the device has
                // written at least the status word; retry on the next poll.
                break;
            }
            if pkt_len < 4 || pkt_len > RX_RING_SIZE {
                // The length cannot describe this ring.  Resynchronise at
                // the device write pointer rather than walking garbage.
                self.stats.rx_errors = self.stats.rx_errors.saturating_add(1);
                self.rx_pos = cbr;
                self.write16(CAPR, (cbr as u16).wrapping_sub(16));
                break;
            }
            let frame_len = pkt_len - 4; // strip the Ethernet CRC
            let bad = status & RX_STATUS_OK == 0 || status & RX_STATUS_ERR != 0;
            if bad || frame_len == 0 || frame_len > stride || frame_len > MAX_FRAME {
                self.stats.rx_errors = self.stats.rx_errors.saturating_add(1);
            } else {
                self.rx_copy(start.wrapping_add(4), &mut out[got * stride..got * stride + frame_len]);
                lens[got] = frame_len;
                got += 1;
                self.stats.rx_packets = self.stats.rx_packets.saturating_add(1);
                self.stats.rx_bytes = self.stats.rx_bytes.saturating_add(frame_len as u64);
            }
            // Advance over header + payload + CRC, 4-byte aligned, exactly
            // like the controller's own ring pointer.
            self.rx_pos =
                (start.wrapping_add(4 + pkt_len).wrapping_add(3)) & !3 & (RX_RING_SIZE - 1);
            self.write16(CAPR, (self.rx_pos as u16).wrapping_sub(16));
        }
        got
    }

    pub fn poll(&mut self, out: &mut [u8]) -> Option<usize> {
        let mut lens = [0usize; 1];
        if self.poll_batch(out, out.len().min(MAX_FRAME), 1, &mut lens) == 1 {
            Some(lens[0])
        } else {
            None
        }
    }

    pub fn transmit_parts(&mut self, parts: &[&[u8]]) -> Result<(), NetError> {
        if !self.present {
            return Err(NetError::NoDevice);
        }
        let total: usize = parts.iter().map(|p| p.len()).sum();
        if total == 0 || total > MAX_FRAME || total > TX_BUF_SIZE {
            return Err(NetError::FrameTooLarge);
        }
        if !self.link_up() {
            return Err(NetError::LinkDown);
        }
        self.reclaim_tx();
        if self.tx_count == TX_SLOTS {
            let start = crate::pit::tsc();
            loop {
                self.reclaim_tx();
                if self.tx_count < TX_SLOTS {
                    break;
                }
                if tsc_elapsed_ms(start) > TX_FULL_WAIT_MS {
                    self.stats.tx_errors = self.stats.tx_errors.saturating_add(1);
                    return Err(NetError::Timeout);
                }
                core::hint::spin_loop();
            }
        }
        let idx = self.tx_cur;
        // Ethernet minimum frame is 60 bytes without FCS; pad short ARP
        // frames in the DMA buffer so the wire length is legal.
        let wire_len = total.max(60);
        unsafe {
            let mut dst = self.tx_buffer(idx) as *mut u8;
            for p in parts {
                core::ptr::copy_nonoverlapping(p.as_ptr(), dst, p.len());
                dst = dst.add(p.len());
            }
            if wire_len > total {
                core::ptr::write_bytes(dst, 0, wire_len - total);
            }
        }
        // The ring buffer copy must be visible before ownership is passed to
        // the device.  x86 stores are ordered, but keep the compiler and the
        // volatile TSD write in program order.
        fence(Ordering::SeqCst);
        self.write32(TSAD0 + (idx as u16) * 4, self.tx_buffer(idx) as u32);
        // Clearing OWN (bit 13) with a non-zero size starts transmission.
        self.write32(TSD0 + (idx as u16) * 4, wire_len as u32);
        self.tx_cur = (idx + 1) % TX_SLOTS;
        self.tx_count += 1;
        self.stats.tx_packets = self.stats.tx_packets.saturating_add(1);
        self.stats.tx_bytes = self.stats.tx_bytes.saturating_add(wire_len as u64);
        Ok(())
    }

    pub fn transmit(&mut self, frame: &[u8]) -> Result<(), NetError> {
        self.transmit_parts(&[frame])
    }
}

impl NetDevice for Rtl8139 {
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
