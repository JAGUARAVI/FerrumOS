// Helpers shared by the six native PAM modules.  This file is included at
// the crate root after `userlib.rs` and `types.rs`, so it deliberately has no
// crate-level attributes and no self glob import.

use crate::types::*;

extern "C" {
    fn pam_get_item(pamh: *mut c_void, item_type: c_int, item: *mut *const c_void) -> c_int;
    fn pam_set_item(pamh: *mut c_void, item_type: c_int, item: *const c_void) -> c_int;
    fn pam_get_user(
        pamh: *mut c_void,
        user: *mut *const c_char,
        prompt: *const c_char,
    ) -> c_int;
    fn pam_get_authtok(
        pamh: *mut c_void,
        item_type: c_int,
        authtok: *mut *const c_char,
        prompt: *const c_char,
    ) -> c_int;
    fn pam_error(pamh: *mut c_void, msg: *const c_char) -> c_int;
    fn pam_info(pamh: *mut c_void, msg: *const c_char) -> c_int;
    fn pam_putenv(pamh: *mut c_void, name_value: *const c_char) -> c_int;
    fn pam_getenv(pamh: *mut c_void, name: *const c_char) -> *const c_char;
}

pub unsafe fn c_len(p: *const c_char) -> usize {
    if p.is_null() {
        return 0;
    }
    let mut n = 0usize;
    while n < 4096 && *p.add(n) != 0 {
        n += 1;
    }
    n
}

pub unsafe fn c_bytes<'a>(p: *const c_char) -> &'a [u8] {
    if p.is_null() {
        return &[];
    }
    core::slice::from_raw_parts(p as *const u8, c_len(p))
}

pub fn eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a == b
}

pub unsafe fn item(pamh: *mut c_void, item_type: c_int) -> Option<&'static [u8]> {
    let mut p: *const c_void = core::ptr::null();
    if pam_get_item(pamh, item_type, &mut p) != PAM_SUCCESS || p.is_null() {
        return None;
    }
    Some(c_bytes(p as *const c_char))
}

pub unsafe fn set_item(pamh: *mut c_void, item_type: c_int, value: &[u8]) -> c_int {
    let mut buf = [0u8; 256];
    let n = value.len().min(buf.len() - 1);
    buf[..n].copy_from_slice(&value[..n]);
    pam_set_item(pamh, item_type, buf.as_ptr() as *const c_void)
}

pub unsafe fn user(pamh: *mut c_void) -> Option<&'static [u8]> {
    let mut p: *const c_char = core::ptr::null();
    if pam_get_user(pamh, &mut p, core::ptr::null()) != PAM_SUCCESS || p.is_null() {
        return None;
    }
    Some(c_bytes(p))
}

pub unsafe fn authtok(pamh: *mut c_void, old: bool, prompt: &[u8]) -> Option<[u8; 256]> {
    let mut p: *const c_char = core::ptr::null();
    let mut text = [0u8; 128];
    let n = prompt.len().min(text.len() - 1);
    text[..n].copy_from_slice(&prompt[..n]);
    let item_type = if old { PAM_OLDAUTHTOK } else { PAM_AUTHTOK };
    let rc = pam_get_authtok(
        pamh,
        item_type,
        &mut p,
        text.as_ptr() as *const c_char,
    );
    if rc != PAM_SUCCESS || p.is_null() {
        return None;
    }
    let bytes = c_bytes(p);
    let mut out = [0u8; 256];
    let n = bytes.len().min(out.len() - 1);
    out[..n].copy_from_slice(&bytes[..n]);
    Some(out)
}

/// Ask the client's conversation function one question.  This is the module
/// side of the PAM conversation ABI, not a libpam internal.
pub unsafe fn converse(
    pamh: *mut c_void,
    style: c_int,
    msg: &[u8],
    out: &mut [u8],
) -> Result<usize, c_int> {
    let mut itemp: *const c_void = core::ptr::null();
    if pam_get_item(pamh, PAM_CONV, &mut itemp) != PAM_SUCCESS || itemp.is_null() {
        return Err(PAM_CONV_ERR);
    }
    let conv = &*(itemp as *const PamConv);
    let Some(f) = conv.conv else {
        return Err(PAM_CONV_ERR);
    };
    let mut text = [0u8; 256];
    let n = msg.len().min(text.len() - 1);
    text[..n].copy_from_slice(&msg[..n]);
    let m = PamMessage {
        msg_style: style,
        msg: text.as_ptr() as *const c_char,
    };
    let mut mp: *const PamMessage = &m;
    let mut rp: *mut PamResponse = core::ptr::null_mut();
    let rc = f(
        1,
        &mut mp as *mut *const PamMessage,
        &mut rp as *mut *mut PamResponse,
        conv.appdata_ptr,
    );
    if rc != PAM_SUCCESS || rp.is_null() {
        return Err(if rc != PAM_SUCCESS { rc } else { PAM_CONV_ERR });
    }
    let r = &*rp;
    if r.resp.is_null() {
        return Err(PAM_CONV_ERR);
    }
    let n = c_len(r.resp).min(out.len().saturating_sub(1));
    out[..n].copy_from_slice(core::slice::from_raw_parts(r.resp as *const u8, n));
    out[n] = 0;
    Ok(n)
}

pub unsafe fn ask(
    pamh: *mut c_void,
    style: c_int,
    msg: &[u8],
) -> Result<[u8; 256], c_int> {
    let mut out = [0u8; 256];
    match converse(pamh, style, msg, &mut out) {
        Ok(n) => Ok(out),
        Err(e) => Err(e),
    }
}

pub unsafe fn say_error(pamh: *mut c_void, msg: &[u8]) {
    let mut buf = [0u8; 256];
    let n = msg.len().min(buf.len() - 1);
    buf[..n].copy_from_slice(&msg[..n]);
    let _ = pam_error(pamh, buf.as_ptr() as *const c_char);
}

pub unsafe fn say_info(pamh: *mut c_void, msg: &[u8]) {
    let mut buf = [0u8; 256];
    let n = msg.len().min(buf.len() - 1);
    buf[..n].copy_from_slice(&msg[..n]);
    let _ = pam_info(pamh, buf.as_ptr() as *const c_char);
}

pub unsafe fn putenv(pamh: *mut c_void, name: &[u8], value: &[u8]) -> c_int {
    let mut buf = [0u8; 320];
    if name.len() + 1 + value.len() >= buf.len() {
        return PAM_BUF_ERR;
    }
    buf[..name.len()].copy_from_slice(name);
    buf[name.len()] = b'=';
    buf[name.len() + 1..name.len() + 1 + value.len()].copy_from_slice(value);
    let end = name.len() + 1 + value.len();
    pam_putenv(pamh, buf.as_ptr() as *const c_char)
}

pub unsafe fn getenv<'a>(pamh: *mut c_void, name: &[u8]) -> Option<&'a [u8]> {
    let mut key = [0u8; 128];
    if name.is_empty() || name.len() >= key.len() {
        return None;
    }
    key[..name.len()].copy_from_slice(name);
    let p = pam_getenv(pamh, key.as_ptr() as *const c_char);
    if p.is_null() {
        None
    } else {
        Some(c_bytes(p))
    }
}

pub fn arg<'a>(args: *mut *const c_char, key: &[u8]) -> Option<&'a [u8]> {
    if args.is_null() {
        return None;
    }
    let mut i = 0usize;
    loop {
        let p = unsafe { *args.add(i) };
        if p.is_null() {
            return None;
        }
        let a = unsafe { c_bytes(p) };
        if a.len() >= key.len() && &a[..key.len()] == key {
            if a.len() == key.len() {
                return Some(&[]);
            }
            if a[key.len()] == b'=' {
                return Some(&a[key.len() + 1..]);
            }
        }
        i += 1;
        if i > 16 {
            return None;
        }
    }
}

pub fn has_arg(args: *mut *const c_char, key: &[u8]) -> bool {
    if args.is_null() {
        return false;
    }
    let mut i = 0usize;
    loop {
        let p = unsafe { *args.add(i) };
        if p.is_null() {
            return false;
        }
        let a = unsafe { c_bytes(p) };
        if eq(a, key) {
            return true;
        }
        i += 1;
        if i > 16 {
            return false;
        }
    }
}

pub fn parse_u32(s: &[u8]) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u32;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.saturating_mul(10).saturating_add((b - b'0') as u32);
    }
    Some(v)
}
