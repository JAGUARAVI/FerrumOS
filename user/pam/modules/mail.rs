//! `pam_mail.so`: report the target account's mail spool and publish `MAIL`.
//!
//! Mail is a plain spool file (`/var/mail/<user>`, with the writable FFS2
//! `/disk/var/mail/<user>` consulted first).  The module compares mtime and
//! atime to distinguish new mail, exactly like the classic PAM module, and
//! sets `MAIL` in the PAM environment unless `noenv` is given.  It never
//! reads message bodies and does not claim a Maildir index: a `maildir=`
//! argument checks `<maildir>/new` for visible entries.
#![no_std]
#![no_main]

include!("../../userlib.rs");
#[path = "../types.rs"]
mod types;
include!("../module_common.rs");

use crate::types::*;

fn append(dst: &mut [u8], at: &mut usize, src: &[u8]) -> bool {
    if *at + src.len() > dst.len() {
        return false;
    }
    dst[*at..*at + src.len()].copy_from_slice(src);
    *at += src.len();
    true
}

fn path_for(prefix: &[u8], user: &[u8], out: &mut [u8; 192]) -> Option<usize> {
    let mut n = 0usize;
    if !append(out, &mut n, prefix) || !append(out, &mut n, user) {
        return None;
    }
    Some(n)
}

unsafe fn maildir_has_new(dir: &[u8]) -> bool {
    let mut entries = [Dirent::zeroed(); 8];
    let n = readdir(dir, &mut entries);
    if n <= 0 {
        return false;
    }
    let n = (n as usize).min(entries.len());
    entries[..n].iter().any(|e| e.name[0] != 0 && e.name[0] != b'.')
}

unsafe extern "C" fn open_session(
    pamh: *mut c_void,
    _flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    let Some(user) = user(pamh) else {
        return PAM_USER_UNKNOWN;
    };
    if user.iter().any(|&c| c == b'/' || c == 0) {
        return PAM_USER_UNKNOWN;
    }
    let quiet = has_arg(args, b"quiet");
    let noenv = has_arg(args, b"noenv");
    let spool_arg = arg(args, b"spool");

    let mut path = [0u8; 192];
    let mut plen = 0usize;
    let mut found = false;
    let mut meta = FsMeta::zeroed();
    if let Some(prefix) = spool_arg {
        if let Some(n) = path_for(prefix, user, &mut path) {
            if stat_meta(&path[..n], &mut meta) >= 0 {
                plen = n;
                found = true;
            }
        }
    } else {
        for prefix in [&b"/disk/var/mail/"[..], &b"/var/mail/"[..]] {
            if let Some(n) = path_for(prefix, user, &mut path) {
                if stat_meta(&path[..n], &mut meta) >= 0 {
                    plen = n;
                    found = true;
                    break;
                }
            }
        }
    }

    let mut new_mail = false;
    if found && !noenv {
        let mut env = [0u8; 192];
        let mut n = 0usize;
        if append(&mut env, &mut n, b"MAIL=") && append(&mut env, &mut n, &path[..plen]) {
            let _ = pam_putenv(pamh, env.as_ptr() as *const c_char);
        }
    }
    if let Some(dir) = arg(args, b"maildir") {
        let mut newdir = [0u8; 192];
        if dir.len() + 4 < newdir.len() {
            newdir[..dir.len()].copy_from_slice(dir);
            newdir[dir.len()..dir.len() + 4].copy_from_slice(b"/new");
            new_mail = maildir_has_new(&newdir[..dir.len() + 4]);
        }
    }
    if !found && !new_mail {
        if !quiet {
            say_info(pamh, b"No mail.");
        }
        return PAM_SUCCESS;
    }
    if !quiet {
        if new_mail || (found && meta.mtime > meta.atime && meta.size > 0) {
            say_info(pamh, b"You have new mail.");
        } else if found && meta.size > 0 {
            say_info(pamh, b"You have mail.");
        } else {
            say_info(pamh, b"No mail.");
        }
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
pub static FERRUM_PAM_MODULE_MAIL: PamModule = PamModule {
    name: b"pam_mail\0".as_ptr() as *const c_char,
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
