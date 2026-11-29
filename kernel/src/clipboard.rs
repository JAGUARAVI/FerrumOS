//! System-wide text clipboard shared by native desktop applications.
//!
//! Linux normally provides this through a Wayland/X11 server; FerrumOS has a
//! native desktop, so a small kernel buffer is the equivalent primitive.  The
//! buffer is deliberately bounded and one global slot (single-user desktop).
//!
//! The buffer and its length live inside the lock that serialises them, so this
//! module needs no `unsafe` and no separate `static mut`.

#![deny(unsafe_code)]

use crate::sync::IrqLock;

pub const MAX_CLIPBOARD: usize = 4096;

struct Clip {
    data: [u8; MAX_CLIPBOARD],
    len: usize,
}

static CLIP: IrqLock<Clip> = IrqLock::new(Clip {
    data: [0; MAX_CLIPBOARD],
    len: 0,
});

/// Replace the clipboard.  Returns the number accepted, or `None` if the
/// caller's text exceeds [`MAX_CLIPBOARD`].
pub fn set(data: &[u8]) -> Option<usize> {
    if data.len() > MAX_CLIPBOARD {
        return None;
    }
    let mut c = CLIP.lock();
    c.data[..data.len()].copy_from_slice(data);
    c.len = data.len();
    Some(data.len())
}

/// Copy up to `out.len()` bytes out of the clipboard.
pub fn get(out: &mut [u8]) -> usize {
    let c = CLIP.lock();
    let n = c.len.min(out.len());
    out[..n].copy_from_slice(&c.data[..n]);
    n
}

pub fn len() -> usize {
    CLIP.lock().len
}
