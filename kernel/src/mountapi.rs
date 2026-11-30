//! Bounded new-mount-API handles: `open_tree(2)` and `fspick(2)`.
//!
//! Linux's new mount API is built around `struct mount` objects that can exist
//! detached from the namespace.  This VFS has a flat mount table and no
//! detached-mount object, so this module implements the subset it can do
//! truthfully: a handle that names one live mount, with a generation tag so a
//! reused mount slot cannot be addressed by a stale descriptor.  `move_mount`
//! validates its arguments and reports `EOPNOTSUPP` for a real move;
//! `mount_setattr` changes the policy bits the VFS really enforces.
//!
//! No heap object is allocated: the handle table is a fixed 16-entry array and
//! the descriptor itself carries the handle id.  The array lives inside the
//! lock that serialises it, so this module contains no `unsafe`.
#![deny(unsafe_code)]

use crate::mount;
use crate::sync::IrqLock;

/// File-description kind owned by this module.  The fdtable release path
/// calls [`release`] for it.
pub const FD_MOUNT: u8 = 0x22;

pub const ENOENT: i64 = -2;
pub const EINVAL: i64 = -22;
pub const EOPNOTSUPP: i64 = -95;
pub const EBADF: i64 = -9;

const MAX_HANDLES: usize = 16;

#[derive(Clone, Copy)]
struct Handle {
    used: bool,
    mount: u8,
    generation: u32,
}

const EMPTY: Handle = Handle {
    used: false,
    mount: 0,
    generation: 0,
};

static HANDLES: IrqLock<[Handle; MAX_HANDLES]> = IrqLock::new([EMPTY; MAX_HANDLES]);

/// Pin one live mount and return a handle id.  `None` means the handle table
/// is full (Linux would return ENOMEM/EMFILE for its inode allocation).
pub fn open(mount_id: u8) -> Option<u16> {
    let generation = mount::generation(mount_id)?;
    let mut handles = HANDLES.lock();
    for (i, h) in handles.iter_mut().enumerate() {
        if h.used {
            continue;
        }
        // The handle's generation is the *mount's* generation: that is the
        // identity `mount_of` re-validates.  (The old `NEXT_GENERATION`
        // increment here was dead: its value was never stored.)
        *h = Handle {
            used: true,
            mount: mount_id,
            generation,
        };
        return Some(i as u16);
    }
    None
}

pub fn release(id: u16) {
    let mut detached = None;
    {
        let mut handles = HANDLES.lock();
        if let Some(h) = handles.get_mut(id as usize) {
            if h.used {
                if mount::is_detached(h.mount) && mount::generation(h.mount) == Some(h.generation)
                {
                    detached = Some(h.mount);
                }
                *h = EMPTY;
            }
        }
    }
    // Closing an fsmount fd that was never moved destroys the detached mount,
    // matching Linux's implicit lazy unmount.
    if let Some(m) = detached {
        let _ = mount::remove(m);
    }
}

/// Mount named by a live handle, validated against both the handle slot and
/// the mount slot's generation.  A mount that was unmounted after the handle
/// was opened reports `ENOENT`, matching a detached mount whose superblock
/// went away.
pub fn mount_of(id: u16) -> Result<u8, i64> {
    let handles = HANDLES.lock();
    let Some(h) = handles.get(id as usize) else {
        return Err(EBADF);
    };
    if !h.used {
        return Err(EBADF);
    }
    match mount::generation(h.mount) {
        Some(g) if g == h.generation => Ok(h.mount),
        _ => Err(ENOENT),
    }
}

/// Handle id carried by a mount descriptor (`OpenFile::pipe`).  Returns
/// `EBADF` when the slot is not live.
pub fn valid(id: u16) -> bool {
    mount_of(id).is_ok()
}
