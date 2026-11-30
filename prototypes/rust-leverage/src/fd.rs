//! Generation-checked descriptor handles backed by `Arc`.
//!
//! The live kernel stores `FdEntry { open: *mut OpenFile, gen, flags }` and
//! every path must pair `acquire` with `open_put`; a missing put leaks the
//! description, a double put is a use-after-free, and a stale `*mut` after
//! `close`/`dup2` is only caught by ad-hoc `node_gen` checks.  Here the table
//! owns `Arc<OpenFile>`, `acquire` returns an owned clone, and stale handles
//! fail the generation check.  `close` drops the table's reference; existing
//! readers keep the description alive exactly as POSIX requires for a shared
//! open file description.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

pub struct OpenFile {
    pub kind: u8,
    pub node: u32,
    pub flags: u32,
    pub offset: AtomicU32,
    pub refs_seen: AtomicU32,
}

impl OpenFile {
    fn new(kind: u8, node: u32, flags: u32) -> Self {
        Self {
            kind,
            node,
            flags,
            offset: AtomicU32::new(0),
            refs_seen: AtomicU32::new(1),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fd {
    idx: u32,
    gen: u32,
}

struct Slot {
    open: Option<Arc<OpenFile>>,
    gen: u32,
}

pub struct FdTable {
    slots: Vec<Slot>,
    next_gen: u32,
    hint: usize,
}

impl FdTable {
    pub fn new() -> Self {
        Self {
            slots: Vec::new(),
            next_gen: 1,
            hint: 0,
        }
    }

    fn gen(&mut self) -> u32 {
        let g = self.next_gen;
        self.next_gen = self.next_gen.wrapping_add(1).max(1);
        g
    }

    pub fn open(&mut self, kind: u8, node: u32, flags: u32) -> Fd {
        let open = Arc::new(OpenFile::new(kind, node, flags));
        let gen = self.gen();
        // First-fit from the hint, matching the live table's chunk hint.
        for (i, slot) in self.slots.iter_mut().enumerate().skip(self.hint) {
            if slot.open.is_none() {
                slot.open = Some(open);
                slot.gen = gen;
                self.hint = i + 1;
                return Fd {
                    idx: i as u32,
                    gen,
                };
            }
        }
        let idx = self.slots.len();
        self.slots.push(Slot {
            open: Some(open),
            gen,
        });
        self.hint = idx + 1;
        Fd {
            idx: idx as u32,
            gen,
        }
    }

    /// Take a reference on the description.  The returned `Arc` is the whole
    /// lifetime contract: there is no `open_put`.
    pub fn acquire(&self, fd: Fd) -> Option<Arc<OpenFile>> {
        let slot = self.slots.get(fd.idx as usize)?;
        if slot.gen != fd.gen {
            return None;
        }
        let open = slot.open.as_ref()?;
        open.refs_seen.fetch_add(1, Ordering::Relaxed);
        Some(Arc::clone(open))
    }

    pub fn close(&mut self, fd: Fd) -> bool {
        let valid = match self.slots.get(fd.idx as usize) {
            Some(slot) => slot.gen == fd.gen && slot.open.is_some(),
            None => false,
        };
        if !valid {
            return false;
        }
        let gen = self.gen();
        let slot = &mut self.slots[fd.idx as usize];
        slot.open = None;
        slot.gen = gen;
        self.hint = self.hint.min(fd.idx as usize);
        true
    }

    /// `dup`: a new descriptor number for the same description.
    pub fn dup(&mut self, fd: Fd) -> Option<Fd> {
        let open = self.acquire(fd)?;
        let gen = self.gen();
        let idx = self.slots.iter().position(|s| s.open.is_none()).unwrap_or(self.slots.len());
        if idx == self.slots.len() {
            self.slots.push(Slot {
                open: Some(open),
                gen,
            });
        } else {
            self.slots[idx].open = Some(open);
            self.slots[idx].gen = gen;
        }
        Some(Fd {
            idx: idx as u32,
            gen,
        })
    }

    pub fn len(&self) -> usize {
        self.slots.iter().filter(|s| s.open.is_some()).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_descriptor_after_reuse_fails() {
        let mut t = FdTable::new();
        let a = t.open(1, 7, 0);
        assert!(t.acquire(a).is_some());
        assert!(t.close(a));
        let b = t.open(2, 9, 0);
        assert_eq!(a.idx, b.idx); // the number was reused
        assert!(t.acquire(a).is_none());
        assert!(t.acquire(b).is_some());
    }

    #[test]
    fn dup_shares_offset_and_survives_close() {
        let mut t = FdTable::new();
        let a = t.open(1, 3, 0);
        let b = t.dup(a).unwrap();
        let x = t.acquire(a).unwrap();
        let y = t.acquire(b).unwrap();
        x.offset.store(42, Ordering::Relaxed);
        assert_eq!(y.offset.load(Ordering::Relaxed), 42);
        assert!(t.close(a));
        // The description is still alive through `y`.
        assert_eq!(y.offset.load(Ordering::Relaxed), 42);
        drop(x);
        drop(y);
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn no_leak_on_close_without_readers() {
        let mut t = FdTable::new();
        let a = t.open(1, 1, 0);
        let x = t.acquire(a).unwrap();
        assert!(Arc::strong_count(&x) >= 2);
        t.close(a);
        drop(x);
        assert_eq!(t.len(), 0);
    }
}
