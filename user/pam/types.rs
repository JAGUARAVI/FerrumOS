//! C-compatible libpam types and constants shared by `libpam.so.0`, the
//! native PAM modules, `dm` and the C client header.
//!
//! These values match Linux-PAM's public ABI (the numeric constants are the
//! ones a PAM client already uses).  The module *loader* is native: FerrumOS
//! has no `dlopen`, so modules are separate native DSOs linked as DT_NEEDED
//! dependencies of `libpam.so.0` and located through a small descriptor
//! symbol instead of `dlsym`.  The client-facing functions and data layouts
//! are the ordinary libpam ones.

#![allow(dead_code)]

pub use core::ffi::{c_char, c_int, c_void};

pub const PAM_SUCCESS: c_int = 0;
pub const PAM_OPEN_ERR: c_int = 1;
pub const PAM_SYMBOL_ERR: c_int = 2;
pub const PAM_SERVICE_ERR: c_int = 3;
pub const PAM_SYSTEM_ERR: c_int = 4;
pub const PAM_BUF_ERR: c_int = 5;
pub const PAM_PERM_DENIED: c_int = 6;
pub const PAM_AUTH_ERR: c_int = 7;
pub const PAM_CRED_INSUFFICIENT: c_int = 8;
pub const PAM_AUTHINFO_UNAVAIL: c_int = 9;
pub const PAM_USER_UNKNOWN: c_int = 10;
pub const PAM_MAXTRIES: c_int = 11;
pub const PAM_NEW_AUTHTOK_REQD: c_int = 12;
pub const PAM_ACCT_EXPIRED: c_int = 13;
pub const PAM_SESSION_ERR: c_int = 14;
pub const PAM_CRED_UNAVAIL: c_int = 15;
pub const PAM_CRED_EXPIRED: c_int = 16;
pub const PAM_CRED_ERR: c_int = 17;
pub const PAM_NO_MODULE_DATA: c_int = 18;
pub const PAM_CONV_ERR: c_int = 19;
pub const PAM_AUTHTOK_ERR: c_int = 20;
pub const PAM_AUTHTOK_RECOVERY_ERR: c_int = 21;
pub const PAM_AUTHTOK_LOCK_BUSY: c_int = 22;
pub const PAM_AUTHTOK_DISABLE_AGING: c_int = 23;
pub const PAM_TRY_AGAIN: c_int = 24;
pub const PAM_IGNORE: c_int = 25;
pub const PAM_ABORT: c_int = 26;
pub const PAM_AUTHTOK_EXPIRED: c_int = 27;
pub const PAM_MODULE_UNKNOWN: c_int = 28;
pub const PAM_BAD_ITEM: c_int = 29;
pub const PAM_CONV_AGAIN: c_int = 30;
pub const PAM_INCOMPLETE: c_int = 31;

pub const PAM_SILENT: c_int = 0x8000;
pub const PAM_DISALLOW_NULL_AUTHTOK: c_int = 0x0001;
pub const PAM_ESTABLISH_CRED: c_int = 0x0002;
pub const PAM_DELETE_CRED: c_int = 0x0004;
pub const PAM_REINITIALIZE_CRED: c_int = 0x0008;
pub const PAM_REFRESH_CRED: c_int = 0x0010;
pub const PAM_CHANGE_EXPIRED_AUTHTOK: c_int = 0x0020;
pub const PAM_PRELIM_CHECK: c_int = 0x4000;
pub const PAM_UPDATE_AUTHTOK: c_int = 0x2000;

pub const PAM_SERVICE: c_int = 1;
pub const PAM_USER: c_int = 2;
pub const PAM_TTY: c_int = 3;
pub const PAM_RHOST: c_int = 4;
pub const PAM_CONV: c_int = 5;
pub const PAM_AUTHTOK: c_int = 6;
pub const PAM_OLDAUTHTOK: c_int = 7;
pub const PAM_RUSER: c_int = 8;
pub const PAM_USER_PROMPT: c_int = 9;
pub const PAM_FAIL_DELAY: c_int = 10;
pub const PAM_XDISPLAY: c_int = 11;
pub const PAM_XAUTHDATA: c_int = 12;
pub const PAM_AUTHTOK_TYPE: c_int = 13;

pub const PAM_PROMPT_ECHO_OFF: c_int = 1;
pub const PAM_PROMPT_ECHO_ON: c_int = 2;
pub const PAM_ERROR_MSG: c_int = 3;
pub const PAM_TEXT_INFO: c_int = 4;

#[repr(C)]
pub struct PamMessage {
    pub msg_style: c_int,
    pub msg: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PamResponse {
    pub resp: *mut c_char,
    pub resp_retcode: c_int,
}

pub type PamConvFn = unsafe extern "C" fn(
    num_msg: c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata_ptr: *mut c_void,
) -> c_int;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PamConv {
    pub conv: Option<PamConvFn>,
    pub appdata_ptr: *mut c_void,
}

impl PamConv {
    pub const fn empty() -> Self {
        PamConv { conv: None, appdata_ptr: core::ptr::null_mut() }
    }
}

/// One native PAM module descriptor.  Every module DSO exports exactly one
/// `FERRUM_PAM_MODULE_<name>` static of this type.  A null function pointer
/// means the module does not implement that management group.
#[repr(C)]
pub struct PamModule {
    pub name: *const c_char,
    pub authenticate: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *const c_char) -> c_int>,
    pub setcred: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *const c_char) -> c_int>,
    pub acct_mgmt: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *const c_char) -> c_int>,
    pub open_session: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *const c_char) -> c_int>,
    pub close_session: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *const c_char) -> c_int>,
    pub chauthtok: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *const c_char) -> c_int>,
}

// The descriptor is immutable after relocation; the raw name pointer and
// function pointers are the module's public vtable.
unsafe impl Sync for PamModule {}
