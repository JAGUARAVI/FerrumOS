//! Intel e1000 (82540EM and relatives) driver: poll-mode RX/TX, MMIO BAR,
//! descriptor rings in PMM memory, MAC from RAL/RAH.
//!
//! QEMU's `-device e1000` exposes an 82540EM at a 128 KiB memory BAR below
//! 4 GiB, so the kernel's identity map can be used directly. A BAR above the
//! 8 GiB identity window is mapped into the kernel device window instead.

use crate::pci::{self, PciDevice};
use crate::pmm;
use crate::vmm;
use core::ptr::{read_volatile, write_volatile};

/// Receive descriptors.  A scaled TCP peer may keep 98 KiB in flight (the
/// 96 KiB receive ring advertised with shift 1), which does not fit the old
/// 32-buffer (64 KiB) ring; a permitted burst could outrun it and the capture
/// showed duplicate segments and a stalled download.  128 buffers (256 KiB)
/// cover the whole advertised window with headroom.
pub const RX_RING: usize = 128;
pub const TX_RING: usize = 32;
pub const BUFFER_SIZE: usize = 2048;
pub const MAX_FRAME: usize = 1518;
/// Only a completely full TX ring waits, and only this long.  Completion is
/// reclaimed lazily (on the next poll/transmit), so the normal path posts the
/// descriptor and returns instead of spinning for the DD bit under the global
/// network lock.
const TX_FULL_WAIT_MS: u64 = 2;

const DEVICE_WINDOW: u64 = 0xFFFF_C000_0000_0000;

// Register offsets
const CTRL: u32 = 0x0000;
const STATUS: u32 = 0x0008;
const EERD: u32 = 0x0014;
const ICR: u32 = 0x00C0;
const IMS: u32 = 0x00D0;
const IMC: u32 = 0x00D8;
const RCTL: u32 = 0x0100;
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

const TCTL_EN: u32 = 1 << 1;
const TCTL_PSP: u32 = 1 << 3;
const TCTL_CT: u32 = 0x0F << 4;
const TCTL_COLD: u32 = 0x40 << 12;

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

const RX_STATUS_DD: u8 = 0x01;
const RX_STATUS_EOP: u8 = 0x02;
const TX_CMD_EOP: u8 = 0x01;
const TX_CMD_IFCS: u8 = 0x02;
const TX_CMD_RS: u8 = 0x08;
const TX_STATUS_DD: u8 = 0x01;

// A descriptor is 16 bytes on the wire. Getting this wrong shifts cmd/status
// and the hardware never sets DD.
const _: () = assert!(core::mem::size_of::<RxDesc>() == 16);
const _: () = assert!(core::mem::size_of::<TxDesc>() == 16);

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
    stats: NetStats,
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
            stats: NetStats::empty(),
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
        // Mask every interrupt: this driver polls.
        self.reg_write(IMC, 0xFFFF_FFFF);
        let _ = self.reg_read(ICR);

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
            if self.tx_status(self.tx_head) & TX_STATUS_DD == 0 {
                break;
            }
            unsafe {
                (*self.tx_desc(self.tx_head)).status = 0;
            }
            self.tx_head = (self.tx_head + 1) % TX_RING;
            self.tx_count -= 1;
        }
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
            if len > 0 {
                self.stats.rx_packets += 1;
                self.stats.rx_bytes += len as u64;
            }
            if status & RX_STATUS_EOP != 0 && len > 0 && len <= stride && len <= BUFFER_SIZE {
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        self.rx_buffer(self.rx_cur) as *const u8,
                        out.as_mut_ptr().add(got * stride),
                        len,
                    );
                }
                lens[got] = len;
                got += 1;
            } else if len > 0 {
                // Multi-descriptor or oversized frame: the stack has no
                // reassembly, so account it as an error and continue.
                self.stats.rx_errors += 1;
            }
            if unsafe { read_volatile(&(*d).errors) } != 0 {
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

    /// Copy header/payload pieces into one TX buffer and post it.  Payload is
    /// copied exactly once and the completion is not waited for; the ring is
    /// reclaimed on the next transmit/poll, and only a completely full ring
    /// waits (bounded) for the oldest descriptor.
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
        if self.tx_count == TX_RING {
            let start = crate::pit::tsc();
            loop {
                self.reclaim_tx();
                if self.tx_count < TX_RING {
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
            let d = self.tx_desc(idx);
            (*d).addr = self.tx_buffer(idx);
            (*d).length = total as u16;
            (*d).cso = 0;
            (*d).cmd = TX_CMD_EOP | TX_CMD_IFCS | TX_CMD_RS;
            (*d).status = 0;
            (*d).css = 0;
            (*d).special = 0;
        }
        self.reg_write(TDT, ((idx + 1) % TX_RING) as u32);
        self.tx_cur = (idx + 1) % TX_RING;
        self.tx_count += 1;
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
