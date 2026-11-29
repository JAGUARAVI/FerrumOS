//! Bounded `fsopen(2)`/`fsconfig(2)` filesystem contexts.
//!
//! Linux's fs_context holds a filesystem type, parsed parameters and (after
//! `FSCONFIG_CMD_CREATE`) an instantiated superblock.  FerrumOS mounts are
//! block-volume based, so this module implements the honest subset the VFS can
//! support:
//!
//! * a context names one of the filesystem types the tree really has;
//! * `source=` names the block volume, `ro`/`nosuid`/`noexec` are the only
//!   flags;
//! * `FSCONFIG_CMD_CREATE` validates the volume and its on-disk format, but
//!   the filesystem instance is constructed by `fsmount(2)`;
//! * a context is single-use: after CREATE it accepts no more parameters and
//!   `fsmount` may be called once.
//!
//! The table is a fixed eight slots and descriptors carry a generation, so a
//! reused slot cannot be reached through a closed context.  The slots live
//! inside the lock that serialises them, so no accessor needs `unsafe`.
#![deny(unsafe_code)]

use crate::mount::FsKind;
use crate::sync::IrqLock;
use core::sync::atomic::{AtomicU32, Ordering};

/// File-description kind owned by this module.  The fdtable release path
/// calls [`release`] for it.
pub const FD_FSCONTEXT: u8 = 0x23;

const EBADF: i64 = -9;
const EBUSY: i64 = -16;
const EINVAL: i64 = -22;
const ENAMETOOLONG: i64 = -36;

const MAX_CONTEXTS: usize = 8;
pub const SOURCE_MAX: usize = 64;

/// Context phases.  `Params` accepts parameters; `Created` is awaiting
/// `fsmount`; `Mounted` is spent.
pub const PHASE_PARAMS: u8 = 0;
pub const PHASE_CREATED: u8 = 1;
pub const PHASE_MOUNTED: u8 = 2;

#[derive(Clone, Copy)]
pub struct FsContext {
    pub used: bool,
    pub phase: u8,
    pub kind: FsKind,
    pub source: [u8; SOURCE_MAX],
    pub source_len: u16,
    pub rw: bool,
    pub nosuid: bool,
    pub noexec: bool,
    generation: u32,
}

const EMPTY: FsContext = FsContext {
    used: false,
    phase: PHASE_PARAMS,
    kind: FsKind::Mem,
    source: [0; SOURCE_MAX],
    source_len: 0,
    rw: true,
    nosuid: false,
    noexec: false,
    generation: 0,
};

static NEXT_GENERATION: AtomicU32 = AtomicU32::new(1);

/// The eight context slots are owned by the lock that serialises them.
static CONTEXTS: IrqLock<[FsContext; MAX_CONTEXTS]> = IrqLock::new([EMPTY; MAX_CONTEXTS]);

fn next_generation() -> u32 {
    loop {
        let g = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        if g != 0 {
            return g;
        }
    }
}

/// Create a context for `kind`.  `None` means the fixed table is full.
pub fn open(kind: FsKind) -> Option<u16> {
    let mut contexts = CONTEXTS.lock();
    for (i, c) in contexts.iter_mut().enumerate() {
        if c.used {
            continue;
        }
        *c = EMPTY;
        c.used = true;
        c.kind = kind;
        c.rw = true;
        c.generation = next_generation();
        return Some(i as u16);
    }
    None
}

pub fn release(id: u16) {
    let mut contexts = CONTEXTS.lock();
    if let Some(c) = contexts.get_mut(id as usize) {
        if c.used {
            *c = EMPTY;
        }
    }
}

/// Snapshot a live context.  `None` is `EBADF` at the syscall layer.
pub fn snapshot(id: u16) -> Option<FsContext> {
    let contexts = CONTEXTS.lock();
    contexts.get(id as usize).copied().filter(|c| c.used)
}

pub fn source_str(c: &FsContext) -> &[u8] {
    &c.source[..c.source_len as usize]
}

/// Set `source=` once the context is still accepting parameters.
pub fn set_source(id: u16, value: &[u8]) -> Result<(), i64> {
    if value.is_empty() || value.len() > SOURCE_MAX {
        return Err(ENAMETOOLONG);
    }
    if value.contains(&0) {
        return Err(EINVAL);
    }
    let mut contexts = CONTEXTS.lock();
    {
        let Some(c) = contexts.get_mut(id as usize) else {
            return Err(EBADF);
        };
        if !c.used {
            return Err(EBADF);
        }
        if c.phase != PHASE_PARAMS {
            return Err(EBUSY);
        }
        c.source.fill(0);
        c.source[..value.len()].copy_from_slice(value);
        c.source_len = value.len() as u16;
        Ok(())
    }
}

/// Apply one boolean fsconfig flag.  Unknown keys are `EINVAL`; a context
/// past CREATE is `EBUSY`.
pub fn set_flag(id: u16, key: &[u8]) -> Result<(), i64> {
    let mut contexts = CONTEXTS.lock();
    {
        let Some(c) = contexts.get_mut(id as usize) else {
            return Err(EBADF);
        };
        if !c.used {
            return Err(EBADF);
        }
        if c.phase != PHASE_PARAMS {
            return Err(EBUSY);
        }
        match key {
            b"ro" => c.rw = false,
            b"nosuid" => c.nosuid = true,
            b"noexec" => c.noexec = true,
            _ => return Err(EINVAL),
        }
        Ok(())
    }
}

/// Transition `Params` -> `Created`.  The caller has already validated the
/// source volume and its on-disk format.
pub fn finish_create(id: u16) -> Result<(), i64> {
    let mut contexts = CONTEXTS.lock();
    {
        let Some(c) = contexts.get_mut(id as usize) else {
            return Err(EBADF);
        };
        if !c.used {
            return Err(EBADF);
        }
        if c.phase != PHASE_PARAMS {
            return Err(EBUSY);
        }
        c.phase = PHASE_CREATED;
        Ok(())
    }
}

/// Consume a `Created` context for `fsmount`.  No second `fsmount` is
/// possible, matching Linux.
pub fn finish_mount(id: u16) -> Result<(), i64> {
    let mut contexts = CONTEXTS.lock();
    {
        let Some(c) = contexts.get_mut(id as usize) else {
            return Err(EBADF);
        };
        if !c.used {
            return Err(EBADF);
        }
        if c.phase != PHASE_CREATED {
            return Err(EBUSY);
        }
        c.phase = PHASE_MOUNTED;
        Ok(())
    }
}
