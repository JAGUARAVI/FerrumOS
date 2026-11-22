//! System-wide text clipboard shared by native desktop applications.
//!
//! Linux normally provides this through a Wayland/X11 server; FerrumOS has a
//! native desktop, so a small kernel buffer is the equivalent primitive.  The
//! buffer is deliberately bounded and one global slot (single-user desktop).

use crate::sync::IrqSpinLock;

pub const MAX_CLIPBOARD: usize = 4096;

static LOCK: IrqSpinLock = IrqSpinLock::new();
static mut DATA: [u8; MAX_CLIPBOARD] = [0; MAX_CLIPBOARD];
static mut LEN: usize = 0;

/// Replace the clipboard.  Returns the number accepted, or `None` if the
/// caller's text exceeds [`MAX_CLIPBOARD`].
pub fn set(data: &[u8]) -> Option<usize> {
    if data.len() > MAX_CLIPBOARD {
        return None;
    }
    let _g = LOCK.lock();
    unsafe {
        DATA[..data.len()].copy_from_slice(data);
        LEN = data.len();
    }
    Some(data.len())
}

/// Copy up to `out.len()` bytes out of the clipboard.
pub fn get(out: &mut [u8]) -> usize {
    let _g = LOCK.lock();
    unsafe {
        let n = LEN.min(out.len());
        out[..n].copy_from_slice(&DATA[..n]);
        n
    }
}

pub fn len() -> usize {
    let _g = LOCK.lock();
    unsafe { LEN }
}
