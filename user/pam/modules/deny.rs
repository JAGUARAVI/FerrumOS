//! `pam_deny.so`: the unconditional-failure module.  Every management group
//! denies, so a stack that reaches it fails closed.
#![no_std]
#![no_main]

include!("../../userlib.rs");
#[path = "../types.rs"]
mod types;
include!("../module_common.rs");

use crate::types::*;

unsafe extern "C" fn deny(
    _pamh: *mut c_void,
    _flags: c_int,
    _args: *mut *const c_char,
) -> c_int {
    PAM_AUTH_ERR
}

#[no_mangle]
#[no_mangle]
pub static FERRUM_PAM_MODULE_DENY: PamModule = PamModule {
    name: b"pam_deny\0".as_ptr() as *const c_char,
    authenticate: Some(deny),
    setcred: Some(deny),
    acct_mgmt: Some(deny),
    open_session: Some(deny),
    close_session: Some(deny),
    chauthtok: Some(deny),
};

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    0
}
