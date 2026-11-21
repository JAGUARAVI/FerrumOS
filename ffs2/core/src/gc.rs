//! Generation-pinned garbage-collection policy.
//!
//! Snapshots are O(1) because they do not walk extents and do not increment
//! per-block refcounts. Instead a snapshot pins every block whose
//! `born_generation <= snapshot.generation`. A block may be freed only when:
//!
//! 1. the live tree no longer references it (it is a GC-tree candidate);
//! 2. its persistent refcount is 0 or 1 (reflink shares keep it alive);
//! 3. no live or deleting snapshot pin can still reference it; and
//! 4. it is older than `oldest_live_gen`, the conservative retention floor.
//!
//! This module is pure policy: it does not scan trees or write free space. The
//! write/COW layer supplies candidates and pins from its GC/snapshot trees and
//! frees only the resulting ranges after the freeing transaction is durable.

use crate::error::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotPin {
    pub snapshot_id: u64,
    pub generation: u64,
    /// `SNAPSHOT_STATE_LIVE` or `SNAPSHOT_STATE_DELETING`. Deleted snapshots do
    /// not pin.
    pub state: u8,
}

impl SnapshotPin {
    pub const fn live(snapshot_id: u64, generation: u64) -> Self {
        Self {
            snapshot_id,
            generation,
            state: crate::snapshot::SNAPSHOT_STATE_LIVE,
        }
    }

    pub const fn deleting(snapshot_id: u64, generation: u64) -> Self {
        Self {
            snapshot_id,
            generation,
            state: crate::snapshot::SNAPSHOT_STATE_DELETING,
        }
    }

    pub fn pins(&self, born_generation: u64) -> bool {
        self.state != crate::snapshot::SNAPSHOT_STATE_DELETED
            && born_generation <= self.generation
    }
}

/// A block range found in the GC tree: unreachable from the live roots, but
/// possibly shared or snapshot-pinned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GcCandidate {
    pub physical: u64,
    pub length: u32,
    pub born_generation: u64,
    pub refcount: u32,
    /// The caller sets this when a live-tree mark found the range. The policy
    /// never frees such a candidate.
    pub reachable_from_live: bool,
}

impl GcCandidate {
    pub const fn new(
        physical: u64,
        length: u32,
        born_generation: u64,
        refcount: u32,
        reachable_from_live: bool,
    ) -> Self {
        Self {
            physical,
            length,
            born_generation,
            refcount,
            reachable_from_live,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GcVerdict {
    Free,
    KeepLive,
    KeepShared,
    KeepPinned,
    KeepGeneration,
    KeepUnknownAge,
}

impl GcVerdict {
    pub const fn is_free(self) -> bool {
        matches!(self, GcVerdict::Free)
    }

    pub const fn reason(self) -> &'static str {
        match self {
            GcVerdict::Free => "free",
            GcVerdict::KeepLive => "reachable from the live tree",
            GcVerdict::KeepShared => "refcount > 1 (reflink/shared)",
            GcVerdict::KeepPinned => "pinned by a live or deleting snapshot",
            GcVerdict::KeepGeneration => "born at/after oldest_live_gen",
            GcVerdict::KeepUnknownAge => "born_generation unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GcPolicy {
    pub live_generation: u64,
    pub oldest_live_gen: u64,
}

impl GcPolicy {
    pub fn new(live_generation: u64, oldest_live_gen: u64) -> Result<Self> {
        if live_generation == 0 {
            return Err(Error::InvalidArgument("GC live generation 0"));
        }
        if oldest_live_gen > live_generation {
            return Err(Error::InvalidArgument(
                "GC oldest_live_gen exceeds live_generation",
            ));
        }
        Ok(Self {
            live_generation,
            oldest_live_gen,
        })
    }
}

pub fn classify(candidate: &GcCandidate, policy: GcPolicy, pins: &[SnapshotPin]) -> GcVerdict {
    if candidate.reachable_from_live {
        return GcVerdict::KeepLive;
    }
    if candidate.refcount > 1 {
        return GcVerdict::KeepShared;
    }
    // A zero refcount is immediately freeable; a one is only freeable after
    // the snapshot/generation checks below.
    if candidate.born_generation == 0 {
        return GcVerdict::KeepUnknownAge;
    }
    if pins.iter().any(|pin| pin.pins(candidate.born_generation)) {
        return GcVerdict::KeepPinned;
    }
    if candidate.born_generation >= policy.oldest_live_gen {
        return GcVerdict::KeepGeneration;
    }
    GcVerdict::Free
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FreeRange {
    pub physical: u64,
    pub length: u32,
}

impl FreeRange {
    pub fn end(&self) -> Result<u64> {
        self.physical
            .checked_add(self.length as u64)
            .ok_or(Error::Corrupt("GC free range overflows"))
    }
}

/// Free ranges selected by one GC pass, with counts for reporting. Candidates
/// must be supplied in physical order; free ranges are coalesced and checked to
/// not overlap any earlier candidate.
pub struct GcPlan<const N: usize> {
    ranges: [Option<FreeRange>; N],
    len: usize,
    pub candidates: usize,
    pub kept_pinned: usize,
    pub kept_shared: usize,
    pub kept_live: usize,
    pub kept_generation: usize,
    pub kept_unknown: usize,
}

impl<const N: usize> GcPlan<N> {
    pub const fn new() -> Self {
        Self {
            ranges: [None; N],
            len: 0,
            candidates: 0,
            kept_pinned: 0,
            kept_shared: 0,
            kept_live: 0,
            kept_generation: 0,
            kept_unknown: 0,
        }
    }

    pub fn plan(candidates: &[GcCandidate], policy: GcPolicy, pins: &[SnapshotPin]) -> Result<Self> {
        let mut plan = Self::new();
        for candidate in candidates {
            if candidate.length == 0 {
                return Err(Error::InvalidArgument("GC candidate length 0"));
            }
            plan.candidates += 1;
            match classify(candidate, policy, pins) {
                GcVerdict::Free => plan.push(FreeRange {
                    physical: candidate.physical,
                    length: candidate.length,
                })?,
                GcVerdict::KeepLive => plan.kept_live += 1,
                GcVerdict::KeepShared => plan.kept_shared += 1,
                GcVerdict::KeepPinned => plan.kept_pinned += 1,
                GcVerdict::KeepGeneration => plan.kept_generation += 1,
                GcVerdict::KeepUnknownAge => plan.kept_unknown += 1,
            }
        }
        Ok(plan)
    }

    fn push(&mut self, range: FreeRange) -> Result<()> {
        if let Some(last) = self.ranges[..self.len].last_mut().and_then(|r| r.as_mut()) {
            let end = last.end()?;
            if range.physical < end {
                return Err(Error::Corrupt("GC candidates are not in physical order"));
            }
            if end == range.physical {
                last.length = last.length
                    .checked_add(range.length)
                    .ok_or(Error::InvalidArgument("GC free range length overflows"))?;
                return Ok(());
            }
        }
        if self.len == N {
            return Err(Error::NoSpace);
        }
        self.ranges[self.len] = Some(range);
        self.len += 1;
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn total_blocks(&self) -> u64 {
        self.ranges[..self.len]
            .iter()
            .flatten()
            .map(|r| r.length as u64)
            .sum()
    }

    pub fn iter<F>(&self, mut f: F)
    where
        F: FnMut(&FreeRange),
    {
        for range in self.ranges[..self.len].iter().flatten() {
            f(range);
        }
    }

    pub fn contains(&self, physical: u64) -> bool {
        self.ranges[..self.len]
            .iter()
            .flatten()
            .any(|r| physical >= r.physical && physical < r.physical + r.length as u64)
    }
}

impl<const N: usize> Default for GcPlan<N> {
    fn default() -> Self {
        Self::new()
    }
}
