//! `pam_pwquality.so`: real password-quality checks before `pam_unix` writes.
//!
//! Supported policy: `minlen` (default 8), `maxlen`, `minclass`, the
//! cracklib-style `ucredit`/`lcredit`/`dcredit`/`ocredit` credit fields
//! (negative means "require at least N", positive means "at most N"),
//! `difok` (default 1), `usercheck`, `palindrome`, `maxrepeat`, `enforce_for_root`,
//! and a small built-in common-password dictionary (`dictcheck`).  On failure
//! the module clears `PAM_AUTHTOK` and returns `PAM_AUTHTOK_ERR`, so the update
//! pass cannot continue into a writer with a rejected token.  This is not
//! cracklib itself and does not claim libcrack/libpwquality ABI parity.
#![no_std]
#![no_main]

include!("../../userlib.rs");
#[path = "../types.rs"]
mod types;
include!("../module_common.rs");

use crate::types::*;

const COMMON: [&[u8]; 28] = [
    b"password", b"passwd", b"123456", b"12345678", b"123456789", b"qwerty",
    b"qwertyuiop", b"abc123", b"letmein", b"monkey", b"dragon", b"111111",
    b"iloveyou", b"admin", b"welcome", b"login", b"master", b"sunshine",
    b"princess", b"football", b"baseball", b"shadow", b"superman", b"michael",
    b"changeme", b"secret", b"trustno1", b"starwars",
];

fn text(s: &[u8]) -> Option<&str> {
    core::str::from_utf8(s).ok()
}

fn class_count(pw: &[u8]) -> (u32, u32, u32, u32, u32) {
    let mut upper = 0;
    let mut lower = 0;
    let mut digit = 0;
    let mut other = 0;
    for &c in pw {
        if c.is_ascii_uppercase() {
            upper += 1;
        } else if c.is_ascii_lowercase() {
            lower += 1;
        } else if c.is_ascii_digit() {
            digit += 1;
        } else {
            other += 1;
        }
    }
    let classes = (upper > 0) as u32
        + (lower > 0) as u32
        + (digit > 0) as u32
        + (other > 0) as u32;
    (upper, lower, digit, other, classes)
}

fn max_repeat(pw: &[u8]) -> u32 {
    let mut best = 1u32;
    let mut run = 1u32;
    for i in 1..pw.len() {
        if pw[i] == pw[i - 1] {
            run += 1;
            best = best.max(run);
        } else {
            run = 1;
        }
    }
    best
}

fn same_password(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x == y)
}

fn monotonic(pw: &[u8]) -> bool {
    if pw.len() < 3 {
        return false;
    }
    let mut inc = true;
    let mut dec = true;
    for i in 1..pw.len() {
        if pw[i] != pw[i - 1].wrapping_add(1) {
            inc = false;
        }
        if pw[i] != pw[i - 1].wrapping_sub(1) {
            dec = false;
        }
    }
    inc || dec
}

fn reject(pamh: *mut c_void, why: &[u8]) -> c_int {
    let mut msg = [0u8; 160];
    let mut n = 0usize;
    for &c in b"Password quality check failed" {
        msg[n] = c;
        n += 1;
    }
    if !why.is_empty() {
        for &c in b": " {
            msg[n] = c;
            n += 1;
        }
        for &c in why.iter().take(msg.len() - n - 1) {
            msg[n] = c;
            n += 1;
        }
    }
    msg[n] = 0;
    unsafe {
        let _ = pam_error(pamh, msg.as_ptr() as *const c_char);
        let _ = pam_set_item(pamh, PAM_AUTHTOK, core::ptr::null());
    }
    PAM_AUTHTOK_ERR
}

fn check_policy(
    pamh: *mut c_void,
    user: &[u8],
    pw: &[u8],
    old: Option<&[u8]>,
    args: *mut *const c_char,
) -> c_int {
    let minlen = arg(args, b"minlen").and_then(parse_u32).unwrap_or(8).min(128) as usize;
    if pw.len() < minlen {
        return reject(pamh, b"too short");
    }
    if let Some(max) = arg(args, b"maxlen").and_then(parse_u32) {
        if max > 0 && pw.len() > max as usize {
            return reject(pamh, b"too long");
        }
    }
    if pw.iter().any(|&c| c < 0x20 || c == 0x7f) {
        return reject(pamh, b"control character");
    }
    let Some(pw_text) = text(pw) else {
        return reject(pamh, b"not valid UTF-8");
    };
    let _ = pw_text;
    let (upper, lower, digit, other, classes) = class_count(pw);
    let minclass = arg(args, b"minclass").and_then(parse_u32).unwrap_or(0);
    if minclass > 0 && classes < minclass.min(4) {
        return reject(pamh, b"not enough character classes");
    }
    for (key, count) in [
        (&b"ucredit"[..], upper),
        (&b"lcredit"[..], lower),
        (&b"dcredit"[..], digit),
        (&b"ocredit"[..], other),
    ] {
        if let Some(v) = arg(args, key).and_then(|s| parse_i32(s)) {
            if v < 0 && count < (-v) as u32 {
                return reject(pamh, b"credit requirement not met");
            }
            if v > 0 && count > v as u32 {
                return reject(pamh, b"too many characters of one class");
            }
        }
    }
    if let Some(old) = old {
        let difok = arg(args, b"difok").and_then(parse_u32).unwrap_or(1) as usize;
        if difok > 0 {
            let mut changed = 0usize;
            let n = pw.len().max(old.len());
            for i in 0..n {
                if pw.get(i) != old.get(i) {
                    changed += 1;
                }
            }
            if changed < difok || same_password(pw, old) {
                return reject(pamh, b"too similar to the old password");
            }
        }
    }
    if !has_arg(args, b"nousercheck") && !user.is_empty() {
        let mut lp = [0u8; 256];
        let mut lu = [0u8; 128];
        let lp_n = lower_into(pw, &mut lp);
        let lu_n = lower_into(user, &mut lu);
        if lu_n > 0 && contains(&lp[..lp_n], &lu[..lu_n]) {
            return reject(pamh, b"contains the user name");
        }
    }
    if has_arg(args, b"palindrome") || !has_arg(args, b"nopalindrome") {
        let bytes = pw_text.as_bytes();
        if bytes.len() >= 4 && bytes.iter().zip(bytes.iter().rev()).all(|(a, b)| a == b) {
            return reject(pamh, b"palindrome");
        }
    }
    if has_arg(args, b"monotonic") && monotonic(pw) {
        return reject(pamh, b"monotonic sequence");
    }
    if let Some(max) = arg(args, b"maxrepeat").and_then(parse_u32) {
        if max > 0 && max_repeat(pw) > max {
            return reject(pamh, b"too many repeated characters");
        }
    }
    if !has_arg(args, b"nodictcheck") {
        let mut lp = [0u8; 256];
        let lp_n = lower_into(pw, &mut lp);
        for word in COMMON {
            if contains(&lp[..lp_n], word) {
                return reject(pamh, b"based on a dictionary word");
            }
        }
    }
    PAM_SUCCESS
}

fn lower_into(src: &[u8], out: &mut [u8]) -> usize {
    let n = src.len().min(out.len());
    for i in 0..n {
        out[i] = src[i].to_ascii_lowercase();
    }
    n
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > hay.len() {
        return false;
    }
    for i in 0..=hay.len() - needle.len() {
        if &hay[i..i + needle.len()] == needle {
            return true;
        }
    }
    false
}

fn parse_i32(s: &[u8]) -> Option<i32> {
    let (neg, digits) = match s.first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let v = parse_u32(digits)? as i32;
    Some(if neg { -v } else { v })
}

unsafe extern "C" fn chauthtok(
    pamh: *mut c_void,
    flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    if flags & PAM_PRELIM_CHECK != 0 {
        return if user(pamh).is_some() {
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
    if (eq(user, b"root") || parse_u32(user) == Some(0))
        && !has_arg(args, b"enforce_for_root")
    {
        return PAM_SUCCESS;
    }
    let Some(new) = authtok(pamh, false, b"New password: ") else {
        return PAM_CONV_ERR;
    };
    let n = new.iter().position(|&b| b == 0).unwrap_or(new.len());
    let old_item = item(pamh, PAM_OLDAUTHTOK);
    let mut old_buf = [0u8; 256];
    let old = if let Some(v) = old_item {
        let n = v.len().min(old_buf.len() - 1);
        old_buf[..n].copy_from_slice(&v[..n]);
        Some(&old_buf[..n])
    } else {
        None
    };
    check_policy(pamh, user, &new[..n], old, args)
}

unsafe extern "C" fn ok(
    _pamh: *mut c_void,
    _flags: c_int,
    _args: *mut *const c_char,
) -> c_int {
    PAM_SUCCESS
}

#[no_mangle]
pub static FERRUM_PAM_MODULE_PWQUALITY: PamModule = PamModule {
    name: b"pam_pwquality\0".as_ptr() as *const c_char,
    authenticate: Some(ok),
    setcred: Some(ok),
    acct_mgmt: Some(ok),
    open_session: Some(ok),
    close_session: Some(ok),
    chauthtok: Some(chauthtok),
};

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    0
}
