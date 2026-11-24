//! Canonical refcount runs: the coalesced `(start, length, count)` view of the
//! per-block refcount map.
//!
//! The on-disk refcount tree stores runs, but `Writer::refs` is a per-block
//! `BTreeMap`.  Rebuilding the runs from that map on every commit walked all
//! ~99k live blocks, and the fixed point did it once per iteration.  This
//! index is updated in O(log runs) by `refs_inc`/`refs_dec`, so a commit only
//! builds items for the (usually few) runs.
//!
//! Invariants: runs are non-overlapping, sorted by start, and two adjacent
//! runs never have the same count.  `blocks` is the sum of all run lengths.
//!
//! This module is deliberately free of kernel types so the host property test
//! in `tests/ffs2/ref_runs_test.rs` can include it directly and check every
//! operation against a reference per-block map.

use alloc::collections::BTreeMap;

#[derive(Clone, Debug, Default)]
pub struct RefcountRuns {
    runs: BTreeMap<u64, (u32, u32)>,
    blocks: u64,
}

impl RefcountRuns {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build from a sorted per-block `(block, count)` stream.
    pub fn from_refs<I>(refs: I) -> Self
    where
        I: Iterator<Item = (u64, u32)>,
    {
        let mut out = Self::new();
        for (start, count) in refs {
            out.push_sorted(start, 1, count);
        }
        out
    }

    pub fn block_count(&self) -> u64 {
        self.blocks
    }

    pub fn run_count(&self) -> usize {
        self.runs.len()
    }

    pub fn runs(&self) -> impl Iterator<Item = (u64, u32, u32)> + '_ {
        self.runs.iter().map(|(&s, &(l, c))| (s, l, c))
    }

    /// Append a run in ascending start order (only used by `from_refs`).
    fn push_sorted(&mut self, start: u64, len: u32, count: u32) {
        if let Some((&ls, &(ll, lc))) = self.runs.iter().next_back() {
            if ls + ll as u64 == start && lc == count {
                self.runs.insert(ls, (ll + len, count));
                self.blocks += len as u64;
                return;
            }
        }
        self.runs.insert(start, (len, count));
        self.blocks += len as u64;
    }

    /// Insert a run and coalesce it with an adjacent run of the same count.
    fn insert_run(&mut self, start: u64, len: u32, count: u32) {
        if len == 0 {
            return;
        }
        let mut s = start;
        let mut l = len as u64;
        if let Some((&ps, &(pl, pc))) = self.runs.range(..s).next_back() {
            if ps + pl as u64 == s && pc == count {
                self.runs.remove(&ps);
                self.blocks -= pl as u64;
                s = ps;
                l += pl as u64;
            }
        }
        if let Some((&ns, &(nl, nc))) = self.runs.range(s + l..).next() {
            if s + l == ns && nc == count {
                self.runs.remove(&ns);
                self.blocks -= nl as u64;
                l += nl as u64;
            }
        }
        debug_assert!(l <= u32::MAX as u64);
        self.runs.insert(s, (l as u32, count));
        self.blocks += l;
    }

    /// One block gains a reference (new allocation, or a shared block).
    /// Returns false when the count would overflow.
    pub fn inc(&mut self, block: u64) -> bool {
        let mut hit: Option<(u64, u32, u32)> = None;
        if let Some((&s, &(l, c))) = self.runs.range(..=block).next_back() {
            if block < s + l as u64 {
                hit = Some((s, l, c));
            }
        }
        match hit {
            Some((s, l, c)) => {
                if c == u32::MAX {
                    return false;
                }
                let end = s + l as u64;
                self.runs.remove(&s);
                self.blocks -= l as u64;
                if block > s {
                    self.insert_run(s, (block - s) as u32, c);
                }
                self.insert_run(block, 1, c + 1);
                if block + 1 < end {
                    self.insert_run(block + 1, (end - block - 1) as u32, c);
                }
            }
            None => self.insert_run(block, 1, 1),
        }
        true
    }

    /// One block loses a reference.  Returns the remaining count, or `None`
    /// when the block was not tracked.
    pub fn dec(&mut self, block: u64) -> Option<u32> {
        let Some((&s, &(l, c))) = self.runs.range(..=block).next_back() else {
            return None;
        };
        if block >= s + l as u64 || c == 0 {
            return None;
        }
        let end = s + l as u64;
        self.runs.remove(&s);
        self.blocks -= l as u64;
        let remaining = c - 1;
        if c > 1 {
            if block > s {
                self.insert_run(s, (block - s) as u32, c);
            }
            self.insert_run(block, 1, remaining);
            if block + 1 < end {
                self.insert_run(block + 1, (end - block - 1) as u32, c);
            }
        } else {
            if block > s {
                self.insert_run(s, (block - s) as u32, 1);
            }
            if block + 1 < end {
                self.insert_run(block + 1, (end - block - 1) as u32, 1);
            }
        }
        Some(remaining)
    }

    /// A fresh contiguous range gains its first reference.  The caller must
    /// have established that no block in `start..start+len` is tracked yet
    /// (the free map guarantees this for a new allocation).  Coalescing with
    /// an adjacent count-1 run keeps the canonical shape without doing one
    /// B-tree update per block.
    pub fn inc_run(&mut self, start: u64, len: u32) -> bool {
        if len == 0 {
            return true;
        }
        self.insert_run(start, len, 1);
        true
    }
}
