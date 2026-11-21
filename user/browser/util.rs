// Small no-allocation helpers shared by the browser modules.

use core::fmt;

pub struct Buf<const N: usize> {
    pub d: [u8; N],
    pub n: usize,
}

impl<const N: usize> Buf<N> {
    pub const fn new() -> Self {
        Buf { d: [0; N], n: 0 }
    }

    pub fn clear(&mut self) {
        self.n = 0;
    }

    pub fn push(&mut self, b: u8) {
        if self.n < N {
            self.d[self.n] = b;
            self.n += 1;
        }
    }

    pub fn push_str(&mut self, s: &str) {
        self.push_bytes(s.as_bytes());
    }

    pub fn push_bytes(&mut self, s: &[u8]) {
        for &b in s {
            self.push(b);
        }
    }

    pub fn u64(&mut self, mut v: u64) {
        let mut tmp = [0u8; 20];
        if v == 0 {
            self.push(b'0');
            return;
        }
        let mut i = tmp.len();
        while v > 0 && i > 0 {
            i -= 1;
            tmp[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        self.push_bytes(&tmp[i..]);
    }

    pub fn i64(&mut self, v: i64) {
        if v < 0 {
            self.push(b'-');
            self.u64(v.unsigned_abs());
        } else {
            self.u64(v as u64);
        }
    }

    pub fn u64_pad(&mut self, v: u64, width: usize) {
        let mut tmp = [0u8; 20];
        let mut n = 0;
        let mut x = v;
        if x == 0 {
            tmp[0] = b'0';
            n = 1;
        } else {
            while x > 0 && n < tmp.len() {
                tmp[n] = b'0' + (x % 10) as u8;
                x /= 10;
                n += 1;
            }
        }
        for _ in n..width {
            self.push(b'0');
        }
        let mut i = n;
        while i > 0 {
            i -= 1;
            self.push(tmp[i]);
        }
    }

    pub fn hex(&mut self, v: u64) {
        self.push_str("0x");
        let mut started = false;
        for i in (0..16).rev() {
            let d = ((v >> (i * 4)) & 0xf) as u8;
            if d != 0 || started || i == 0 {
                started = true;
                self.push(if d < 10 { b'0' + d } else { b'a' + d - 10 });
            }
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.d[..self.n]
    }

    pub fn as_str(&self) -> &str {
        unsafe { core::str::from_utf8_unchecked(&self.d[..self.n]) }
    }
}

impl<const N: usize> fmt::Write for Buf<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.push_str(s);
        Ok(())
    }
}

pub fn trim(mut s: &[u8]) -> &[u8] {
    while !s.is_empty() && matches!(s[0], b' ' | b'\t' | b'\r' | b'\n') {
        s = &s[1..];
    }
    while !s.is_empty() && matches!(s[s.len() - 1], b' ' | b'\t' | b'\r' | b'\n') {
        s = &s[..s.len() - 1];
    }
    s
}

pub fn starts_with(s: &[u8], p: &[u8]) -> bool {
    s.len() >= p.len() && &s[..p.len()] == p
}

pub fn eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a == b
}

pub fn eq_ci(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i].to_ascii_lowercase() != b[i].to_ascii_lowercase() {
            return false;
        }
        i += 1;
    }
    true
}

pub fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if hay.len() < needle.len() {
        return None;
    }
    let mut i = 0;
    while i + needle.len() <= hay.len() {
        if &hay[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

pub fn find_ci(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if hay.len() < needle.len() {
        return None;
    }
    let mut i = 0;
    while i + needle.len() <= hay.len() {
        let mut ok = true;
        let mut j = 0;
        while j < needle.len() {
            if hay[i + j].to_ascii_lowercase() != needle[j].to_ascii_lowercase() {
                ok = false;
                break;
            }
            j += 1;
        }
        if ok {
            return Some(i);
        }
        i += 1;
    }
    None
}

pub fn parse_dec(s: &[u8]) -> Option<i32> {
    let s = trim(s);
    if s.is_empty() {
        return None;
    }
    let mut i = 0;
    let mut neg = false;
    if s[0] == b'-' || s[0] == b'+' {
        neg = s[0] == b'-';
        i = 1;
    }
    let mut v: i32 = 0;
    let mut any = false;
    while i < s.len() {
        let b = s[i];
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.saturating_mul(10).saturating_add((b - b'0') as i32);
        any = true;
        i += 1;
    }
    if !any {
        return None;
    }
    Some(if neg { -v } else { v })
}

pub fn parse_hex(s: &[u8]) -> Option<u32> {
    let s = trim(s);
    if s.is_empty() {
        return None;
    }
    let mut v: u32 = 0;
    for &b in s {
        let d = match b {
            b'0'..=b'9' => (b - b'0') as u32,
            b'a'..=b'f' => (b - b'a' + 10) as u32,
            b'A'..=b'F' => (b - b'A' + 10) as u32,
            _ => return None,
        };
        v = v.wrapping_mul(16).wrapping_add(d);
    }
    Some(v)
}

pub fn copy_into(dst: &mut [u8], s: &[u8]) -> usize {
    let n = s.len().min(dst.len());
    dst[..n].copy_from_slice(&s[..n]);
    n
}

/// Length of a NUL-free string (used for label buffers).
pub fn cstr_len(s: &[u8]) -> usize {
    s.iter().position(|&b| b == 0).unwrap_or(s.len())
}
