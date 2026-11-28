//! `pam_nologin.so`: deny non-root target accounts while `/etc/nologin`
//! exists, and show the file's message through the PAM conversation.
//!
//! FerrumOS keeps the read-only initrd `/etc` and the writable FFS2 seed
//! `/disk/etc`; both are consulted.  The check is on the *target* account
//! (PAM_USER), not the privileged greeter process, so a display manager
//! running as root cannot bypass the maintenance lock.
#![no_std]
#![no_main]

include!("../../userlib.rs");
#[path = "../types.rs"]
mod types;
include!("../module_common.rs");

use crate::types::*;

fn read_message(out: &mut [u8]) -> Option<usize> {
    for path in [&b"/disk/etc/nologin"[..], &b"/etc/nologin"[..]] {
        let fd = open(path, O_RDONLY);
        if fd < 0 {
            continue;
        }
        let mut n = 0usize;
        while n < out.len() {
            let r = read(fd as usize, &mut out[n..]);
            if r <= 0 {
                break;
            }
            n += r as usize;
        }
        close(fd as usize);
        if n > 0 {
            return Some(n);
        }
    }
    None
}

unsafe extern "C" fn check(pamh: *mut c_void) -> c_int {
    let mut msg = [0u8; 512];
    let Some(n) = read_message(&mut msg) else {
        return PAM_SUCCESS;
    };
    let target = user(pamh).unwrap_or(b"");
    if eq(target, b"root") || eq(target, b"0") {
        return PAM_SUCCESS;
    }
    // Present the administrator's text, bounded to one conversation message.
    let text = &msg[..n];
    let text = core::str::from_utf8(text).unwrap_or("System is unavailable");
    say_error(pamh, text.as_bytes());
    PAM_AUTH_ERR
}

unsafe extern "C" fn auth(
    pamh: *mut c_void,
    _flags: c_int,
    _args: *mut *const c_char,
) -> c_int {
    check(pamh)
}

unsafe extern "C" fn acct(
    pamh: *mut c_void,
    _flags: c_int,
    _args: *mut *const c_char,
) -> c_int {
    check(pamh)
}

unsafe extern "C" fn ok(
    _pamh: *mut c_void,
    _flags: c_int,
    _args: *mut *const c_char,
) -> c_int {
    PAM_SUCCESS
}

#[no_mangle]
pub static FERRUM_PAM_MODULE_NOLOGIN: PamModule = PamModule {
    name: b"pam_nologin\0".as_ptr() as *const c_char,
    authenticate: Some(auth),
    setcred: Some(ok),
    acct_mgmt: Some(acct),
    open_session: Some(ok),
    close_session: Some(ok),
    chauthtok: Some(ok),
};

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    0
}
