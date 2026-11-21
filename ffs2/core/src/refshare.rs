//! Refcount sharing model for reflink and COW.
//!
//! The persistent refcount tree is authoritative (tree 7). This module is the
//! allocation-free in-memory model used by tests and by host tools; the COW
//! transaction layer should perform the same split/merge operations on the
//! real tree inside its commit. Rules:
//!
//! * a newly allocated extent gets refcount 1;
//! * reflink shares an existing extent: refcount += 1 for every block;
//! * COW writes into a new extent (refcount 1) and decrements the old extent
//!   only after the commit is durable;
//! * a decrement to zero frees the range and removes it from the tree;
//! * adjacent ranges with equal counts are coalesced; ranges never overlap.
//!
//! Snapshots do *not* increment refcounts. They pin by generation; see
//! [`crate::gc`]. This separation avoids O(files) work at snapshot creation.

use crate::error::{Error, Result};
use crate::refcount::Refcount;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefRange {
    pub physical: u64,
    pub length: u32,
    pub count: u32,
}

impl RefRange {
    pub const fn new(physical: u64, length: u32, count: u32) -> Self {
        Self {
            physical,
            length,
            count,
        }
    }

    pub fn end(&self) -> Result<u64> {
        self.physical
            .checked_add(self.length as u64)
            .ok_or(Error::Corrupt("refcount range overflows"))
    }

    pub fn blocks(&self) -> u64 {
        self.length as u64
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Release {
    /// Blocks whose refcount reached zero and may be freed after the commit is
    /// durable and the generation-pinned GC agrees.
    pub blocks_freed: u64,
    /// Blocks whose refcount changed but remained nonzero.
    pub blocks_retained: u64,
}

impl Release {
    const EMPTY: Release = Release {
        blocks_freed: 0,
        blocks_retained: 0,
    };
}

#[derive(Clone)]
pub struct RefcountMap<const N: usize> {
    entries: [Option<RefRange>; N],
    len: usize,
}

impl<const N: usize> RefcountMap<N> {
    pub const fn new() -> Self {
        Self {
            entries: [None; N],
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn iter<F>(&self, mut f: F)
    where
        F: FnMut(&RefRange),
    {
        for e in self.entries.iter().flatten() {
            f(e);
        }
    }

    pub fn get(&self, physical: u64) -> Option<&RefRange> {
        self.entries
            .iter()
            .flatten()
            .find(|e| physical >= e.physical && physical < e.physical + e.length as u64)
    }

    pub fn refcount_at(&self, physical: u64) -> Option<u32> {
        self.get(physical).map(|e| e.count)
    }

    pub fn total_blocks(&self) -> u64 {
        self.entries.iter().flatten().map(|e| e.blocks()).sum()
    }

    pub fn shared_blocks(&self) -> u64 {
        self.entries
            .iter()
            .flatten()
            .filter(|e| e.count > 1)
            .map(|e| e.blocks())
            .sum()
    }

    fn overlaps(&self, start: u64, end: u64) -> bool {
        self.entries
            .iter()
            .flatten()
            .any(|e| start < e.physical + e.length as u64 && e.physical < end)
    }

    fn remove_at(&mut self, index: usize) {
        for i in index..self.len.saturating_sub(1) {
            self.entries[i] = self.entries[i + 1];
        }
        self.entries[self.len - 1] = None;
        self.len -= 1;
    }

    fn coalesce(&mut self) {
        let mut i = 0usize;
        while i + 1 < self.len {
            if self.merge_pair(i) {
                if i > 0 {
                    i -= 1;
                }
            } else {
                i += 1;
            }
        }
    }

    /// Merge entry `i` with its successor when both counts match.
    fn merge_pair(&mut self, i: usize) -> bool {
        if i + 1 >= self.len {
            return false;
        }
        let a = self.entries[i].unwrap();
        let b = self.entries[i + 1].unwrap();
        if a.physical + a.length as u64 == b.physical && a.count == b.count {
            self.entries[i] = Some(RefRange {
                physical: a.physical,
                length: a.length + b.length,
                count: a.count,
            });
            self.remove_at(i + 1);
            true
        } else {
            false
        }
    }

    /// Insert a non-overlapping range. Adjacent equal-count ranges coalesce.
    pub fn insert(&mut self, physical: u64, length: u32, count: u32) -> Result<()> {
        if length == 0 {
            return Err(Error::InvalidArgument("refcount range length 0"));
        }
        if count == 0 {
            return Err(Error::InvalidArgument("refcount count 0"));
        }
        let end = physical
            .checked_add(length as u64)
            .ok_or(Error::InvalidArgument("refcount range overflows"))?;
        if self.overlaps(physical, end) {
            return Err(Error::DuplicateKey);
        }
        if self.len == N {
            return Err(Error::NoSpace);
        }
        let pos = self.entries[..self.len]
            .iter()
            .position(|e| e.map(|r| r.physical > physical).unwrap_or(false))
            .unwrap_or(self.len);
        for i in (pos..self.len).rev() {
            self.entries[i + 1] = self.entries[i];
        }
        self.entries[pos] = Some(RefRange::new(physical, length, count));
        self.len += 1;
        self.coalesce();
        Ok(())
    }

    pub fn ingest(&mut self, refcount: &Refcount) -> Result<()> {
        self.insert(refcount.physical, refcount.length, refcount.count)
    }

    fn append(
        out: &mut [Option<RefRange>; N],
        out_len: &mut usize,
        range: RefRange,
    ) -> Result<()> {
        if range.length == 0 || range.count == 0 {
            return Ok(());
        }
        if *out_len > 0 {
            let last = out[*out_len - 1].unwrap();
            if last.physical + last.length as u64 == range.physical && last.count == range.count {
                out[*out_len - 1] = Some(RefRange {
                    physical: last.physical,
                    length: last.length + range.length,
                    count: last.count,
                });
                return Ok(());
            }
        }
        if *out_len == N {
            return Err(Error::NoSpace);
        }
        out[*out_len] = Some(range);
        *out_len += 1;
        Ok(())
    }

    /// Rewrite every overlapping range through `f`. The requested range must
    /// be fully covered. `f` may split/merge; a zero count drops the range.
    fn rewrite<F>(&mut self, physical: u64, length: u32, mut f: F) -> Result<Release>
    where
        F: FnMut(u32) -> Result<u32>,
    {
        if length == 0 {
            return Err(Error::InvalidArgument("refcount range length 0"));
        }
        let end = physical
            .checked_add(length as u64)
            .ok_or(Error::InvalidArgument("refcount range overflows"))?;
        let mut out: [Option<RefRange>; N] = [None; N];
        let mut out_len = 0usize;
        let mut covered = physical;
        let mut release = Release::EMPTY;

        for entry in self.entries.iter().flatten() {
            let e_start = entry.physical;
            let e_end = entry.physical + entry.length as u64;
            if e_end <= physical || e_start >= end {
                Self::append(&mut out, &mut out_len, *entry)?;
                continue;
            }
            if e_start > covered {
                return Err(Error::NotFound);
            }
            if e_start < physical {
                Self::append(
                    &mut out,
                    &mut out_len,
                    RefRange::new(e_start, (physical - e_start) as u32, entry.count),
                )?;
            }
            let overlap_start = e_start.max(physical);
            let overlap_end = e_end.min(end);
            let overlap_len = (overlap_end - overlap_start) as u32;
            let new_count = f(entry.count)?;
            if new_count == 0 {
                release.blocks_freed += overlap_len as u64;
            } else {
                release.blocks_retained += overlap_len as u64;
                Self::append(
                    &mut out,
                    &mut out_len,
                    RefRange::new(overlap_start, overlap_len, new_count),
                )?;
            }
            if e_end > end {
                Self::append(
                    &mut out,
                    &mut out_len,
                    RefRange::new(end, (e_end - end) as u32, entry.count),
                )?;
            }
            covered = covered.max(overlap_end);
        }
        if covered != end {
            return Err(Error::NotFound);
        }
        self.entries = out;
        self.len = out_len;
        Ok(release)
    }

    /// Reflink-style share: increment every block in `[physical, physical+length)`.
    pub fn share_range(&mut self, physical: u64, length: u32, delta: u32) -> Result<()> {
        if delta == 0 {
            return Err(Error::InvalidArgument("refcount share delta 0"));
        }
        self.rewrite(physical, length, |count| {
            count
                .checked_add(delta)
                .ok_or(Error::InvalidArgument("refcount overflow"))
        })?;
        Ok(())
    }

    /// Decrement a range, returning blocks that reached zero.
    pub fn unshare_range(&mut self, physical: u64, length: u32, delta: u32) -> Result<Release> {
        if delta == 0 {
            return Err(Error::InvalidArgument("refcount unshare delta 0"));
        }
        self.rewrite(physical, length, |count| {
            count
                .checked_sub(delta)
                .ok_or(Error::InvalidArgument("refcount underflow"))
        })
    }

    /// COW completion helper: allocate the replacement at refcount 1 and drop
    /// the old range. The caller performs the actual allocation and commit; this
    /// only models the refcount tree mutation.
    pub fn cow_replace(
        &mut self,
        old_physical: u64,
        old_length: u32,
        new_physical: u64,
        new_length: u32,
    ) -> Result<Release> {
        if old_physical == new_physical && old_length == new_length {
            return Err(Error::InvalidArgument("COW replacement aliases the old range"));
        }
        let mut next = self.clone();
        next.insert(new_physical, new_length, 1)?;
        let release = next.unshare_range(old_physical, old_length, 1)?;
        *self = next;
        Ok(release)
    }

    /// Persistent-tree consistency checks for a host loader.
    pub fn validate(&self) -> Result<()> {
        let mut prev_end = 0u64;
        let mut first = true;
        for entry in self.entries.iter().flatten() {
            if entry.length == 0 || entry.count == 0 {
                return Err(Error::Corrupt("refcount range has a zero field"));
            }
            let end = entry.end()?;
            if !first && entry.physical < prev_end {
                return Err(Error::Corrupt("refcount ranges overlap or are unsorted"));
            }
            prev_end = end;
            first = false;
        }
        Ok(())
    }
}

impl<const N: usize> Default for RefcountMap<N> {
    fn default() -> Self {
        Self::new()
    }
}
