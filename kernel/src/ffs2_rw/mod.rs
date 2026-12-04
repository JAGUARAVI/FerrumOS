//! FerrumFS2 kernel read-write path: COW metadata transactions.
//!
//! This module is a `no_std` port of the tested host writer
//! (`ffs2/writer/src/{state,free_map,tree,commit,ops}.rs`) onto the A14 block
//! layer.  It deliberately keeps the same on-disk contract:
//!
//! * allocation comes from the on-disk free tree, never from an in-memory
//!   guess; block ranges never cross a 32,768-block allocation group;
//! * every changed inode/extent/directory B-tree node is path-copied and never
//!   overwritten while the old generation is still reachable;
//! * the free, checksum, refcount and root trees are rebuilt each commit with
//!   an exact block reservation (the free/refcount reservation is iterated to a
//!   fixed point, as in the host writer);
//! * commit ordering is data blocks, flush, metadata nodes, flush, the next
//!   primary+backup superblock slot, flush.  A crash before the last flush
//!   leaves the previous generation authoritative; after it, the new one.
//!
//! Bounded memory: a writable mount loads the item maps with explicit caps
//! ([`MAX_INODES`] and friends) and refuses a volume whose metadata exceeds
//! them.  Nothing is sized from an unvalidated on-disk length.

use core::sync::atomic::{AtomicU8, Ordering};

pub mod commit;
pub mod free_map;
pub mod ops;
pub mod ref_runs;
pub mod ring;
pub mod snapshot;
pub mod state;
pub mod tree;

pub use state::Writer;

/// Write-path error with POSIX-shaped mapping.  Messages are static so no
/// allocation is needed on an error path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WError {
    NoSpace,
    NotFound,
    Exists,
    NotDirectory,
    IsDirectory,
    NotEmpty,
    Invalid,
    Unsupported,
    Corrupt,
    Io,
    TooDeep,
    ReadOnly,
    /// A configured quota hard limit would be exceeded (EDQUOT).
    Quota,
}

pub type WResult<T> = core::result::Result<T, WError>;

impl From<ffs2_core::Error> for WError {
    fn from(e: ffs2_core::Error) -> Self {
        match e {
            ffs2_core::Error::NoSpace => WError::NoSpace,
            ffs2_core::Error::NotFound => WError::NotFound,
            ffs2_core::Error::ReadOnly => WError::ReadOnly,
            ffs2_core::Error::TreeTooDeep => WError::TooDeep,
            ffs2_core::Error::Io(_) => WError::Io,
            ffs2_core::Error::Unsupported(_) | ffs2_core::Error::UnsupportedIncompat(_) => {
                WError::Unsupported
            }
            _ => WError::Corrupt,
        }
    }
}

impl From<ffs2_core::IoError> for WError {
    fn from(_: ffs2_core::IoError) -> Self {
        WError::Io
    }
}

// Explicit metadata caps.  These bound kernel heap use for a writable mount;
/// larger volumes still mount read-only.  The defaults cover the 384 MiB
/// FerrumFS image and a 2 GiB fully allocated volume.
pub const MAX_INODES: usize = 131_072;
pub const MAX_EXTENTS: usize = 524_288;
pub const MAX_DIRENTS: usize = 262_144;
pub const MAX_XATTRS: usize = 65_536;
pub const MAX_QUOTAS: usize = 16_384;
pub const MAX_FREE_RANGES: usize = 32_768;
pub const MAX_REFCOUNT_BLOCKS: usize = 524_288;
pub const MAX_CHECKSUM_BLOCKS: usize = 524_288;
pub const MAX_TREE_NODES: usize = 131_072;

/// Metadata reserve: data allocation must leave this many blocks free.
pub fn metadata_reserve(total_blocks: u64) -> u64 {
    core::cmp::max(128, core::cmp::min(1024, total_blocks / 200))
}

/// Boot-time test hook: arm a power-cut marker for the next commit.
/// `0` disables.  Stage numbers are defined by [`CrashStage`].
static CRASH_STAGE: AtomicU8 = AtomicU8::new(0);
static CRASH_HIT: AtomicU8 = AtomicU8::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CrashStage {
    Off = 0,
    /// Before the data barrier.
    PreData = 1,
    /// After the data barrier, before any metadata node is written.
    PostDataFlush = 2,
    /// After the metadata barrier, before the superblock slot is written.
    PostMetaFlush = 3,
    /// After the primary slot write, before its backup.
    PostSbPrimary = 4,
    /// After the final commit barrier.
    PostSb = 5,
}

pub fn arm_crash_stage(stage: u8) {
    CRASH_STAGE.store(stage, Ordering::SeqCst);
    CRASH_HIT.store(0, Ordering::SeqCst);
}

pub fn crash_stage() -> u8 {
    CRASH_STAGE.load(Ordering::Relaxed)
}

/// If the armed stage matches, print a serial marker and busy-wait for up to
/// 15 seconds so a test harness can cut QEMU power deterministically.  This is
/// test instrumentation only; it does not alter write ordering.
pub fn crash_point(stage: CrashStage, generation: u64, sequence: u64) {
    if CRASH_STAGE.load(Ordering::SeqCst) != stage as u8 {
        return;
    }
    CRASH_HIT.store(stage as u8, Ordering::SeqCst);
    crate::kprintln!(
        "FFS2CRASH hit stage={} gen={} seq={}",
        stage as u8,
        generation,
        sequence
    );
    // The caller may hold the mount-table spinlock with interrupts disabled,
    // so do not sleep on the PIT here; spin on the TSC instead.
    let start = crate::pit::tsc();
    let hz = crate::pit::tsc_hz();
    let limit = if hz > 0 {
        hz.saturating_mul(15)
    } else {
        15_000_000_000u64
    };
    while crate::pit::tsc().wrapping_sub(start) < limit {
        core::hint::spin_loop();
    }
    // Timed out: disarm so a normal boot can continue.
    CRASH_STAGE.store(0, Ordering::SeqCst);
    crate::kprintln!("FFS2CRASH timeout stage={}", stage as u8);
}

/// Current wall time in nanoseconds since the Unix epoch, or 0 when the RTC is
/// unavailable.  Used for inode mtime/ctime; no data checksum depends on it.
pub fn now_ns() -> i64 {
    let Some(t) = crate::rtc::now() else {
        return 0;
    };
    let (y, m, d) = (t.year as i64, t.month as i64, t.day as i64);
    let days = days_from_civil(y, m, d);
    let secs = days * 86_400 + t.hour as i64 * 3_600 + t.minute as i64 * 60 + t.second as i64;
    secs.saturating_mul(1_000_000_000)
}

/// Howard Hinnant's `days_from_civil`, valid for the RTC's 2000..2099 range.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
