//! `pam_pwquality.so`: real password-quality checks before `pam_unix` writes.
//!
//! The policy follows GNU libpwquality (the library behind `pam_pwquality`)
//! where the rule is observable, and each rule here has a real effect:
//!
//!   * `minlen` (default 8) and `maxlen`;
//!   * `minclass` — at least N of lower/upper/digit/other;
//!   * `ucredit`/`lcredit`/`dcredit`/`ocredit` — negative means "require at
//!     least N", positive means "at most N" (cracklib's convention);
//!   * `maxrepeat` — the longest run of one character;
//!   * `maxclassrepeat` — the longest run of characters in the same class;
//!   * `difok` (default 1) — the number of *distinct* bytes that must change
//!     relative to the old password, not a positional diff: reordering the
//!     old password does not satisfy it unless it changes the multiset;
//!   * `usercheck` — the password must not contain the account name;
//!   * `gecoscheck` — the password must not contain a word of the GECOS field;
//!   * `palindrome`, `monotonic`;
//!   * `dictcheck` — a bounded common-password list;
//!   * `enforce_for_root`, so root is checked only when the policy asks.
//!
//! On failure the module clears `PAM_AUTHTOK` and returns `PAM_AUTHTOK_ERR`,
//! so the update pass cannot continue into a writer with a rejected token.
//! This is not libcrack/libpwquality binary ABI and does not claim its
//! dictionary size; it is a real implementation of the same rules.
#![no_std]
#![no_main]

include!("../../userlib.rs");
#[path = "../types.rs"]
mod types;
include!("../module_common.rs");

use crate::types::*;

/// Bounded common-password list.  This is a policy sample, not cracklib's
/// dictionary: an operator who needs the full list must supply a larger one
/// through the (absent) `dictpath=` support documented in module_common.
const COMMON: [&[u8]; 44] = [
    b"password", b"passwd", b"123456", b"12345678", b"123456789", b"qwerty",
    b"qwertyuiop", b"abc123", b"letmein", b"monkey", b"dragon", b"111111",
    b"iloveyou", b"admin", b"welcome", b"login", b"master", b"sunshine",
    b"princess", b"football", b"baseball", b"shadow", b"superman", b"michael",
    b"changeme", b"secret", b"trustno1", b"starwars", b"ferrum", b"ferrumos",
    b"toor", b"root", b"guest", b"default", b"system", b"linux", b"ubuntu",
    b"debian", b"passw0rd", b"p@ssw0rd", b"qwerty123", b"1q2w3e4r", b"zaq12wsx",
    b"asdfgh",
];

fn class_of(c: u8) -> u8 {
    if c.is_ascii_lowercase() {
        0
    } else if c.is_ascii_uppercase() {
        1
    } else if c.is_ascii_digit() {
        2
    } else {
        3
    }
}

fn class_count(pw: &[u8]) -> (u32, u32, u32, u32, u32) {
    let mut counts = [0u32; 4];
    for &c in pw {
        counts[class_of(c) as usize] += 1;
    }
    let classes = counts.iter().filter(|&&n| n > 0).count() as u32;
    (counts[0], counts[1], counts[2], counts[3], classes)
}

fn longest_run(pw: &[u8], same_class: bool) -> u32 {
    if pw.is_empty() {
        return 0;
    }
    let mut best = 1u32;
    let mut run = 1u32;
    for i in 1..pw.len() {
        let same = if same_class {
            class_of(pw[i]) == class_of(pw[i - 1])
        } else {
            pw[i] == pw[i - 1]
        };
        if same {
            run += 1;
            best = best.max(run);
        } else {
            run = 1;
        }
    }
    best
}

/// Count bytes of `new` that do not appear in the old password's multiset.
/// This is the "characters changed" count libpwquality uses for `difok`
/// rather than a positional comparison, so `abc` -> `cba` scores 0.
fn distinct_changed(new: &[u8], old: &[u8]) -> usize {
    let mut consumed = [false; 256];
    for &c in old {
        consumed[c as usize] = true;
    }
    let mut changed = 0usize;
    for &c in new {
        if !consumed[c as usize] {
            changed += 1;
        }
    }
    changed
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

fn palindrome(pw: &[u8]) -> bool {
    pw.len() >= 4 && pw.iter().zip(pw.iter().rev()).all(|(a, b)| a == b)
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
        // A rejected token must not reach a writer later in the stack.
        let _ = pam_set_item(pamh, PAM_AUTHTOK, core::ptr::null());
    }
    PAM_AUTHTOK_ERR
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
        return false;
    }
    if needle.len() > hay.len() {
        return false;
    }
    hay.windows(needle.len()).any(|w| w == needle)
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

/// The account's GECOS field, split into words of at least 3 characters.
unsafe fn gecos_words(user: &[u8], out: &mut [[u8; 32]; 8]) -> usize {
    let mut buf = [0u8; 8192];
    for path in [&b"/disk/etc/passwd"[..], &b"/etc/passwd"[..]] {
        let fd = open(path, O_RDONLY);
        if fd < 0 {
            continue;
        }
        let mut n = 0usize;
        while n < buf.len() {
            let r = read(fd as usize, &mut buf[n..]);
            if r <= 0 {
                break;
            }
            n += r as usize;
        }
        close(fd as usize);
        for line in buf[..n].split(|&c| c == b'\n') {
            let mut f = line.split(|&c| c == b':');
            if !eq(f.next().unwrap_or(b""), user) {
                continue;
            }
            let _ = f.next();
            let _ = f.next();
            let _ = f.next();
            let gecos = f.next().unwrap_or(b"");
            let mut count = 0usize;
            for word in gecos.split(|&c| c == b' ' || c == b',' || c == b'\t') {
                if word.len() < 3 || count >= out.len() || word.len() > out[0].len() {
                    continue;
                }
                let mut lowered = [0u8; 32];
                let m = lower_into(word, &mut lowered);
                let mut packed = [0u8; 32];
                packed[..m].copy_from_slice(&lowered[..m]);
                out[count] = packed;
                count += 1;
            }
            return count;
        }
    }
    0
}

fn check_policy(
    pamh: *mut c_void,
    user: &[u8],
    pw: &[u8],
    old: Option<&[u8]>,
    args: *mut *const c_char,
) -> c_int {
    let minlen = arg(args, b"minlen").and_then(parse_u32).unwrap_or(8).min(512) as usize;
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
    if core::str::from_utf8(pw).is_err() {
        return reject(pamh, b"not valid UTF-8");
    }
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
        if let Some(v) = arg(args, key).and_then(parse_i32) {
            if v < 0 && count < (-v) as u32 {
                return reject(pamh, b"credit requirement not met");
            }
            if v > 0 && count > v as u32 {
                return reject(pamh, b"too many characters of one class");
            }
        }
    }
    if let Some(max) = arg(args, b"maxrepeat").and_then(parse_u32) {
        if max > 0 && longest_run(pw, false) > max {
            return reject(pamh, b"too many repeated characters");
        }
    }
    if let Some(max) = arg(args, b"maxclassrepeat").and_then(parse_u32) {
        if max > 0 && longest_run(pw, true) > max {
            return reject(pamh, b"too many characters of one class in a row");
        }
    }
    if let Some(old) = old {
        let difok = arg(args, b"difok").and_then(parse_u32).unwrap_or(1) as usize;
        if difok > 0 && distinct_changed(pw, old) < difok {
            return reject(pamh, b"too similar to the old password");
        }
    }
    if !has_arg(args, b"nousercheck") && !user.is_empty() {
        let mut lp = [0u8; 256];
        let mut lu = [0u8; 128];
        let lp_n = lower_into(pw, &mut lp);
        let lu_n = lower_into(user, &mut lu);
        if lu_n >= 3 && contains(&lp[..lp_n], &lu[..lu_n]) {
            return reject(pamh, b"contains the user name");
        }
    }
    if !has_arg(args, b"nogeoscheck") {
        let mut words = [[0u8; 32]; 8];
        let n = unsafe { gecos_words(user, &mut words) };
        let mut lp = [0u8; 256];
        let lp_n = lower_into(pw, &mut lp);
        for w in &words[..n] {
            let len = w.iter().position(|&c| c == 0).unwrap_or(w.len());
            if len >= 3 && contains(&lp[..lp_n], &w[..len]) {
                return reject(pamh, b"contains a GECOS word");
            }
        }
    }
    if !has_arg(args, b"nopalindrome") && palindrome(pw) {
        return reject(pamh, b"palindrome");
    }
    if has_arg(args, b"monotonic") && monotonic(pw) {
        return reject(pamh, b"monotonic sequence");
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
