//! `pam_permit.so`: the unconditional-success module.
#![no_std]
#![no_main]

include!("../../userlib.rs");
#[path = "../types.rs"]
mod types;
include!("../module_common.rs");

use crate::types::*;

unsafe extern "C" fn permit(
    _pamh: *mut c_void,
    _flags: c_int,
    _args: *mut *const c_char,
) -> c_int {
    PAM_SUCCESS
}

#[no_mangle]
pub static FERRUM_PAM_MODULE_PERMIT: PamModule = PamModule {
    name: b"pam_permit\0".as_ptr() as *const c_char,
    authenticate: Some(permit),
    setcred: Some(permit),
    acct_mgmt: Some(permit),
    open_session: Some(permit),
    close_session: Some(permit),
    chauthtok: Some(permit),
};

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    0
}
