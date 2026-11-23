//! virtio-net driver (virtio 1.0 modern PCI), split RX/TX queues, polled.
//!
//! Queue 0 receives, queue 1 transmits.  The driver negotiates only
//! `VIRTIO_NET_F_MAC` and `VIRTIO_NET_F_STATUS`; it deliberately does **not**
//! negotiate mergeable RX buffers, checksum/TSO offloads, VLAN, control
//! virtqueues, multi-queue or packed rings.  Each RX descriptor owns one
//! 2048-byte buffer and each TX request is one buffer containing the 10-byte
//! virtio-net header followed by the Ethernet frame.
//!
//! Completion is polled from the used rings.  No MSI/MSI-X vector and no
//! interrupt is requested; reading the ISR byte is only done to deassert a
//! possible INTx line on real hardware.

use crate::e1000::{NetError, NetStats, MAX_FRAME};
use crate::pci::{self, PciDevice};
use crate::virtio::{self, Queue, Transport};

pub const RX_QUEUE: u16 = 0;
pub const TX_QUEUE: u16 = 1;
const QUEUE_SIZE: u16 = 64;
const BUF_SIZE: usize = 2048;
/// Modern virtio-net header: 10 bytes plus the (unused, because
/// `MRG_RXBUF` is not negotiated) `num_buffers` field.  QEMU's
/// `virtio_net_set_mrg_rx_bufs(..., version_1=1, ...)` selects this size.
const HDR_LEN: usize = 12;
const RX_PAGES: usize = QUEUE_SIZE as usize * BUF_SIZE / 4096;
const TX_PAGES: usize = QUEUE_SIZE as usize * BUF_SIZE / 4096;
const TX_TIMEOUT_MS: u64 = 250;
const MAX_RECOVERIES: u32 = 2;

const VIRTIO_NET_F_MAC: u32 = 1 << 5;
const VIRTIO_NET_F_STATUS: u32 = 1 << 16;
const WANT_LO: u32 = VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS;
const WINDOW: u64 = virtio::WINDOW_BASE + 8 * virtio::WINDOW_STRIDE;

#[derive(Clone, Copy)]
pub struct VirtioNet {
    present: bool,
    transport: Transport,
    rx: Queue,
    tx: Queue,
    mac: [u8; 6],
    link: bool,
    has_status: bool,
    rx_pa: u64,
    tx_pa: u64,
    tx_next: u16,
    stats: NetStats,
    recoveries: u32,
    pci: PciDevice,
}

impl VirtioNet {
    pub const fn empty() -> Self {
        VirtioNet {
            present: false,
            transport: Transport::empty(),
            rx: Queue::empty(),
            tx: Queue::empty(),
            mac: [0; 6],
            link: false,
            has_status: false,
            rx_pa: 0,
            tx_pa: 0,
            tx_next: 0,
            stats: NetStats::empty(),
            recoveries: 0,
            pci: PciDevice::empty(),
        }
    }

    pub unsafe fn init(&mut self) -> Result<(), NetError> {
        let mut out = [PciDevice::empty(); pci::MAX_DEVICES];
        let n = pci::list(&mut out);
        for dev in out[..n].iter() {
            if dev.vendor != virtio::VIRTIO_VENDOR {
                continue;
            }
            if dev.device != virtio::PCI_MODERN_NET && dev.device != virtio::PCI_LEGACY_NET {
                continue;
            }
            if let Some(v) = Self::probe(dev) {
                *self = v;
                self.present = true;
                self.refresh_link();
                crate::kprintln!(
                    "  net: virtio-net at PCI {:02x}:{:02x}.{} mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} link {}",
                    dev.bus,
                    dev.dev,
                    dev.func,
                    self.mac[0],
                    self.mac[1],
                    self.mac[2],
                    self.mac[3],
                    self.mac[4],
                    self.mac[5],
                    if self.link { "up" } else { "down" }
                );
                return Ok(());
            }
            crate::kprintln!(
                "  net: virtio-net {:02x}:{:02x}.{} has no usable modern capabilities (legacy-only is unsupported)",
                dev.bus,
                dev.dev,
                dev.func
            );
        }
        Err(NetError::NoDevice)
    }

    unsafe fn probe(dev: &PciDevice) -> Option<VirtioNet> {
        let mut t = Transport::probe(dev, virtio::VIRTIO_ID_NET, WINDOW)?;
        if !t.begin(WANT_LO, 0) {
            crate::kprintln!("  net: virtio-net feature negotiation failed");
            return None;
        }
        let (lo, _hi) = t.negotiated_features();
        if t.num_queues() < 2 {
            t.fail();
            return None;
        }
        let rx = t.setup_queue(RX_QUEUE, QUEUE_SIZE)?;
        let tx = t.setup_queue(TX_QUEUE, QUEUE_SIZE)?;
        t.finish();

        let mut mac = [0u8; 6];
        for (i, b) in mac.iter_mut().enumerate() {
            *b = t.cfg8(i as u32).unwrap_or(0);
        }
        if lo & VIRTIO_NET_F_MAC == 0 || mac == [0; 6] || mac[0] & 1 != 0 {
            // A multicast/zero MAC cannot be used for ARP.  QEMU always
            // offers VIRTIO_NET_F_MAC; derive a locally administered address
            // for devices that do not, and say so in the boot log.
            let sum = dev.bus as u16 ^ (dev.dev as u16) << 3 ^ (dev.func as u16) << 7;
            mac = [
                0x02,
                0x54,
                (sum >> 8) as u8,
                sum as u8,
                0x56,
                0x78,
            ];
            crate::kprintln!(
                "  net: virtio-net has no usable MAC feature, using locally administered {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
            );
        }

        let rx_pa = crate::pmm::alloc_contig(RX_PAGES)?;
        let tx_pa = crate::pmm::alloc_contig(TX_PAGES)?;
        let mut v = VirtioNet {
            present: true,
            transport: t,
            rx,
            tx,
            mac,
            link: false,
            has_status: lo & VIRTIO_NET_F_STATUS != 0,
            rx_pa,
            tx_pa,
            tx_next: 0,
            stats: NetStats::empty(),
            recoveries: 0,
            pci: *dev,
        };
        v.post_rx_all();
        Some(v)
    }

    fn post_rx_all(&mut self) {
        let q = self.rx;
        for i in 0..q.size {
            self.transport.write_desc(
                &q,
                i,
                self.rx_pa + i as u64 * BUF_SIZE as u64,
                BUF_SIZE as u32,
                virtio::VIRTQ_DESC_F_WRITE,
                0,
            );
        }
        // Publish every descriptor in one available-ring update.
        unsafe {
            for i in 0..q.size {
                let slot = i as u64 * 2;
                core::ptr::write_volatile(
                    (q.avail_va + 4 + slot) as *mut u16,
                    i,
                );
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            core::ptr::write_volatile((q.avail_va + 2) as *mut u16, q.size);
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        }
        self.transport.notify(&q);
    }

    fn rearm_rx(&self, id: u16) {
        // One descriptor per packet; put it straight back into the available
        // ring.  `poll` notifies after the batch.
        if id >= self.rx.size {
            return;
        }
        unsafe {
            let idx =
                core::ptr::read_volatile((self.rx.avail_va + 2) as *const u16);
            let slot = (idx as usize % self.rx.size as usize) as u64;
            core::ptr::write_volatile(
                (self.rx.avail_va + 4 + slot * 2) as *mut u16,
                id,
            );
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            core::ptr::write_volatile(
                (self.rx.avail_va + 2) as *mut u16,
                idx.wrapping_add(1),
            );
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        }
    }

    pub fn present(&self) -> bool {
        self.present
    }

    pub fn pci(&self) -> PciDevice {
        self.pci
    }

    pub fn mac_address(&self) -> [u8; 6] {
        self.mac
    }

    /// Read the device status feature.  If it is absent, the link is assumed
    /// up once DRIVER_OK was accepted.
    pub fn refresh_link(&mut self) -> bool {
        if !self.present {
            self.link = false;
            return false;
        }
        if self.has_status {
            if let Some(s) = self.transport.cfg16(6) {
                self.link = s & 1 != 0;
            }
        } else {
            self.link = true;
        }
        self.link
    }

    pub fn link_up(&self) -> bool {
        // `link_up` is called from `&self` paths in the network stack; a
        // stale status for one poll interval is harmless because `poll` and
        // `netinfo` refresh it periodically.
        if !self.present {
            return false;
        }
        if self.has_status {
            self.transport.cfg16(6).map(|s| s & 1 != 0).unwrap_or(self.link)
        } else {
            true
        }
    }

    /// Drain one received frame.  The virtio-net header is consumed; the
    /// caller gets a bare Ethernet frame.
    pub fn poll(&mut self, out: &mut [u8]) -> Option<usize> {
        if !self.present {
            return None;
        }
        self.health()?;
        let mut guard = 0usize;
        loop {
            guard += 1;
            if guard > self.rx.size as usize * 2 {
                break;
            }
            let Some((id, len)) = self.transport.pop_used(&mut self.rx) else {
                break;
            };
            let id16 = id as u16;
            let len = len as usize;
            if id16 >= self.rx.size {
                self.stats.rx_errors += 1;
                continue;
            }
            let mut frame_len = 0usize;
            if len > HDR_LEN && len <= BUF_SIZE {
                frame_len = len - HDR_LEN;
                if frame_len <= out.len() {
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            (self.rx_pa + id16 as u64 * BUF_SIZE as u64 + HDR_LEN as u64)
                                as *const u8,
                            out.as_mut_ptr(),
                            frame_len,
                        );
                    }
                    self.stats.rx_packets += 1;
                    self.stats.rx_bytes += frame_len as u64;
                } else {
                    self.stats.rx_errors += 1;
                    frame_len = 0;
                }
            } else {
                self.stats.rx_errors += 1;
            }
            self.rearm_rx(id16);
            if frame_len != 0 {
                self.transport.notify(&self.rx);
                return Some(frame_len);
            }
        }
        // Re-arm batching may have published descriptors; notify once even if
        // no frame was returned (all consumed descriptors were dropped).
        self.transport.notify(&self.rx);
        None
    }

    pub fn transmit(&mut self, frame: &[u8]) -> Result<(), NetError> {
        if !self.present {
            return Err(NetError::NoDevice);
        }
        if frame.len() > MAX_FRAME || frame.len() + HDR_LEN > BUF_SIZE {
            return Err(NetError::FrameTooLarge);
        }
        if !self.link_up() {
            self.link = false;
            return Err(NetError::LinkDown);
        }
        self.health();
        if !self.present {
            return Err(NetError::NoDevice);
        }
        let q = self.tx;
        let idx = self.tx_next % q.size;
        let buf = self.tx_pa + idx as u64 * BUF_SIZE as u64;
        unsafe {
            // Header: flags/gso_type/hdr_len/gso_size/csum_start/
            // csum_offset/num_buffers.  All zero: no offloads were
            // negotiated and MRG_RXBUF is off, so num_buffers is unused.
            core::ptr::write_bytes(buf as *mut u8, 0, HDR_LEN);
            core::ptr::copy_nonoverlapping(
                frame.as_ptr(),
                (buf + HDR_LEN as u64) as *mut u8,
                frame.len(),
            );
        }
        self.transport.write_desc(
            &q,
            idx,
            buf,
            (HDR_LEN + frame.len()) as u32,
            0,
            0,
        );
        self.transport.add_avail(&q, idx);
        match self.transport.wait_used(&mut self.tx, TX_TIMEOUT_MS) {
            Some((id, _)) => {
                if id as u16 != idx {
                    self.stats.tx_errors += 1;
                    return Err(NetError::Timeout);
                }
                self.tx_next = (idx + 1) % q.size;
                self.stats.tx_packets += 1;
                self.stats.tx_bytes += frame.len() as u64;
                Ok(())
            }
            None => {
                self.stats.tx_errors += 1;
                // A wedged TX queue is not reused without a reset.
                let _ = self.recover();
                Err(NetError::Timeout)
            }
        }
    }

    pub fn statistics(&self) -> NetStats {
        self.stats
    }

    fn health(&mut self) -> Option<()> {
        if !self.present {
            return None;
        }
        let status = self.transport.status();
        if status & (virtio::STATUS_NEEDS_RESET | virtio::STATUS_FAILED) == 0 {
            return Some(());
        }
        if self.recover() {
            Some(())
        } else {
            self.present = false;
            self.link = false;
            None
        }
    }

    /// Re-run the reset/feature/queue handshake on the same mapped transport.
    /// Bounded to `MAX_RECOVERIES` so a broken device cannot loop.
    fn recover(&mut self) -> bool {
        if !self.present || self.recoveries >= MAX_RECOVERIES {
            return false;
        }
        self.recoveries += 1;
        let mut t = self.transport;
        if !t.begin(WANT_LO, 0) {
            return false;
        }
        let Some(rx) = t.setup_queue(RX_QUEUE, QUEUE_SIZE) else {
            t.fail();
            return false;
        };
        let Some(tx) = t.setup_queue(TX_QUEUE, QUEUE_SIZE) else {
            t.fail();
            return false;
        };
        t.finish();
        self.transport = t;
        self.rx = rx;
        self.tx = tx;
        self.tx_next = 0;
        self.post_rx_all();
        self.refresh_link();
        crate::kprintln!(
            "  net: virtio-net controller reset, recovery {} of {}",
            self.recoveries,
            MAX_RECOVERIES
        );
        true
    }
}

impl crate::e1000::NetDevice for VirtioNet {
    fn mac(&self) -> [u8; 6] {
        self.mac_address()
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
