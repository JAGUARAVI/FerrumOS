//! Argon2 PHC string encoding, bounded parameter policy, and verification.
//!
//! M1 shadow strings use exactly:
//!
//! `$argon2id$v=19$m=<KiB>,t=<passes>,p=<lanes>$<salt-b64>$<tag-b64>`
//!
//! Salt and tag use the PHC/standard base64 alphabet without `=` padding.
//! The parser rejects unknown parameters, duplicate parameters, padding,
//! trailing bytes, and costs outside the policy bounds below.  Verification
//! compares the computed tag with [`crate::auth::ct::eq`] (no byte-wise early
//! exit).  This is a password-hash verifier, not a general-purpose PHC
//! library: only Argon2id v19 is accepted.

use crate::auth::argon2::{self, Config};
use crate::auth::ct;

pub const TAG_LEN: usize = 32;
pub const MAX_SALT: usize = 64;
pub const MAX_TAG: usize = 64;
pub const MAX_PHC_LEN: usize = 256;

/// Shadow verification policy bounds.  These are denial-of-service guards for
/// a parser that may read a file writable by root only; they are not a claim
/// that larger parameters are cryptographically weak.
pub const POLICY_MIN_TAG: usize = 16;
pub const POLICY_MAX_M_KIB: u32 = 256 * 1024;
pub const POLICY_MAX_T: u32 = 10;
pub const POLICY_MAX_P: u32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Params {
    pub m_kib: u32,
    pub t: u32,
    pub p: u32,
}

#[derive(Clone, Copy)]
pub struct Parsed {
    params: Params,
    salt: [u8; MAX_SALT],
    salt_len: usize,
    tag: [u8; MAX_TAG],
    tag_len: usize,
}

impl Parsed {
    pub fn params(&self) -> Params {
        self.params
    }

    pub fn salt(&self) -> &[u8] {
        &self.salt[..self.salt_len]
    }

    pub fn tag(&self) -> &[u8] {
        &self.tag[..self.tag_len]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Wrong prefix, missing/extra `$` field, or non-UTF-8 bytes.
    Format,
    /// Not `v=19`.
    Version,
    /// Parameter syntax/duplicate/unknown parameter.
    Params,
    /// Salt base64/length.
    Salt,
    /// Tag base64/length.
    Tag,
    /// A parameter is outside the verification policy.
    Cost,
    /// The supplied Argon2 work area is too small for the parsed cost.
    WorkTooSmall,
    Hash,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verify {
    Ok,
    Wrong,
}

fn fail(_: argon2::Error) -> Error {
    Error::Hash
}

/// Parse a PHC Argon2id string with the strict M1 policy.
pub fn parse(input: &[u8]) -> Result<Parsed, Error> {
    if input.is_empty() || input.len() > MAX_PHC_LEN {
        return Err(Error::Format);
    }
    let s = core::str::from_utf8(input).map_err(|_| Error::Format)?;
    let rest = if let Some(rest) = s.strip_prefix("$argon2id$v=19$") {
        rest
    } else if s.starts_with("$argon2id$") {
        return Err(Error::Version);
    } else {
        return Err(Error::Format);
    };
    let mut fields = rest.split('$');
    let params_s = fields.next().ok_or(Error::Format)?;
    let salt_s = fields.next().ok_or(Error::Format)?;
    let tag_s = fields.next().ok_or(Error::Format)?;
    if fields.next().is_some() || params_s.is_empty() || salt_s.is_empty() || tag_s.is_empty() {
        return Err(Error::Format);
    }

    let mut seen_m = false;
    let mut seen_t = false;
    let mut seen_p = false;
    let mut params = Params { m_kib: 0, t: 0, p: 0 };
    let mut parts = params_s.split(',');
    let mut count = 0usize;
    for part in parts.by_ref() {
        count += 1;
        let (key, value) = part.split_once('=').ok_or(Error::Params)?;
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::Params);
        }
        let v: u32 = value.parse().map_err(|_| Error::Params)?;
        match key {
            "m" if !seen_m => {
                seen_m = true;
                params.m_kib = v;
            }
            "t" if !seen_t => {
                seen_t = true;
                params.t = v;
            }
            "p" if !seen_p => {
                seen_p = true;
                params.p = v;
            }
            _ => return Err(Error::Params),
        }
    }
    if count != 3 || !(seen_m && seen_t && seen_p) {
        return Err(Error::Params);
    }
    if params.p == 0
        || params.p > POLICY_MAX_P
        || params.t == 0
        || params.t > POLICY_MAX_T
        || params.m_kib < 8 * params.p
        || params.m_kib > POLICY_MAX_M_KIB
    {
        return Err(Error::Cost);
    }

    let mut salt = [0u8; MAX_SALT];
    let salt_len = b64_decode(salt_s.as_bytes(), &mut salt)?;
    if salt_len < argon2::MIN_SALT || salt_len > MAX_SALT {
        return Err(Error::Salt);
    }
    let mut tag = [0u8; MAX_TAG];
    let tag_len = b64_decode(tag_s.as_bytes(), &mut tag)?;
    if tag_len < POLICY_MIN_TAG || tag_len > MAX_TAG {
        return Err(Error::Tag);
    }
    Ok(Parsed {
        params,
        salt,
        salt_len,
        tag,
        tag_len,
    })
}

/// Format a PHC string.  `out` must hold [`MAX_PHC_LEN`] bytes for arbitrary
/// accepted parameters; this function reports how many bytes it wrote.  It
/// formats into a local buffer first, so a too-small `out` never receives a
/// partial string.
pub fn format(
    out: &mut [u8],
    params: Params,
    salt: &[u8],
    tag: &[u8],
) -> Result<usize, Error> {
    validate_for_format(params, salt, tag)?;
    let mut tmp = [0u8; MAX_PHC_LEN];
    let mut pos = 0usize;
    put(&mut tmp, &mut pos, b"$argon2id$v=19$m=")?;
    put_u32(&mut tmp, &mut pos, params.m_kib)?;
    put(&mut tmp, &mut pos, b",t=")?;
    put_u32(&mut tmp, &mut pos, params.t)?;
    put(&mut tmp, &mut pos, b",p=")?;
    put_u32(&mut tmp, &mut pos, params.p)?;
    put(&mut tmp, &mut pos, b"$")?;
    b64_encode(&mut tmp, &mut pos, salt)?;
    put(&mut tmp, &mut pos, b"$")?;
    b64_encode(&mut tmp, &mut pos, tag)?;
    if pos > out.len() {
        return Err(Error::Format);
    }
    out[..pos].copy_from_slice(&tmp[..pos]);
    Ok(pos)
}

fn validate_for_format(params: Params, salt: &[u8], tag: &[u8]) -> Result<(), Error> {
    if params.p == 0
        || params.p > POLICY_MAX_P
        || params.t == 0
        || params.t > POLICY_MAX_T
        || params.m_kib < 8 * params.p
        || params.m_kib > POLICY_MAX_M_KIB
    {
        return Err(Error::Cost);
    }
    if salt.len() < argon2::MIN_SALT || salt.len() > MAX_SALT {
        return Err(Error::Salt);
    }
    if tag.len() < POLICY_MIN_TAG || tag.len() > MAX_TAG {
        return Err(Error::Tag);
    }
    Ok(())
}

/// Hash a password into a PHC string using the M1 32-byte tag.  The caller
/// supplies the CSPRNG salt (16 bytes recommended) and the Argon2 work area.
pub fn hash_password(
    out: &mut [u8],
    password: &[u8],
    salt: &[u8],
    params: Params,
    work: &mut [u64],
) -> Result<usize, Error> {
    validate_for_format(params, salt, &[0u8; TAG_LEN])?;
    let cfg = Config::new(params.m_kib, params.t, params.p);
    let need = cfg.work_words().map_err(fail)?;
    if work.len() < need {
        return Err(Error::WorkTooSmall);
    }
    let mut tag = [0u8; TAG_LEN];
    let r = argon2::argon2id(&mut tag, password, salt, &[], &[], cfg, work);
    if let Err(e) = r {
        argon2::wipe_work(work);
        return Err(fail(e));
    }
    let n = format(out, params, salt, &tag);
    ct::wipe_bytes(&mut tag);
    // The work area is password-derived; do not leave it for the caller
    // unless the caller explicitly wants it (none does in this tree).
    argon2::wipe_work(work);
    n
}

/// Verify a password against a PHC string.  The work area is wiped on every
/// path after Argon2 has run.
pub fn verify(password: &[u8], phc: &[u8], work: &mut [u64]) -> Result<Verify, Error> {
    let parsed = parse(phc)?;
    let cfg = Config::new(parsed.params.m_kib, parsed.params.t, parsed.params.p);
    let need = cfg.work_words().map_err(fail)?;
    if work.len() < need {
        return Err(Error::WorkTooSmall);
    }
    let mut tag = [0u8; MAX_TAG];
    let result = argon2::argon2id(
        &mut tag[..parsed.tag_len],
        password,
        parsed.salt(),
        &[],
        &[],
        cfg,
        work,
    );
    argon2::wipe_work(work);
    if let Err(e) = result {
        return Err(fail(e));
    }
    let ok = ct::eq(&tag[..parsed.tag_len], parsed.tag());
    ct::wipe_bytes(&mut tag);
    Ok(if ok { Verify::Ok } else { Verify::Wrong })
}

// ---------------------------------------------------------------------------
// base64 (standard alphabet, no padding) for PHC salt/tag fields
// ---------------------------------------------------------------------------

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_value(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn b64_decode(input: &[u8], out: &mut [u8]) -> Result<usize, Error> {
    if input.is_empty() || input.len() % 4 == 1 {
        return Err(Error::Format);
    }
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    let mut pos = 0usize;
    for &c in input {
        let v = b64_value(c).ok_or(Error::Format)?;
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            if pos >= out.len() {
                return Err(Error::Format);
            }
            out[pos] = ((acc >> bits) & 0xff) as u8;
            pos += 1;
        }
    }
    // Canonical unpadded base64: leftover bits must be zero.
    if bits > 0 {
        let mask = (1u32 << bits) - 1;
        if acc & mask != 0 {
            return Err(Error::Format);
        }
    }
    Ok(pos)
}

fn b64_encode(out: &mut [u8], pos: &mut usize, input: &[u8]) -> Result<(), Error> {
    let mut chunks = input.chunks_exact(3);
    for chunk in &mut chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | chunk[2] as u32;
        put_byte(out, pos, B64[((n >> 18) & 63) as usize])?;
        put_byte(out, pos, B64[((n >> 12) & 63) as usize])?;
        put_byte(out, pos, B64[((n >> 6) & 63) as usize])?;
        put_byte(out, pos, B64[(n & 63) as usize])?;
    }
    match chunks.remainder() {
        [a] => {
            let n = (*a as u32) << 16;
            put_byte(out, pos, B64[((n >> 18) & 63) as usize])?;
            put_byte(out, pos, B64[((n >> 12) & 63) as usize])?;
        }
        [a, b] => {
            let n = ((*a as u32) << 16) | ((*b as u32) << 8);
            put_byte(out, pos, B64[((n >> 18) & 63) as usize])?;
            put_byte(out, pos, B64[((n >> 12) & 63) as usize])?;
            put_byte(out, pos, B64[((n >> 6) & 63) as usize])?;
        }
        _ => {}
    }
    Ok(())
}

fn put(out: &mut [u8], pos: &mut usize, bytes: &[u8]) -> Result<(), Error> {
    if *pos + bytes.len() > out.len() {
        return Err(Error::Format);
    }
    out[*pos..*pos + bytes.len()].copy_from_slice(bytes);
    *pos += bytes.len();
    Ok(())
}

fn put_byte(out: &mut [u8], pos: &mut usize, b: u8) -> Result<(), Error> {
    if *pos >= out.len() {
        return Err(Error::Format);
    }
    out[*pos] = b;
    *pos += 1;
    Ok(())
}

fn put_u32(out: &mut [u8], pos: &mut usize, mut v: u32) -> Result<(), Error> {
    let mut buf = [0u8; 10];
    let mut n = 0usize;
    if v == 0 {
        return put_byte(out, pos, b'0');
    }
    while v > 0 {
        buf[n] = b'0' + (v % 10) as u8;
        v /= 10;
        n += 1;
    }
    while n > 0 {
        n -= 1;
        put_byte(out, pos, buf[n])?;
    }
    Ok(())
}
