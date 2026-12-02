//! `pam_keyinit.so`: honest no-op for kernels without a session keyring.
//!
//! Linux-PAM's module joins a per-session keyring and can revoke its keys at
//! session close.  FerrumOS has no kernel keyring, `keyctl(2)` or keyring
//! namespace, so pretending to create one would be a false security claim.
//! This module records that request in the PAM environment and returns
//! `PAM_IGNORE`: an `optional` line is neutral and a `required` line cannot
//! turn the absence of key isolation into a success.  It never sets
//! `GNOME_KEYRING_CONTROL` or any other keyring handle.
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
    let _ = putenv(pamh, b"PAM_KEYINIT", b"unavailable");
    let _ = putenv(
        pamh,
        b"PAM_KEYINIT_REVOKE",
        if has_arg(args, b"revoke") { b"1" } else { b"0" },
    );
    let _ = putenv(
        pamh,
        b"PAM_KEYINIT_FORCE",
        if has_arg(args, b"force") { b"1" } else { b"0" },
    );
    // PAM_IGNORE is deliberate: this module has no keyring to create.  A
    // required stack does not gain a successful key-isolation result from it.
    PAM_IGNORE
}

#[no_mangle]
pub static FERRUM_PAM_MODULE_KEYINIT: PamModule = PamModule {
    name: b"pam_keyinit\0".as_ptr() as *const c_char,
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
