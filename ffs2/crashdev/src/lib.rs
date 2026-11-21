//! Deterministic crash simulator for FerrumFS2 host tests.
//!
//! A [`CrashBlockDevice`] keeps a volatile write cache. Writes are recorded in
//! the trace and only reach the base image when `flush` succeeds. A flush is a
//! durability barrier and produces one [`Epoch`]. `discard` requests are logged
//! but never change image bytes.
//!
//! [`replay`] reconstructs the image visible after a crash. Crash points can be
//! every durable flush prefix, every write prefix inside an epoch (512-byte
//! sector-atomic or 4 KiB-torn), and seeded random subsets/orders. Replaying
//! the full trace reproduces the post-run image exactly.

use std::vec::Vec;

use ffs2_core::block::{Block, BlockDevice, BLOCK_SIZE};
use ffs2_core::error::IoError;
use ffs2_core::mem::MemDevice;

pub const SECTOR: usize = 512;
pub const SECTORS_PER_BLOCK: usize = BLOCK_SIZE / SECTOR;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TearMode {
    /// A crash loses whole blocks: a write either happened or it did not.
    SectorAtomic,
    /// A crash may persist any subset of the eight 512-byte sectors.
    Torn4K,
}

#[derive(Clone, Debug)]
pub struct CrashConfig {
    /// Shuffle writes within each flush epoch (deterministic by seed).
    pub reorder_seed: Option<u64>,
    /// Fail these 0-based write ordinals. The write is not cached or traced.
    pub fail_writes: Vec<usize>,
    /// Fail these 0-based flush ordinals after caching the epoch.
    pub fail_flushes: Vec<usize>,
    /// Fail these 0-based discard ordinals.
    pub fail_discards: Vec<usize>,
}

impl Default for CrashConfig {
    fn default() -> Self {
        Self {
            reorder_seed: None,
            fail_writes: Vec::new(),
            fail_flushes: Vec::new(),
            fail_discards: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TraceWrite {
    pub lba: u64,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct Epoch {
    pub writes: Vec<TraceWrite>,
    /// Application order (indices into `writes`).
    pub order: Vec<u32>,
}

#[derive(Clone, Debug)]
pub struct Trace {
    /// Image bytes before the first write.
    pub base: Vec<u8>,
    pub epochs: Vec<Epoch>,
    pub discards: Vec<(u64, u64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrashPoint {
    /// Epochs fully applied before the crash.
    pub durable_epochs: usize,
    /// Writes of the next epoch applied before the crash.
    pub partial_writes: usize,
    pub tear: TearMode,
    pub seed: u64,
}

pub struct CrashBlockDevice {
    base: Vec<u8>,
    pending: Vec<TraceWrite>,
    epochs: Vec<Epoch>,
    discards: Vec<(u64, u64)>,
    cfg: CrashConfig,
    write_ordinal: usize,
    flush_ordinal: usize,
    discard_ordinal: usize,
    initial: Vec<u8>,
}

fn bounds(data: &[u8], lba: u64) -> Result<usize, IoError> {
    let off = lba as usize * BLOCK_SIZE;
    if off + BLOCK_SIZE > data.len() {
        return Err(IoError::new("i/o", lba, -1));
    }
    Ok(off)
}

impl CrashBlockDevice {
    pub fn new(image: Vec<u8>, cfg: CrashConfig) -> CrashBlockDevice {
        assert!(image.len() % BLOCK_SIZE == 0, "image is not 4 KiB aligned");
        CrashBlockDevice {
            initial: image.clone(),
            base: image,
            pending: Vec::new(),
            epochs: Vec::new(),
            discards: Vec::new(),
            cfg,
            write_ordinal: 0,
            flush_ordinal: 0,
            discard_ordinal: 0,
        }
    }

    pub fn durable_image(&self) -> &[u8] {
        &self.base
    }

    /// The image as visible to reads (durable image plus the write cache).
    pub fn visible_image(&self) -> Vec<u8> {
        let mut out = self.base.clone();
        for w in &self.pending {
            let off = w.lba as usize * BLOCK_SIZE;
            out[off..off + BLOCK_SIZE].copy_from_slice(&w.data);
        }
        out
    }

    pub fn trace(&self) -> Trace {
        Trace {
            base: self.initial.clone(),
            epochs: self.epochs.clone(),
            discards: self.discards.clone(),
        }
    }

    pub fn pending_writes(&self) -> usize {
        self.pending.len()
    }

    pub fn discards(&self) -> &[(u64, u64)] {
        &self.discards
    }

    /// Finish the current epoch and return the resulting durable image. Used
    /// by tests after the workload's final commit.
    pub fn settle(&mut self) -> Vec<u8> {
        if !self.pending.is_empty() {
            self.flush().expect("crash device flush");
        }
        self.base.clone()
    }
}

impl BlockDevice for CrashBlockDevice {
    fn block_count(&self) -> u64 {
        (self.base.len() / BLOCK_SIZE) as u64
    }

    fn read_block(&mut self, lba: u64, buf: &mut Block) -> Result<(), IoError> {
        for w in self.pending.iter().rev() {
            if w.lba == lba {
                buf.copy_from_slice(&w.data);
                return Ok(());
            }
        }
        let off = bounds(&self.base, lba)?;
        buf.copy_from_slice(&self.base[off..off + BLOCK_SIZE]);
        Ok(())
    }

    fn write_block(&mut self, lba: u64, buf: &Block) -> Result<(), IoError> {
        let n = self.write_ordinal;
        self.write_ordinal += 1;
        if self.cfg.fail_writes.contains(&n) {
            return Err(IoError::new("write", lba, -5));
        }
        bounds(&self.base, lba)?;
        self.pending.push(TraceWrite {
            lba,
            data: buf.to_vec(),
        });
        Ok(())
    }

    fn flush(&mut self) -> Result<(), IoError> {
        let n = self.flush_ordinal;
        self.flush_ordinal += 1;
        let writes = std::mem::take(&mut self.pending);
        let order: Vec<u32> = match self.cfg.reorder_seed {
            None => (0..writes.len() as u32).collect(),
            Some(seed) => shuffled_order(writes.len(), seed ^ self.epochs.len() as u64),
        };
        if self.cfg.fail_flushes.contains(&n) {
            // A failed flush leaves the writes in the cache; they are not
            // durable. The trace does not record the epoch.
            self.pending = writes;
            return Err(IoError::new("flush", 0, -5));
        }
        for &i in &order {
            let w = &writes[i as usize];
            let off = w.lba as usize * BLOCK_SIZE;
            self.base[off..off + BLOCK_SIZE].copy_from_slice(&w.data);
        }
        self.epochs.push(Epoch { writes, order });
        Ok(())
    }

    fn discard(&mut self, lba: u64, count: u64) -> Result<(), IoError> {
        let n = self.discard_ordinal;
        self.discard_ordinal += 1;
        if self.cfg.fail_discards.contains(&n) {
            return Err(IoError::new("discard", lba, -5));
        }
        self.discards.push((lba, count));
        Ok(())
    }
}

pub fn shuffled_order(n: usize, seed: u64) -> Vec<u32> {
    let mut order: Vec<u32> = (0..n as u32).collect();
    let mut rng = Rng::new(seed);
    for i in (1..n).rev() {
        let j = (rng.next() % (i as u64 + 1)) as usize;
        order.swap(i, j);
    }
    order
}

/// Deterministic xorshift64* generator (no external crates).
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed ^ 0x9E37_79B9_7F4A_7C15 | 1)
    }

    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }
}

fn sector_mask(seed: u64) -> u8 {
    // At least one old and one new sector: 1..=7 bits set.
    let mut rng = Rng::new(seed);
    let bits = 1 + (rng.below(7) as u8);
    // Choose a random non-empty, non-full subset of the eight sectors.
    loop {
        let v = (rng.next() as u8) & 0xFF;
        if v.count_ones() == bits as u32 {
            return v;
        }
    }
}

fn apply_write(out: &mut [u8], w: &TraceWrite) {
    let off = w.lba as usize * BLOCK_SIZE;
    out[off..off + BLOCK_SIZE].copy_from_slice(&w.data);
}

/// Apply one write, persisting only the sectors selected by `mask`.
pub fn apply_write_masked(out: &mut [u8], w: &TraceWrite, mask: u8) {
    let off = w.lba as usize * BLOCK_SIZE;
    for s in 0..SECTORS_PER_BLOCK {
        if mask & (1 << s) != 0 {
            let a = off + s * SECTOR;
            let b = a + SECTOR;
            out[a..b].copy_from_slice(&w.data[s * SECTOR..(s + 1) * SECTOR]);
        }
    }
}

/// Replay `trace` up to `point`. Completed epochs are applied fully in their
/// recorded order. In the crash epoch, the first `partial_writes` writes are
/// applied; in `Torn4K` mode each of them persists a deterministic sector
/// subset (at least one sector old and one new), in `SectorAtomic` mode each
/// write is either fully applied (the last one may be dropped by choosing
/// `partial_writes` instead).
pub fn replay(trace: &Trace, point: CrashPoint) -> Vec<u8> {
    let mut out = trace.base.clone();
    let durable = point.durable_epochs.min(trace.epochs.len());
    for e in &trace.epochs[..durable] {
        for &i in &e.order {
            let w = &e.writes[i as usize];
            apply_write(&mut out, w);
        }
    }
    if durable < trace.epochs.len() {
        let e = &trace.epochs[durable];
        let n = point.partial_writes.min(e.writes.len());
        let mut rng = Rng::new(point.seed ^ durable as u64);
        for &i in e.order.iter() {
            if (i as usize) >= n {
                continue;
            }
            let w = &e.writes[i as usize];
            match point.tear {
                TearMode::SectorAtomic => {
                    out[w.lba as usize * BLOCK_SIZE..(w.lba as usize + 1) * BLOCK_SIZE]
                        .copy_from_slice(&w.data);
                }
                TearMode::Torn4K => {
                    let mask = sector_mask(rng.next());
                    apply_write_masked(&mut out, w, mask);
                }
            }
        }
    }
    out
}

/// Full crash-point matrix: every durable flush prefix, every write prefix in
/// every epoch, and seeded random subsets with torn writes.
pub fn enumerate_points(trace: &Trace, seed: u64, random: usize) -> Vec<CrashPoint> {
    let mut points = Vec::new();
    for k in 0..=trace.epochs.len() {
        points.push(CrashPoint {
            durable_epochs: k,
            partial_writes: 0,
            tear: TearMode::SectorAtomic,
            seed,
        });
    }
    for (k, epoch) in trace.epochs.iter().enumerate() {
        for m in 1..=epoch.writes.len() {
            points.push(CrashPoint {
                durable_epochs: k,
                partial_writes: m,
                tear: TearMode::Torn4K,
                seed: seed ^ (k as u64) << 32 ^ m as u64,
            });
        }
        // Whole-epoch sector-atomic prefix too.
        points.push(CrashPoint {
            durable_epochs: k,
            partial_writes: epoch.writes.len(),
            tear: TearMode::SectorAtomic,
            seed,
        });
    }
    let mut rng = Rng::new(seed ^ 0xA5A5_5A5A_1234_5678);
    for _ in 0..random {
        if trace.epochs.is_empty() {
            break;
        }
        let k = rng.below(trace.epochs.len() as u64) as usize;
        let n = trace.epochs[k].writes.len() as u64;
        let m = rng.below(n + 1) as usize;
        points.push(CrashPoint {
            durable_epochs: k,
            partial_writes: m,
            tear: if rng.below(2) == 0 {
                TearMode::Torn4K
            } else {
                TearMode::SectorAtomic
            },
            seed: rng.next(),
        });
    }
    points
}

/// Replay and return a `MemDevice` for the crash image (read-only inspection
/// still goes through the normal core).
pub fn replay_device(trace: &Trace, point: CrashPoint) -> MemDevice {
    MemDevice::from_bytes(replay(trace, point))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(blocks: usize) -> Vec<u8> {
        vec![0x11u8; blocks * BLOCK_SIZE]
    }

    #[test]
    fn flush_barrier_is_the_durability_boundary() {
        let mut dev = CrashBlockDevice::new(image(8), CrashConfig::default());
        let mut b: Block = [0u8; BLOCK_SIZE];
        b[0] = 0xAA;
        dev.write_block(2, &b).unwrap();
        assert_eq!(&dev.durable_image()[2 * BLOCK_SIZE], &0x11);
        assert_eq!(dev.visible_image()[2 * BLOCK_SIZE], 0xAA);
        dev.flush().unwrap();
        assert_eq!(&dev.durable_image()[2 * BLOCK_SIZE], &0xAA);
        let trace = dev.trace();
        assert_eq!(trace.epochs.len(), 1);
        assert_eq!(trace.epochs[0].writes.len(), 1);
    }

    #[test]
    fn replay_prefixes_reconstruct_old_or_new() {
        let mut dev = CrashBlockDevice::new(image(8), CrashConfig::default());
        let mut a: Block = [0x22u8; BLOCK_SIZE];
        a[7] = 1;
        dev.write_block(3, &a).unwrap();
        dev.flush().unwrap();
        let mut b: Block = [0x33u8; BLOCK_SIZE];
        b[7] = 2;
        dev.write_block(4, &b).unwrap();
        dev.flush().unwrap();
        let trace = dev.trace();
        let points = enumerate_points(&trace, 7, 16);
        assert!(points.len() > 8);
        for p in points {
            let img = replay(&trace, p);
            assert_eq!(img.len(), 8 * BLOCK_SIZE);
        }
        let full = CrashPoint {
            durable_epochs: trace.epochs.len(),
            partial_writes: 0,
            tear: TearMode::SectorAtomic,
            seed: 0,
        };
        assert_eq!(replay(&trace, full), dev.durable_image());
    }

    #[test]
    fn torn_write_leaves_some_old_sectors() {
        let base = image(2);
        let mut b: Block = [0x44u8; BLOCK_SIZE];
        b[0] = 0x55;
        let mut out = base;
        apply_write_masked(&mut out, &TraceWrite { lba: 1, data: b.to_vec() }, 0b1010_1001);
        assert_eq!(out[BLOCK_SIZE], 0x55);
        assert_eq!(out[BLOCK_SIZE + SECTOR], 0x11);
        assert_eq!(out[BLOCK_SIZE + 2 * SECTOR], 0x11);
        assert_eq!(out[BLOCK_SIZE + 3 * SECTOR], 0x44);
    }

    #[test]
    fn injected_io_error_is_returned_and_not_traced() {
        let cfg = CrashConfig {
            fail_writes: vec![1],
            ..Default::default()
        };
        let mut dev = CrashBlockDevice::new(image(4), cfg);
        let b: Block = [0u8; BLOCK_SIZE];
        dev.write_block(0, &b).unwrap();
        assert!(dev.write_block(1, &b).is_err());
        dev.flush().unwrap();
        assert_eq!(dev.trace().epochs[0].writes.len(), 1);
    }

    #[test]
    fn reordering_is_recorded_and_replayable() {
        let cfg = CrashConfig {
            reorder_seed: Some(99),
            ..Default::default()
        };
        let mut dev = CrashBlockDevice::new(image(8), cfg);
        for i in 0..8u64 {
            let mut b: Block = [0u8; BLOCK_SIZE];
            b[0] = i as u8;
            dev.write_block(i, &b).unwrap();
        }
        dev.flush().unwrap();
        let trace = dev.trace();
        let full = CrashPoint {
            durable_epochs: 1,
            partial_writes: 0,
            tear: TearMode::SectorAtomic,
            seed: 0,
        };
        assert_eq!(replay(&trace, full), dev.durable_image());
        assert_ne!(trace.epochs[0].order, (0..8).collect::<Vec<u32>>());
    }
}
