//! `pam_loginuid.so`: anchor the session to the kernel login identity.
//!
//! FerrumOS does not expose Linux's writable `/proc/self/loginuid`.  The
//! kernel instead gives every login a fresh, immutable `Principal` with a
//! 64-bit `audit_id`; every audit record carries it.  This module reads that
//! identity through native `SYS_CRED` and publishes it to the session as
//! `PAM_LOGINUID`, `PAM_LOGINUID_PRINCIPAL` and `PAM_LOGINUID_SET=1`, then
//! appends a real user audit event so the login is recorded with the same
//! id.  It does not pretend to rewrite the id, and it fails the session if the
//! kernel refuses the audit write (matching pam_loginuid's fail-closed
//! `require` behaviour).
#![no_std]
#![no_main]

include!("../../userlib.rs");
#[path = "../types.rs"]
mod types;
include!("../module_common.rs");

use crate::types::*;

fn decimal(buf: &mut [u8; 24], mut v: u64) -> usize {
    let mut tmp = [0u8; 24];
    let mut n = 0usize;
    if v == 0 {
        buf[0] = b'0';
        return 1;
    }
    while v > 0 && n < tmp.len() {
        tmp[n] = b'0' + (v % 10) as u8;
        v /= 10;
        n += 1;
    }
    for i in 0..n {
        buf[i] = tmp[n - 1 - i];
    }
    n
}

unsafe extern "C" fn open_session(
    pamh: *mut c_void,
    _flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    let mut cred = NativeCredV1::zeroed();
    if cred_get(&mut cred) != 0 {
        return PAM_SESSION_ERR;
    }
    if cred.audit_id == 0 {
        return PAM_SESSION_ERR;
    }
    let mut idbuf = [0u8; 24];
    let idlen = decimal(&mut idbuf, cred.audit_id);
    let mut pbuf = [0u8; 24];
    let plen = decimal(&mut pbuf, cred.principal_id as u64);
    let _ = putenv(pamh, b"PAM_LOGINUID", &idbuf[..idlen]);
    let _ = putenv(pamh, b"PAM_LOGINUID_PRINCIPAL", &pbuf[..plen]);
    let _ = putenv(pamh, b"PAM_LOGINUID_SET", b"1");

    // Record the login through the real kernel audit ring.  The event kind is
    // in the userland range, and the kernel stamps the principal's audit id,
    // pid and uid, so this cannot claim an identity the caller does not have.
    let mut ev = NativeAuditEventV1::zeroed();
    ev.kind = AUDIT_KIND_USER_BASE + 0x40;
    ev.flags = 1;
    ev.arg0 = cred.uid;
    ev.arg1 = cred.euid;
    ev.arg2 = cred.principal_id;
    ev.arg3 = 0;
    let recorded = audit_append(&mut ev, 0);
    if recorded < 0 && !has_arg(args, b"allow_unset") {
        let _ = say_error(pamh, b"pam_loginuid: kernel audit write failed");
        return PAM_SESSION_ERR;
    }
    PAM_SUCCESS
}

unsafe extern "C" fn ok(
    _pamh: *mut c_void,
    _flags: c_int,
    _args: *mut *const c_char,
) -> c_int {
    PAM_SUCCESS
}

#[no_mangle]
pub static FERRUM_PAM_MODULE_LOGINUID: PamModule = PamModule {
    name: b"pam_loginuid\0".as_ptr() as *const c_char,
    authenticate: Some(ok),
    setcred: Some(ok),
    acct_mgmt: Some(ok),
    open_session: Some(open_session),
    close_session: Some(ok),
    chauthtok: Some(ok),
};

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    0
}
