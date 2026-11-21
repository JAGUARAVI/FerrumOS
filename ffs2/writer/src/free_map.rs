//! Host-side free-space map used by the writer transaction.
//!
//! The on-disk free tree is keyed `(group, length, start)`; in memory we key by
//! start for O(log n) allocation and coalescing. Allocation is best-fit by
//! length (default) or first-fit by start. Ranges never cross an allocation
//! group boundary and adjacent ranges in one group are always coalesced.
//!
//! `live` blocks may be allocated by the current transaction. Blocks freed by
//! the current transaction live in `pending` and are only written into the new
//! free tree at commit time; they are never reallocated before that commit is
//! durable.

use std::collections::BTreeMap;
use std::vec::Vec;

use ffs2_core::error::{Error, Result};
use ffs2_core::free_space::{FreeExtent, GROUP_BLOCKS};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllocPolicy {
    /// Smallest free extent that can satisfy the request; deterministic.
    BestFit,
    /// Lowest-address free extent that can satisfy the request.
    FirstFit,
}

pub fn group_of(block: u64) -> u32 {
    (block / GROUP_BLOCKS) as u32
}

pub fn group_end(block: u64) -> u64 {
    (block / GROUP_BLOCKS + 1) * GROUP_BLOCKS
}

#[derive(Clone, Debug)]
pub struct FreeSpaceMap {
    ranges: BTreeMap<u64, u64>,
    free_blocks: u64,
}

impl FreeSpaceMap {
    pub fn new() -> Self {
        Self {
            ranges: BTreeMap::new(),
            free_blocks: 0,
        }
    }

    pub fn from_extents(extents: &[FreeExtent]) -> Result<Self> {
        let mut map = Self::new();
        for e in extents {
            map.insert_checked(e.start, e.length as u64)?;
        }
        Ok(map)
    }

    fn insert_checked(&mut self, start: u64, len: u64) -> Result<()> {
        if len == 0 {
            return Err(Error::Corrupt("free extent has zero length"));
        }
        if start.checked_add(len).is_none() {
            return Err(Error::Corrupt("free extent overflows"));
        }
        if group_of(start) != group_of(start + len - 1) {
            return Err(Error::Corrupt("free extent crosses an allocation group"));
        }
        if let Some((&ps, &pl)) = self.ranges.range(..start).next_back() {
            if ps + pl > start {
                return Err(Error::Corrupt("overlapping free extents"));
            }
        }
        if let Some((&ns, _)) = self.ranges.range(start..).next() {
            if start + len > ns {
                return Err(Error::Corrupt("overlapping free extents"));
            }
        }
        self.ranges.insert(start, len);
        self.free_blocks += len;
        Ok(())
    }

    pub fn len(&self) -> u64 {
        self.free_blocks
    }

    pub fn is_empty(&self) -> bool {
        self.free_blocks == 0
    }

    pub fn range_count(&self) -> usize {
        self.ranges.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.ranges.iter().map(|(&s, &l)| (s, l))
    }

    pub fn contains(&self, block: u64) -> bool {
        self.ranges
            .range(..=block)
            .next_back()
            .map(|(&s, &l)| block < s + l)
            .unwrap_or(false)
    }

    /// Best-fit (default) or first-fit allocation of `n` contiguous blocks.
    /// Returns the start block and removes the range from the live map.
    pub fn alloc_run(&mut self, n: u64, policy: AllocPolicy) -> Result<u64> {
        if n == 0 {
            return Err(Error::InvalidArgument("zero-block allocation"));
        }
        let mut best: Option<(u64, u64)> = None;
        for (&start, &len) in &self.ranges {
            if len < n {
                continue;
            }
            best = match best {
                None => Some((start, len)),
                Some((bs, bl)) => match policy {
                    AllocPolicy::BestFit => {
                        if len < bl || (len == bl && start < bs) {
                            Some((start, len))
                        } else {
                            Some((bs, bl))
                        }
                    }
                    AllocPolicy::FirstFit => Some((bs, bl)),
                },
            };
            if policy == AllocPolicy::FirstFit {
                break;
            }
        }
        let (start, len) = best.ok_or(Error::NoSpace)?;
        self.ranges.remove(&start);
        self.free_blocks -= n;
        if len > n {
            let rem_start = start + n;
            self.ranges.insert(rem_start, len - n);
        }
        Ok(start)
    }

    /// Free a range, splitting on group boundaries and coalescing neighbours in
    /// the same group. Never used for blocks that are still reachable from the
    /// generation being replaced.
    pub fn free(&mut self, mut start: u64, mut len: u64) {
        while len > 0 {
            let boundary = group_end(start);
            let take = core::cmp::min(len, boundary - start);
            self.insert_coalesced(start, take);
            start += take;
            len -= take;
        }
    }

    pub fn free_one(&mut self, block: u64) {
        self.free(block, 1);
    }

    fn insert_coalesced(&mut self, mut start: u64, mut len: u64) {
        if let Some((&ps, &pl)) = self.ranges.range(..start).next_back() {
            if ps + pl == start && group_of(ps) == group_of(start) {
                self.ranges.remove(&ps);
                self.free_blocks -= pl;
                start = ps;
                len += pl;
            }
        }
        if let Some((&ns, &nl)) = self.ranges.range(start + len..).next() {
            if start + len == ns && group_of(start) == group_of(ns) {
                self.ranges.remove(&ns);
                self.free_blocks -= nl;
                len += nl;
            }
        }
        self.ranges.insert(start, len);
        self.free_blocks += len;
    }

    /// Merge another map into this one (used to realize deferred frees after a
    /// commit is durable).
    pub fn merge(&mut self, other: &FreeSpaceMap) {
        for (start, len) in other.iter() {
            self.free(start, len);
        }
    }

    pub fn merged(&self, other: &FreeSpaceMap) -> FreeSpaceMap {
        let mut out = self.clone();
        out.merge(other);
        out
    }

    /// On-disk free-tree items in canonical `(group, length, start)` order.
    pub fn items(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut list: Vec<(u32, u32, u64, u32)> = self
            .ranges
            .iter()
            .map(|(&start, &len)| {
                let group = group_of(start);
                (group, len as u32, start, 0)
            })
            .collect();
        list.sort_by(|a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));
        let mut out = Vec::with_capacity(list.len());
        for (group, len, start, flags) in list {
            let mut key = [0u8; 32];
            let klen = ffs2_core::key::make_free_key(group, len, start, &mut key)
                .expect("free key");
            let mut value = [0u8; ffs2_core::free_space::FREE_VALUE_SIZE];
            ffs2_core::free_space::FreeExtent::new(group, len, start, flags)
                .encode_value(&mut value);
            out.push((key[..klen].to_vec(), value.to_vec()));
        }
        out
    }

    /// Validate structural invariants used before committing.
    pub fn check(&self) -> core::result::Result<(), String> {
        let mut prev_end = 0u64;
        let mut total = 0u64;
        for (&start, &len) in &self.ranges {
            if len == 0 {
                return Err("zero-length free range".into());
            }
            if start < prev_end {
                return Err("overlapping free ranges".into());
            }
            if group_of(start) != group_of(start + len - 1) {
                return Err("free range crosses a group boundary".into());
            }
            if prev_end != 0 && start == prev_end && group_of(prev_end - 1) == group_of(start) {
                return Err("adjacent free ranges are not coalesced".into());
            }
            prev_end = start + len;
            total += len;
        }
        if total != self.free_blocks {
            return Err(format!(
                "free count mismatch: sum {total}, cached {}",
                self.free_blocks
            ));
        }
        Ok(())
    }
}

impl Default for FreeSpaceMap {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_coalesce_and_group_boundary() {
        let mut m = FreeSpaceMap::new();
        m.free(100, 50);
        assert_eq!(m.len(), 50);
        let a = m.alloc_run(10, AllocPolicy::BestFit).unwrap();
        assert_eq!(a, 100);
        assert_eq!(m.len(), 40);
        m.free(100, 10);
        assert_eq!(m.range_count(), 1);
        assert_eq!(m.len(), 50);

        // Never coalesce across a group boundary.
        let mut g = FreeSpaceMap::new();
        g.free(GROUP_BLOCKS - 2, 4);
        assert_eq!(g.range_count(), 2);
        assert!(g.check().is_ok());
    }

    #[test]
    fn best_fit_chooses_smallest_sufficient_range() {
        let mut m = FreeSpaceMap::new();
        m.free(10, 10);
        m.free(100, 100);
        let a = m.alloc_run(8, AllocPolicy::BestFit).unwrap();
        assert_eq!(a, 10);
        let b = m.alloc_run(50, AllocPolicy::FirstFit).unwrap();
        assert_eq!(b, 100);
    }
}
