//! virtio-blk driver (virtio 1.0 modern PCI), split virtqueue.
//!
//! One synchronous request chain is issued at a time:
//!
//! `request header (16 B) -> data buffer (0..64 KiB) -> status byte (1 B)`
//!
//! The data buffer is a device-visible bounce buffer; reads copy back to the
//! caller's buffer after the used ring reports completion.  This keeps the
//! DMA contract simple (the bounce allocation is physically contiguous) and
//! means the block layer may pass arbitrary kernel virtual addresses.
//!
//! The driver supports 512-byte and 4096-byte logical sectors.  The virtio
//! `capacity` field is always in 512-byte units, so the logical sector count
//! is `capacity / (sector_size / 512)`; request `sector` fields are also in
//! 512-byte units.  A device reporting any other logical block size is
//! rejected rather than misaddressed.

use crate::pci::{self, PciDevice};
use crate::sync::SpinLock;
use crate::virtio::{self, Queue, Transport};
use core::ptr::{read_volatile, write_volatile};

pub const MAX_DEVICES: usize = 4;
const QUEUE_SIZE: u16 = 8;
const BOUNCE_BYTES: usize = 64 * 1024;
const BOUNCE_PAGES: usize = BOUNCE_BYTES / 4096;
const REQUEST_MS: u64 = 10_000;
const MAX_RECOVERIES: u32 = 2;
/// One in-flight request may be re-issued after a timeout *and* a successful
/// device reset.  A timeout under host load is usually starvation, not a
/// device error; a second failure is reported to the filesystem instead of
/// looping.  Re-issuing the same LBA is idempotent for reads, writes and
/// flushes.
const REQUEST_RETRIES: u32 = 1;

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;

const VIRTIO_BLK_F_RO: u32 = 1 << 5;
const VIRTIO_BLK_F_BLK_SIZE: u32 = 1 << 6;
const VIRTIO_BLK_F_FLUSH: u32 = 1 << 9;

const WANT_LO: u32 = VIRTIO_BLK_F_RO | VIRTIO_BLK_F_BLK_SIZE | VIRTIO_BLK_F_FLUSH;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Io,
    OutOfRange,
    ReadOnly,
    Unsupported,
    NoDevice,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BlkReq {
    type_: u32,
    reserved: u32,
    sector: u64,
}

impl BlkReq {
    const fn zero() -> Self {
        BlkReq {
            type_: 0,
            reserved: 0,
            sector: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct BlkDev {
    used: bool,
    transport: Transport,
    queue: Queue,
    capacity: u64,
    sector_size: u16,
    read_only: bool,
    has_flush: bool,
    req_pa: u64,
    status_pa: u64,
    bounce_pa: u64,
    requests: u64,
    errors: u64,
    timeouts: u64,
    recoveries: u32,
    total_recoveries: u32,
}

impl BlkDev {
    const fn empty() -> Self {
        BlkDev {
            used: false,
            transport: Transport::empty(),
            queue: Queue::empty(),
            capacity: 0,
            sector_size: 512,
            read_only: false,
            has_flush: false,
            req_pa: 0,
            status_pa: 0,
            bounce_pa: 0,
            requests: 0,
            errors: 0,
            timeouts: 0,
            recoveries: 0,
            total_recoveries: 0,
        }
    }

    fn max_sectors(&self) -> u32 {
        (BOUNCE_BYTES / self.sector_size.max(1) as usize) as u32
    }

    /// Reset and re-program the device after a timeout or a device-reported
    /// NEEDS_RESET/FAILED status.  Bounded: after `MAX_RECOVERIES` consecutive
    /// failures the device stays offline instead of looping forever.  A
    /// successful request clears the consecutive count, so a long-running
    /// browser cannot be permanently disconnected by two unrelated transient
    /// errors.
    ///
    /// Every failure path marks the device offline: a half-programmed device
    /// with a freed/empty queue must never be used for another request (that
    /// would either fault on the null avail ring or wait forever on a disabled
    /// queue).
    fn recover(&mut self) -> bool {
        if self.recoveries >= MAX_RECOVERIES {
            self.offline("recovery budget exhausted");
            return false;
        }
        self.recoveries += 1;
        self.total_recoveries = self.total_recoveries.saturating_add(1);
        if !self.transport.reset() {
            self.offline("device reset did not complete");
            return false;
        }
        // The device is reset: the old queue is no longer reachable by DMA.
        self.transport.release_queue(&self.queue);
        self.queue = Queue::empty();
        if !self.transport.begin(WANT_LO, 0) {
            self.offline("feature negotiation failed after reset");
            return false;
        }
        let Some(q) = self.transport.setup_queue(0, QUEUE_SIZE) else {
            self.transport.fail();
            self.offline("queue setup failed after reset");
            return false;
        };
        self.queue = q;
        self.transport.finish();
        true
    }

    fn offline(&mut self, why: &str) {
        if self.used {
            crate::kprintln!("  virtio-blk: vd offline: {}", why);
        }
        self.used = false;
        self.queue = Queue::empty();
    }

    fn check_health(&mut self) -> Result<(), Error> {
        let status = self.transport.status();
        if status & (virtio::STATUS_NEEDS_RESET | virtio::STATUS_FAILED) == 0 {
            return Ok(());
        }
        crate::kprintln!(
            "  virtio-blk: vd device status {:#04x} requests NEEDS_RESET/FAILED; resetting",
            status
        );
        if self.recover() {
            Ok(())
        } else {
            self.used = false;
            Err(Error::Io)
        }
    }

    fn request(
        &mut self,
        type_: u32,
        lba: u64,
        count: u32,
        data: *mut u8,
        data_len: usize,
        write: bool,
    ) -> Result<(), Error> {
        if !self.used {
            return Err(Error::NoDevice);
        }
        if write && type_ != VIRTIO_BLK_T_FLUSH && self.read_only {
            return Err(Error::ReadOnly);
        }
        let count = if type_ == VIRTIO_BLK_T_FLUSH { 0 } else { count };
        let ss = self.sector_size as usize;
        let bytes = count as usize * ss;
        if count != 0 && (bytes > BOUNCE_BYTES || data_len < bytes) {
            return Err(Error::Unsupported);
        }
        let end = lba.checked_add(count as u64).ok_or(Error::OutOfRange)?;
        if end > self.capacity {
            return Err(Error::OutOfRange);
        }
        self.check_health()?;

        // 512-byte units in the virtio request, independent of blk_size.
        let sector = lba
            .checked_mul((self.sector_size / 512) as u64)
            .ok_or(Error::OutOfRange)?;

        let mut attempt = 0u32;
        let id = 'issue: loop {
            unsafe {
                write_volatile(
                    self.req_pa as *mut BlkReq,
                    BlkReq {
                        type_,
                        reserved: 0,
                        sector,
                    },
                );
                write_volatile(self.status_pa as *mut u8, 0xFF);
                if count != 0 {
                    if write {
                        core::ptr::copy_nonoverlapping(data, self.bounce_pa as *mut u8, bytes);
                    } else {
                        // Do not expose stale bounce data to the caller if the
                        // device returns fewer bytes than requested.
                        core::ptr::write_bytes(self.bounce_pa as *mut u8, 0, bytes);
                    }
                }
            }

            let q = self.queue;
            let t = self.transport;
            t.write_desc(&q, 0, self.req_pa, 16, virtio::VIRTQ_DESC_F_NEXT, 1);
            if count == 0 {
                t.write_desc(
                    &q,
                    1,
                    self.status_pa,
                    1,
                    virtio::VIRTQ_DESC_F_WRITE,
                    0,
                );
            } else {
                let flags = virtio::VIRTQ_DESC_F_NEXT
                    | if write { 0 } else { virtio::VIRTQ_DESC_F_WRITE };
                t.write_desc(&q, 1, self.bounce_pa, bytes as u32, flags, 2);
                t.write_desc(
                    &q,
                    2,
                    self.status_pa,
                    1,
                    virtio::VIRTQ_DESC_F_WRITE,
                    0,
                );
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            t.add_avail(&q, 0);
            self.requests += 1;
            let Some((id, _len)) = t.wait_used(&mut self.queue, REQUEST_MS) else {
                self.errors += 1;
                self.timeouts += 1;
                // The descriptor may still be owned by the device.  Report the
                // visible queue/device state, then reset before any reuse so a
                // late completion cannot scribble over the next request.
                let (used, last, avail, qsize, status) = t.queue_state(&self.queue);
                crate::kprintln!(
                    "  virtio-blk: vd req timeout lba={} count={} type={} used={} last={} avail={} qsize={} status={:#04x}; reset",
                    lba,
                    count,
                    type_,
                    used,
                    last,
                    avail,
                    qsize,
                    status
                );
                if self.recover() && attempt < REQUEST_RETRIES {
                    attempt += 1;
                    crate::kprintln!(
                        "  virtio-blk: vd re-issue lba={} count={} type={} after reset (attempt {})",
                        lba,
                        count,
                        type_,
                        attempt
                    );
                    continue;
                }
                return Err(Error::Io);
            };
            break 'issue id;
        };
        if id != 0 {
            self.errors += 1;
            return Err(Error::Io);
        }
        let status = unsafe { read_volatile(self.status_pa as *const u8) };
        match status {
            0 => {
                // A completed request proves the queue is healthy; only
                // consecutive failures should exhaust the recovery budget.
                self.recoveries = 0;
                if count != 0 && !write {
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            self.bounce_pa as *const u8,
                            data,
                            bytes,
                        );
                    }
                }
                Ok(())
            }
            1 => {
                self.errors += 1;
                crate::kprintln!(
                    "  virtio-blk: vd request {:#x} lba={} count={} failed (device IOERR)",
                    type_,
                    lba,
                    count
                );
                Err(Error::Io)
            }
            2 => {
                self.errors += 1;
                crate::kprintln!(
                    "  virtio-blk: vd request {:#x} lba={} count={} unsupported by device",
                    type_,
                    lba,
                    count
                );
                Err(Error::Unsupported)
            }
            _ => {
                self.errors += 1;
                crate::kprintln!(
                    "  virtio-blk: vd request {:#x} lba={} count={} bad status {:#04x}",
                    type_,
                    lba,
                    count,
                    status
                );
                Err(Error::Io)
            }
        }
    }
}

static REQUEST_LOCK: SpinLock = SpinLock::new();
static mut DEVICES: [BlkDev; MAX_DEVICES] = [BlkDev::empty(); MAX_DEVICES];
static mut INITIALIZED: bool = false;

unsafe fn probe_one(dev: &PciDevice, slot: usize) -> Option<BlkDev> {
    let Some(mut transport) = Transport::probe(
        dev,
        virtio::VIRTIO_ID_BLOCK,
        virtio::WINDOW_BASE + slot as u64 * virtio::WINDOW_STRIDE,
    ) else {
        crate::kprintln!(
            "  virtio-blk: {:02x}:{:02x}.{} PCI capability probe failed",
            dev.bus,
            dev.dev,
            dev.func
        );
        return None;
    };
    if !transport.begin(WANT_LO, 0) {
        crate::kprintln!(
            "  virtio-blk: {:02x}:{:02x}.{} modern feature negotiation failed",
            dev.bus,
            dev.dev,
            dev.func
        );
        return None;
    }
    let (lo, _hi) = transport.negotiated_features();
    let Some(queue) = transport.setup_queue(0, QUEUE_SIZE) else {
        crate::kprintln!(
            "  virtio-blk: {:02x}:{:02x}.{} queue 0 setup failed",
            dev.bus,
            dev.dev,
            dev.func
        );
        transport.fail();
        return None;
    };
    transport.finish();

    let Some(capacity_512) = transport.cfg64(0) else {
        crate::kprintln!(
            "  virtio-blk: {:02x}:{:02x}.{} device config has no capacity field",
            dev.bus,
            dev.dev,
            dev.func
        );
        transport.fail();
        return None;
    };
    let blk_size = if lo & VIRTIO_BLK_F_BLK_SIZE != 0 {
        match transport.cfg32(20) {
            Some(v) => v,
            None => {
                crate::kprintln!(
                    "  virtio-blk: {:02x}:{:02x}.{} BLK_SIZE negotiated but blk_size is outside device config",
                    dev.bus,
                    dev.dev,
                    dev.func
                );
                transport.fail();
                return None;
            }
        }
    } else {
        512
    };
    if blk_size != 512 && blk_size != 4096 {
        crate::kprintln!(
            "  virtio-blk: unsupported logical block size {} (only 512/4096)",
            blk_size
        );
        transport.fail();
        return None;
    }
    let factor = (blk_size / 512) as u64;
    if capacity_512 == 0 || capacity_512 % factor != 0 {
        crate::kprintln!(
            "  virtio-blk: capacity {} x512 incompatible with {}-byte blocks",
            capacity_512,
            blk_size
        );
        transport.fail();
        return None;
    }
    let Some(req_pa) = crate::pmm::alloc_zeroed_page() else {
        crate::kprintln!("  virtio-blk: out of DMA memory for request header");
        transport.fail();
        return None;
    };
    let Some(status_pa) = crate::pmm::alloc_zeroed_page() else {
        crate::kprintln!("  virtio-blk: out of DMA memory for status byte");
        transport.fail();
        return None;
    };
    let Some(bounce_pa) = crate::pmm::alloc_contig(BOUNCE_PAGES) else {
        crate::kprintln!("  virtio-blk: out of contiguous DMA memory for bounce buffer");
        transport.fail();
        return None;
    };
    let d = BlkDev {
        used: true,
        transport,
        queue,
        capacity: capacity_512 / factor,
        sector_size: blk_size as u16,
        read_only: lo & VIRTIO_BLK_F_RO != 0,
        has_flush: lo & VIRTIO_BLK_F_FLUSH != 0,
        req_pa,
        status_pa,
        bounce_pa,
        requests: 0,
        errors: 0,
        timeouts: 0,
        recoveries: 0,
        total_recoveries: 0,
    };
    let mut d = d;
    // Prove one DMA read before registering the device: capacity alone does
    // not show that the request chain, used ring and status byte work.
    let mut sector0 = [0u8; 4096];
    let check = d.request(
        VIRTIO_BLK_T_IN,
        0,
        1,
        sector0.as_mut_ptr(),
        d.sector_size as usize,
        false,
    );
    if check.is_err() {
        crate::kprintln!(
            "  virtio-blk: {:02x}:{:02x}.{} probe read failed",
            dev.bus,
            dev.dev,
            dev.func
        );
        d.transport.fail();
        return None;
    }
    crate::kprintln!(
        "  virtio-blk: vd{} at PCI {:02x}:{:02x}.{} {} sectors x {} B, flush={} ro={} probe=ok",
        slot,
        dev.bus,
        dev.dev,
        dev.func,
        d.capacity,
        d.sector_size,
        d.has_flush as u8,
        d.read_only as u8
    );
    Some(d)
}

/// Probe every modern virtio-blk PCI function.  Idempotent; called by
/// `block::init` before the block layer enumerates devices.
pub unsafe fn init() {
    if INITIALIZED {
        return;
    }
    INITIALIZED = true;
    let mut out = [PciDevice::empty(); pci::MAX_DEVICES];
    let n = pci::list(&mut out);
    let mut slot = 0usize;
    for dev in out[..n].iter() {
        if dev.vendor != virtio::VIRTIO_VENDOR {
            continue;
        }
        if slot >= MAX_DEVICES {
            break;
        }
        let matches = dev.device == virtio::PCI_MODERN_BLOCK
            || dev.device == virtio::PCI_LEGACY_BLOCK;
        if !matches {
            continue;
        }
        match probe_one(dev, slot) {
            Some(d) => {
                DEVICES[slot] = d;
                slot += 1;
            }
            None => {
                // Transitional device with disable-modern=on has no modern
                // capabilities; say so instead of silently ignoring it.
                crate::kprintln!(
                    "  virtio-blk: {:02x}:{:02x}.{} has no usable modern capabilities (legacy-only is unsupported)",
                    dev.bus,
                    dev.dev,
                    dev.func
                );
            }
        }
    }
}

pub fn count() -> usize {
    unsafe {
        (0..MAX_DEVICES)
            .filter(|&i| DEVICES[i].used)
            .count()
    }
}

/// `(logical sectors, logical sector size, read-only)` for block registration.
pub fn info(index: usize) -> Option<(u64, u16, bool)> {
    unsafe {
        let d = DEVICES.get(index)?;
        if !d.used {
            return None;
        }
        Some((d.capacity, d.sector_size, d.read_only))
    }
}

pub fn statistics(index: usize) -> Option<(u64, u64, u32)> {
    unsafe {
        let d = DEVICES.get(index)?;
        if !d.used {
            return None;
        }
        Some((d.requests, d.errors, d.total_recoveries))
    }
}

/// `(requests, errors, timeouts, total_recoveries, consecutive_recoveries)`.
pub fn statistics_ex(index: usize) -> Option<(u64, u64, u64, u32, u32)> {
    unsafe {
        let d = DEVICES.get(index)?;
        if !d.used {
            return None;
        }
        Some((
            d.requests,
            d.errors,
            d.timeouts,
            d.total_recoveries,
            d.recoveries,
        ))
    }
}

pub fn read(index: usize, lba: u64, count: u32, out: &mut [u8]) -> Result<(), Error> {
    transfer(index, lba, count, out.as_mut_ptr(), out.len(), false)
}

pub fn write(index: usize, lba: u64, count: u32, data: &[u8]) -> Result<(), Error> {
    // `transfer` never writes through the pointer when `write` is true; the
    // cast only exists so reads and writes share one DMA bounce path.
    transfer(index, lba, count, data.as_ptr() as *mut u8, data.len(), true)
}

fn transfer(
    index: usize,
    lba: u64,
    count: u32,
    data: *mut u8,
    data_len: usize,
    write: bool,
) -> Result<(), Error> {
    let _g = REQUEST_LOCK.lock();
    unsafe {
        let d = DEVICES.get_mut(index).ok_or(Error::NoDevice)?;
        if !d.used {
            return Err(Error::NoDevice);
        }
        if count == 0 {
            return Ok(());
        }
        let mut pos = 0usize;
        let mut n = 0u64;
        while n < count as u64 {
            let chunk = (count as u64 - n).min(d.max_sectors() as u64) as u32;
            let bytes = chunk as usize * d.sector_size as usize;
            if pos + bytes > data_len {
                return Err(Error::Unsupported);
            }
            d.request(
                if write {
                    VIRTIO_BLK_T_OUT
                } else {
                    VIRTIO_BLK_T_IN
                },
                lba + n,
                chunk,
                data.add(pos),
                bytes,
                write,
            )?;
            pos += bytes;
            n += chunk as u64;
        }
        Ok(())
    }
}

pub fn flush(index: usize) -> Result<(), Error> {
    let _g = REQUEST_LOCK.lock();
    unsafe {
        let d = DEVICES.get_mut(index).ok_or(Error::NoDevice)?;
        if !d.used {
            return Err(Error::NoDevice);
        }
        if !d.has_flush {
            // VIRTIO_BLK_F_FLUSH was not offered; there is no device cache
            // command to send.  Reporting success is the honest answer for a
            // device that did not advertise a cache to flush (ATA, AHCI and
            // NVMe all implement a real barrier).
            return Ok(());
        }
        d.request(VIRTIO_BLK_T_FLUSH, 0, 0, core::ptr::null_mut(), 0, true)
    }
}
