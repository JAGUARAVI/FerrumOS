// Small formatting / string helpers.  No allocation anywhere: everything works
// on fixed-size stack buffers.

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
        for &b in s.as_bytes() {
            self.push(b);
        }
    }

    pub fn push_bytes(&mut self, s: &[u8]) {
        for &b in s {
            self.push(b);
        }
    }

    pub fn u64(&mut self, mut v: u64) {
        let mut tmp = [0u8; 20];
        let mut i = tmp.len();
        if v == 0 {
            self.push(b'0');
            return;
        }
        while v > 0 {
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

/// Human readable byte size ("512 B", "3.4 KiB", "967 MiB").
pub fn size_str(v: u64) -> Buf<24> {
    let mut b = Buf::new();
    if v < 1024 {
        b.u64(v);
        b.push_str(" B");
    } else if v < 1024 * 1024 {
        let x = v * 10 / 1024;
        b.u64(x / 10);
        b.push(b'.');
        b.u64(x % 10);
        b.push_str(" KiB");
    } else {
        let x = v * 10 / (1024 * 1024);
        b.u64(x / 10);
        b.push(b'.');
        b.u64(x % 10);
        b.push_str(" MiB");
    }
    b
}

/// "12m 05s" style uptime.
pub fn uptime_str(ms: u64) -> Buf<24> {
    let mut b = Buf::new();
    let secs = ms / 1000;
    let h = secs / 3600;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    if h > 0 {
        b.u64(h);
        b.push_str("h ");
        b.u64_pad(m, 2);
        b.push_str("m");
    } else if m > 0 {
        b.u64(m);
        b.push_str("m ");
        b.u64_pad(s, 2);
        b.push_str("s");
    } else {
        b.u64(s);
        b.push_str("s");
    }
    b
}

/// Number with thin groupings is overkill; plain thousands separators.
pub fn dec_grouped(v: u64) -> Buf<24> {
    let mut b = Buf::new();
    let mut tmp = [0u8; 20];
    let mut n = 0;
    let mut x = v;
    if x == 0 {
        b.push(b'0');
        return b;
    }
    while x > 0 {
        tmp[n] = b'0' + (x % 10) as u8;
        x /= 10;
        n += 1;
    }
    for i in (0..n).rev() {
        b.push(tmp[i]);
        if i != 0 && i % 3 == 0 {
            b.push(b',');
        }
    }
    b
}

pub fn starts_with(s: &[u8], p: &[u8]) -> bool {
    s.len() >= p.len() && &s[..p.len()] == p
}

pub fn eq(s: &[u8], p: &[u8]) -> bool {
    s.len() == p.len() && s == p
}

pub fn trim(s: &[u8]) -> &[u8] {
    let mut a = 0;
    let mut b = s.len();
    while a < b && (s[a] == b' ' || s[a] == b'\t' || s[a] == b'\r') {
        a += 1;
    }
    while b > a && (s[b - 1] == b' ' || s[b - 1] == b'\t' || s[b - 1] == b'\r') {
        b -= 1;
    }
    &s[a..b]
}

/// Split "cmd arg1 arg2" into the command and the remainder.
pub fn split_cmd(line: &[u8]) -> (&[u8], &[u8]) {
    let line = trim(line);
    let mut i = 0;
    while i < line.len() && line[i] != b' ' && line[i] != b'\t' {
        i += 1;
    }
    let cmd = &line[..i];
    while i < line.len() && (line[i] == b' ' || line[i] == b'\t') {
        i += 1;
    }
    (cmd, &line[i..])
}

/// Bytewise lowercase comparison for ASCII commands.
pub fn eq_ci(s: &[u8], p: &[u8]) -> bool {
    if s.len() != p.len() {
        return false;
    }
    for i in 0..s.len() {
        let a = s[i].to_ascii_lowercase();
        let b = p[i].to_ascii_lowercase();
        if a != b {
            return false;
        }
    }
    true
}

/// Make a path absolute against `/` (this filesystem has no cwd).
pub fn normalize_path(p: &[u8], out: &mut [u8]) -> usize {
    let p = trim(p);
    let mut n = 0;
    if p.is_empty() {
        out[0] = b'/';
        return 1;
    }
    if p[0] != b'/' {
        out[0] = b'/';
        n = 1;
    }
    for &b in p {
        if n + 1 >= out.len() {
            break;
        }
        // collapse duplicate slashes
        if b == b'/' && n > 0 && out[n - 1] == b'/' {
            continue;
        }
        out[n] = b;
        n += 1;
    }
    // strip trailing slash except root
    while n > 1 && out[n - 1] == b'/' {
        n -= 1;
    }
    n
}
