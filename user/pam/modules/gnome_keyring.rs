//! `pam_gnome_keyring.so`: explicit "no secret service" placeholder.
//!
//! GNOME's PAM profile asks this module to unlock or start
//! `gnome-keyring-daemon` and to export `GNOME_KEYRING_CONTROL`.  FerrumOS
//! has no gnome-keyring-daemon, D-Bus secret service or kernel keyring.  The
//! module therefore does not fake an unlocked collection: it sets
//! `PAM_GNOME_KEYRING=unavailable`, records whether `auto_start` was asked
//! for, and returns `PAM_IGNORE`.  A desktop session that needs the secret
//! service must report its own unavailable state; it will never receive a
//! bogus control socket from PAM.
#![no_std]
#![no_main]

include!("../../userlib.rs");
#[path = "../types.rs"]
mod types;
include!("../module_common.rs");

use crate::types::*;

unsafe extern "C" fn note(
    pamh: *mut c_void,
    _flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    let _ = putenv(pamh, b"PAM_GNOME_KEYRING", b"unavailable");
    let _ = putenv(
        pamh,
        b"PAM_GNOME_KEYRING_AUTOSTART",
        if has_arg(args, b"auto_start") { b"requested" } else { b"no" },
    );
    // PAM_IGNORE, not PAM_SUCCESS: no daemon was started and no key was
    // unlocked.  This keeps optional GNOME lines neutral and does not let a
    // required line manufacture a keyring.
    PAM_IGNORE
}

#[no_mangle]
pub static FERRUM_PAM_MODULE_GNOME_KEYRING: PamModule = PamModule {
    name: b"pam_gnome_keyring\0".as_ptr() as *const c_char,
    authenticate: Some(note),
    setcred: Some(note),
    acct_mgmt: Some(note),
    open_session: Some(note),
    close_session: Some(note),
    chauthtok: Some(note),
};

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    0
}
