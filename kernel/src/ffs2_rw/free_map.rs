//! Kernel free-space map for FFS2 write transactions.
//!
//! This is a `no_std` port of `ffs2/writer/src/free_map.rs`.  The on-disk free
//! tree is keyed `(group, length, start)`; in memory ranges are keyed by start
//! for O(log n) allocation and coalescing.  A block freed by the transaction is
//! placed in `pending_free` and is never allocated again until the transaction
//! that frees it has committed (the commit code merges it into `live` only
//! after the superblock barrier).

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use ffs2_core::free_space::{FreeExtent, GROUP_BLOCKS};

use super::WError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllocPolicy {
    /// Smallest free extent that can satisfy the request; deterministic.
    BestFit,
    /// Lowest-address free extent that can satisfy the request.
    FirstFit,
    /// Largest free extent that can satisfy the request.  Metadata
    /// reservations use this: carving from a large extent keeps the free
    /// extent count (and therefore the free-tree node target) stable, while
    /// BestFit consumes singleton extents and can make the reservation fixed
    /// point oscillate across a leaf-capacity boundary.
    LargestFit,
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

    pub fn from_extents(extents: &[FreeExtent]) -> Result<Self, WError> {
        let mut map = Self::new();
        for e in extents {
            map.insert_checked(e.start, e.length as u64)?;
        }
        Ok(map)
    }

    fn insert_checked(&mut self, start: u64, len: u64) -> Result<(), WError> {
        if len == 0 {
            return Err(WError::Corrupt);
        }
        let end = start.checked_add(len).ok_or(WError::Corrupt)?;
        if group_of(start) != group_of(end - 1) {
            return Err(WError::Corrupt);
        }
        if let Some((&ps, &pl)) = self.ranges.range(..start).next_back() {
            if ps + pl > start {
                return Err(WError::Corrupt);
            }
        }
        if let Some((&ns, _)) = self.ranges.range(start..).next() {
            if end > ns {
                return Err(WError::Corrupt);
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

    /// Allocate `n` contiguous blocks and remove them from the live map.
    pub fn alloc_run(&mut self, n: u64, policy: AllocPolicy) -> Result<u64, WError> {
        if n == 0 {
            return Err(WError::Invalid);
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
                    AllocPolicy::LargestFit => {
                        if len > bl || (len == bl && start < bs) {
                            Some((start, len))
                        } else {
                            Some((bs, bl))
                        }
                    }
                },
            };
            if policy == AllocPolicy::FirstFit {
                break;
            }
        }
        let (start, len) = best.ok_or(WError::NoSpace)?;
        self.ranges.remove(&start);
        self.free_blocks -= n;
        if len > n {
            let rem_start = start + n;
            self.ranges.insert(rem_start, len - n);
        }
        Ok(start)
    }

    /// Free a range, splitting on group boundaries and coalescing neighbours in
    /// the same group.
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

    /// Number of ranges in `self` merged with `other`, without cloning either
    /// map.  Used as the pre-commit `MAX_FREE_RANGES` guard.
    pub fn merged_range_count(&self, other: &FreeSpaceMap) -> Result<usize, WError> {
        let mut a = self.ranges.iter().peekable();
        let mut b = other.ranges.iter().peekable();
        let mut count = 0usize;
        let mut cur: Option<(u64, u64)> = None; // (start, end)
        loop {
            let next = match (a.peek(), b.peek()) {
                (Some((&sa, &la)), Some((&sb, &lb))) => {
                    if sa <= sb {
                        Some((sa, la))
                    } else {
                        Some((sb, lb))
                    }
                }
                (Some((&sa, &la)), None) => Some((sa, la)),
                (None, Some((&sb, &lb))) => Some((sb, lb)),
                (None, None) => None,
            };
            let Some((start, len)) = next else { break };
            if a.peek().map(|(&s, _)| s == start).unwrap_or(false) {
                a.next();
            } else {
                b.next();
            }
            let end = start + len;
            match cur {
                Some((cs, ce)) if ce == start && group_of(ce - 1) == group_of(start) => {
                    cur = Some((cs, end));
                }
                Some((_, ce)) if start < ce => return Err(WError::Corrupt),
                Some(_) => {
                    count += 1;
                    cur = Some((start, end));
                }
                None => cur = Some((start, end)),
            }
        }
        if cur.is_some() {
            count += 1;
        }
        Ok(count)
    }

    /// On-disk free-tree items for `self` merged with `other`, in canonical
    /// `(group, length, start)` order.  This walks both sorted range maps and
    /// coalesces on the fly, so the commit path no longer clones the whole
    /// live map (`final_free()`) just to count or encode its ranges.
    ///
    /// `self` and `other` are disjoint by construction (pending blocks were
    /// removed from the live map before being freed); an overlap is rejected
    /// as corruption rather than silently double-counted.
    pub fn merged_items(&self, other: &FreeSpaceMap) -> Result<Vec<(Vec<u8>, Vec<u8>)>, WError> {
        let mut a = self.ranges.iter().peekable();
        let mut b = other.ranges.iter().peekable();
        let mut list: Vec<(u32, u32, u64)> = Vec::new();
        let mut cur: Option<(u64, u64)> = None;
        loop {
            let next = match (a.peek(), b.peek()) {
                (Some((&sa, &la)), Some((&sb, &lb))) => {
                    if sa <= sb {
                        Some((sa, la))
                    } else {
                        Some((sb, lb))
                    }
                }
                (Some((&sa, &la)), None) => Some((sa, la)),
                (None, Some((&sb, &lb))) => Some((sb, lb)),
                (None, None) => None,
            };
            let Some((start, len)) = next else { break };
            let from_a = a.peek().map(|(&s, _)| s == start).unwrap_or(false);
            if from_a {
                a.next();
            } else {
                b.next();
            }
            let end = start + len;
            match cur {
                Some((cs, ce)) if ce == start && group_of(ce - 1) == group_of(start) => {
                    cur = Some((cs, end));
                }
                Some((_, ce)) if start < ce => return Err(WError::Corrupt),
                Some((cs, ce)) => {
                    list.push((group_of(cs), (ce - cs) as u32, cs));
                    cur = Some((start, end));
                }
                None => cur = Some((start, end)),
            }
        }
        if let Some((cs, ce)) = cur {
            list.push((group_of(cs), (ce - cs) as u32, cs));
        }
        list.sort_unstable_by(|x, y| x.cmp(y));
        use ffs2_core::key::{make_free_key, MAX_KEY_LEN};
        let mut out = Vec::with_capacity(list.len());
        for (group, len, start) in list {
            let mut key = [0u8; MAX_KEY_LEN];
            let klen = match make_free_key(group, len, start, &mut key) {
                Ok(n) => n,
                Err(_) => return Err(WError::Corrupt),
            };
            let mut value = [0u8; ffs2_core::free_space::FREE_VALUE_SIZE];
            FreeExtent::new(group, len, start, 0).encode_value(&mut value);
            out.push((key[..klen].to_vec(), value.to_vec()));
        }
        Ok(out)
    }

    /// On-disk free-tree items in canonical `(group, length, start)` order.
    pub fn items(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        use ffs2_core::key::{make_free_key, MAX_KEY_LEN};
        let mut list: Vec<(u32, u32, u64)> = self
            .ranges
            .iter()
            .map(|(&start, &len)| (group_of(start), len as u32, start))
            .collect();
        list.sort_unstable_by(|a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));
        let mut out = Vec::with_capacity(list.len());
        for (group, len, start) in list {
            let mut key = [0u8; MAX_KEY_LEN];
            let klen = match make_free_key(group, len, start, &mut key) {
                Ok(n) => n,
                Err(_) => continue,
            };
            let mut value = [0u8; ffs2_core::free_space::FREE_VALUE_SIZE];
            FreeExtent::new(group, len, start, 0).encode_value(&mut value);
            out.push((key[..klen].to_vec(), value.to_vec()));
        }
        out
    }

    /// Validate structural invariants before a commit.
    pub fn check(&self) -> Result<(), WError> {
        let mut prev_end = 0u64;
        let mut total = 0u64;
        for (&start, &len) in &self.ranges {
            if len == 0 {
                return Err(WError::Corrupt);
            }
            if start < prev_end {
                return Err(WError::Corrupt);
            }
            if group_of(start) != group_of(start + len - 1) {
                return Err(WError::Corrupt);
            }
            if prev_end != 0 && start == prev_end && group_of(prev_end - 1) == group_of(start) {
                return Err(WError::Corrupt);
            }
            prev_end = start + len;
            total = total.saturating_add(len);
        }
        if total != self.free_blocks {
            return Err(WError::Corrupt);
        }
        Ok(())
    }
}

impl Default for FreeSpaceMap {
    fn default() -> Self {
        Self::new()
    }
}
