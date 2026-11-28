//! `pam_unix.so`: shadow/Argon2id authentication, account policy, password
//! change and session no-ops.
//!
//! The credential database is the same one native `login`/`su`/`passwd` use:
//! `/disk/etc/shadow` (writable FFS2 seed) with `/etc/shadow` as a read-only
//! fallback, Argon2id v19 m=31 MiB t=3 p=1 under TCG, strict nine-field
//! parser.  The module never prints the hash and wipes the Argon2 work area
//! and password buffers before returning.

#![no_std]
#![no_main]

include!("../../userlib.rs");

#[path = "../types.rs"]
mod types;
#[path = "../../auth/mod.rs"]
mod auth;
#[path = "../../authflow.rs"]
mod authflow;

include!("../module_common.rs");

use crate::auth::argon2;
use crate::auth::ct;
use crate::auth::shadow;
use crate::authflow::*;
use crate::types::*;

const MAX_PASSWORD: usize = 128;

fn nlen(b: &[u8]) -> usize {
    b.iter().position(|&c| c == 0).unwrap_or(b.len())
}

fn work_area() -> Option<(*mut u64, usize, usize)> {
    let cfg = argon2::Config::new(argon2::GUEST_M_KIB, argon2::GUEST_T, argon2::GUEST_P);
    let words = cfg.work_words().ok()?;
    let bytes = words * 8;
    let addr = mmap(bytes, PROT_READ | PROT_WRITE);
    if addr <= 0 {
        return None;
    }
    Some((addr as *mut u64, words, bytes))
}

unsafe extern "C" fn verify(user: &[u8], password: &[u8]) -> c_int {
    let Some(account) = lookup_account(user) else {
        return PAM_USER_UNKNOWN;
    };
    let Some((work, words, bytes)) = work_area() else {
        return PAM_BUF_ERR;
    };
    let slice = core::slice::from_raw_parts_mut(work, words);
    let state = verify_password(account.name(), password, slice);
    argon2::wipe_work(slice);
    munmap(work as usize, bytes);
    if verify_ok(state) {
        PAM_SUCCESS
    } else {
        PAM_AUTH_ERR
    }
}

unsafe extern "C" fn account_state(user: &[u8]) -> c_int {
    let Some(account) = lookup_account(user) else {
        return PAM_USER_UNKNOWN;
    };
    let mut buf = [0u8; 8192];
    let Some(n) = read_first(&SHADOW_PATHS, &mut buf) else {
        return PAM_AUTHINFO_UNAVAIL;
    };
    let Ok(text) = core::str::from_utf8(&buf[..n]) else {
        return PAM_AUTHINFO_UNAVAIL;
    };
    let mut entries: [shadow::Entry<'_>; 16] = [shadow::Entry::new("", ""); 16];
    let Ok(count) = shadow::parse_file(text.as_bytes(), &mut entries) else {
        return PAM_AUTHINFO_UNAVAIL;
    };
    let Some(e) = shadow::find(&entries[..count], core::str::from_utf8(account.name()).unwrap_or(""))
    else {
        return PAM_USER_UNKNOWN;
    };
    match shadow::login_state(e, utc_day()) {
        shadow::LoginState::Ok => PAM_SUCCESS,
        shadow::LoginState::PasswordExpired => PAM_NEW_AUTHTOK_REQD,
        shadow::LoginState::AccountExpired | shadow::LoginState::Inactive => PAM_ACCT_EXPIRED,
        shadow::LoginState::Locked
        | shadow::LoginState::Disabled
        | shadow::LoginState::EmptyHash
        | shadow::LoginState::UnsupportedHash
        | shadow::LoginState::InvalidHash => PAM_AUTH_ERR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn pam_sm_unix_authenticate(
    pamh: *mut c_void,
    flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    let Some(user) = user(pamh) else {
        return PAM_USER_UNKNOWN;
    };
    let password = match authtok(pamh, false, b"Password: ") {
        Some(v) => v,
        None => return PAM_CONV_ERR,
    };
    let pn = nlen(&password);
    if flags & PAM_DISALLOW_NULL_AUTHTOK != 0 && pn == 0 {
        return PAM_AUTHTOK_ERR;
    }
    let rc = verify(user, &password[..pn]);
    let _ = set_item(pamh, PAM_AUTHTOK, &password[..pn]);
    if rc == PAM_SUCCESS {
        audit_note(AUDIT_LOGIN_OK, 0, 0);
    } else {
        audit_note(AUDIT_LOGIN_FAIL, 0, 0);
        if !has_arg(args, b"nodelay") && flags & PAM_SILENT == 0 {
            // A generic message; the specific failure stays in the return
            // code so a client can call pam_strerror.
            say_error(pamh, b"Authentication failure");
        }
    }
    rc
}

#[no_mangle]
pub unsafe extern "C" fn pam_sm_unix_setcred(
    _pamh: *mut c_void,
    _flags: c_int,
    _args: *mut *const c_char,
) -> c_int {
    PAM_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn pam_sm_unix_acct_mgmt(
    pamh: *mut c_void,
    _flags: c_int,
    _args: *mut *const c_char,
) -> c_int {
    let Some(user) = user(pamh) else {
        return PAM_USER_UNKNOWN;
    };
    account_state(user)
}

#[no_mangle]
pub unsafe extern "C" fn pam_sm_unix_open_session(
    _pamh: *mut c_void,
    _flags: c_int,
    _args: *mut *const c_char,
) -> c_int {
    PAM_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn pam_sm_unix_close_session(
    _pamh: *mut c_void,
    _flags: c_int,
    _args: *mut *const c_char,
) -> c_int {
    PAM_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn pam_sm_unix_chauthtok(
    pamh: *mut c_void,
    flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    if flags & PAM_PRELIM_CHECK != 0 {
        // The preliminary pass only checks that the target exists.  All
        // prompts and the write happen in the update pass.
        return if user(pamh).and_then(|u| lookup_account(u)).is_some() {
            PAM_SUCCESS
        } else {
            PAM_USER_UNKNOWN
        };
    }
    if flags & PAM_UPDATE_AUTHTOK == 0 {
        return PAM_SYSTEM_ERR;
    }
    let Some(user) = user(pamh) else {
        return PAM_USER_UNKNOWN;
    };
    let Some(account) = lookup_account(user) else {
        return PAM_USER_UNKNOWN;
    };

    let Some((work, words, bytes)) = work_area() else {
        return PAM_BUF_ERR;
    };
    let work_slice = core::slice::from_raw_parts_mut(work, words);

    // Verify the old token when the caller supplied one, or when the real
    // caller is not root.  Root may reset an account without an old token,
    // matching native passwd and Linux-PAM's pam_unix root path.
    let supplied_old = item(pamh, PAM_OLDAUTHTOK);
    let need_old = supplied_old.is_some() || getuid() != 0;
    if need_old {
        let old = match supplied_old {
            Some(v) => {
                let mut b = [0u8; 256];
                let n = v.len().min(b.len() - 1);
                b[..n].copy_from_slice(&v[..n]);
                b
            }
            None => match authtok(pamh, true, b"Current password: ") {
                Some(v) => v,
                None => {
                    argon2::wipe_work(work_slice);
                    munmap(work as usize, bytes);
                    return PAM_CONV_ERR;
                }
            },
        };
        let on = nlen(&old);
        let state = verify_password(account.name(), &old[..on], work_slice);
        let mut old = old;
        ct::wipe_bytes(&mut old);
        if !verify_ok(state) {
            argon2::wipe_work(work_slice);
            munmap(work as usize, bytes);
            return PAM_AUTH_ERR;
        }
    }

    // `pam_chauthtok` clears PAM_AUTHTOK before the update pass, so this
    // prompt is always a fresh token.
    let mut new1 = match authtok(pamh, false, b"New password: ") {
        Some(v) => v,
        None => {
            argon2::wipe_work(work_slice);
            munmap(work as usize, bytes);
            return PAM_CONV_ERR;
        }
    };
    let mut new2 = [0u8; 256];
    if converse(pamh, PAM_PROMPT_ECHO_OFF, b"Retype new password: ", &mut new2).is_err() {
        ct::wipe_bytes(&mut new1);
        argon2::wipe_work(work_slice);
        munmap(work as usize, bytes);
        return PAM_CONV_ERR;
    }
    let n1 = new1.iter().position(|&b| b == 0).unwrap_or(new1.len());
    let n2 = new2.iter().position(|&b| b == 0).unwrap_or(new2.len());
    if n1 == 0 || n1 != n2 || new1[..n1] != new2[..n2] {
        ct::wipe_bytes(&mut new1);
        ct::wipe_bytes(&mut new2);
        argon2::wipe_work(work_slice);
        munmap(work as usize, bytes);
        say_error(pamh, b"Passwords do not match");
        return PAM_AUTHTOK_ERR;
    }
    let mut phc_buf = [0u8; auth::phc::MAX_PHC_LEN];
    let hash = hash_new_password(&new1[..n1], work_slice, &mut phc_buf);
    argon2::wipe_work(work_slice);
    munmap(work as usize, bytes);
    let Some(hn) = hash else {
        ct::wipe_bytes(&mut new1);
        ct::wipe_bytes(&mut new2);
        return PAM_AUTHTOK_ERR;
    };
    let ok = update_shadow(account.name(), &phc_buf[..hn]);
    ct::wipe_bytes(&mut phc_buf[..hn]);
    if !ok {
        ct::wipe_bytes(&mut new1);
        ct::wipe_bytes(&mut new2);
        return PAM_AUTHTOK_ERR;
    }
    let _ = set_item(pamh, PAM_AUTHTOK, &new1[..n1]);
    ct::wipe_bytes(&mut new1);
    ct::wipe_bytes(&mut new2);
    audit_note(AUDIT_PASSWD, account.uid, getuid());
    let _ = args;
    PAM_SUCCESS
}

#[no_mangle]
pub static FERRUM_PAM_MODULE_UNIX: PamModule = PamModule {
    name: b"pam_unix\0".as_ptr() as *const c_char,
    authenticate: Some(pam_sm_unix_authenticate),
    setcred: Some(pam_sm_unix_setcred),
    acct_mgmt: Some(pam_sm_unix_acct_mgmt),
    open_session: Some(pam_sm_unix_open_session),
    close_session: Some(pam_sm_unix_close_session),
    chauthtok: Some(pam_sm_unix_chauthtok),
};

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    0
}
