// HTTP/1.1 client over the FerrumOS socket syscalls, with an optional
// rustls transport for https:// (third_party/tls).
//
// syscall ABI (from the kernel network task):
//   33 socket(domain=2, type=1|2, proto=0) -> fd
//   34 connect(fd, sockaddr_in*, 16)
//   35 send(fd, buf, len, flags)
//   36 recv(fd, buf, len, flags)
//   37 resolve(host, len, u32* out)
//   38 netinfo
//
// sockaddr_in is { u16 family=2, u16 port (BE), u32 addr (network order),
// 8 zero bytes }.  Everything here is bounded and every wait has a retry cap
// so a missing NIC or a silent peer can never wedge the browser.
//
// An https:// URL never falls back to plaintext: if DNS, TCP, the TLS
// handshake or certificate verification fails, the caller gets E_TLS and a
// human-readable reason from rustls.

use crate::util::{eq_ci, find, find_ci, trim, Buf};

const SYS_SOCKET: usize = 33;
const SYS_CONNECT: usize = 34;
const SYS_SEND: usize = 35;
const SYS_RECV: usize = 36;
const SYS_RESOLVE: usize = 37;

pub const SOCK_TCP: usize = 1;
const AF_INET: usize = 2;

pub const E_BADURL: u8 = 1;
pub const E_RESOLVE: u8 = 2;
pub const E_CONNECT: u8 = 3;
pub const E_SEND: u8 = 4;
pub const E_TIMEOUT: u8 = 5;
pub const E_PROTOCOL: u8 = 6;
pub const E_TLS: u8 = 7;
pub const E_TOOBIG: u8 = 8;
pub const E_NET: u8 = 9;
pub const E_DOWNGRADE: u8 = 10;

pub const MAX_BODY: usize = 1024 * 1024;

/// Compressed responses are decoded into a separate bounded scratch arena.
/// The wire cap is lower than `MAX_BODY` because a 1 MiB DEFLATE stream can
/// legitimately expand far past 1 MiB; `gzip::MAX_OUTPUT` is the real bound.
pub const MAX_WIRE_BODY: usize = 1024 * 1024;

/// Application protocol actually used for the last response.  Plain HTTP is
/// always HTTP/1.1; HTTPS reflects the ALPN result.  There is no h2c.
pub const PROTO_NONE: u8 = 0;
pub const PROTO_H1: u8 = 1;
pub const PROTO_H2: u8 = 2;

const ALPN_H1: u8 = 1;
const ALPN_H2: u8 = 2;
const ALPN_UNKNOWN: u8 = 3;

#[derive(Clone, Copy)]
pub struct HttpUrl {
    pub host: [u8; 128],
    pub host_len: usize,
    pub port: u16,
    pub path: [u8; 512],
    pub path_len: usize,
    pub tls: bool,
}

impl HttpUrl {
    pub const fn empty() -> Self {
        HttpUrl {
            host: [0; 128],
            host_len: 0,
            port: 80,
            path: [0; 512],
            path_len: 0,
            tls: false,
        }
    }

    pub fn host(&self) -> &[u8] {
        &self.host[..self.host_len]
    }

    pub fn path(&self) -> &[u8] {
        &self.path[..self.path_len]
    }

    fn default_port(&self) -> u16 {
        if self.tls {
            443
        } else {
            80
        }
    }

    pub fn host_header<const N: usize>(&self, out: &mut Buf<N>) {
        out.push_bytes(self.host());
        if self.port != self.default_port() {
            out.push(b':');
            out.u64(self.port as u64);
        }
    }
}

pub struct HttpOutcome {
    pub ok: bool,
    pub status: u16,
    pub reason: [u8; 48],
    pub reason_len: usize,
    pub content_type: [u8; 64],
    pub ct_len: usize,
    pub body_len: usize,
    pub final_url: [u8; 512],
    pub final_len: usize,
    pub redirects: u8,
    pub err: u8,
    pub truncated: bool,
    pub tls_kind: u8,
    pub tls_msg: [u8; 200],
    pub tls_len: usize,
    pub tls_version: u8, // 12 or 13 when the handshake completed
    pub proto: u8,       // PROTO_*: application protocol for the response
}

impl HttpOutcome {
    fn empty() -> Self {
        HttpOutcome {
            ok: false,
            status: 0,
            reason: [0; 48],
            reason_len: 0,
            content_type: [0; 64],
            ct_len: 0,
            body_len: 0,
            final_url: [0; 512],
            final_len: 0,
            redirects: 0,
            err: E_PROTOCOL,
            truncated: false,
            tls_kind: 0,
            tls_msg: [0; 200],
            tls_len: 0,
            tls_version: 0,
            proto: PROTO_NONE,
        }
    }

    pub fn proto_name(&self) -> &'static [u8] {
        match self.proto {
            PROTO_H2 => b"h2",
            PROTO_H1 => b"http/1.1",
            _ => b"none",
        }
    }
    pub fn content_type(&self) -> &[u8] {
        &self.content_type[..self.ct_len]
    }
    pub fn final_url(&self) -> &[u8] {
        &self.final_url[..self.final_len]
    }
    pub fn tls_message(&self) -> &[u8] {
        &self.tls_msg[..self.tls_len]
    }
}

pub fn err_str(e: u8) -> &'static [u8] {
    match e {
        E_BADURL => b"malformed URL",
        E_RESOLVE => b"host name could not be resolved",
        E_CONNECT => b"connection failed (offline or no route)",
        E_SEND => b"request could not be sent",
        E_TIMEOUT => b"the server did not answer in time",
        E_PROTOCOL => b"the server sent an invalid HTTP response",
        E_TLS => b"TLS handshake or certificate verification failed",
        E_TOOBIG => b"response body exceeds the 1 MiB limit",
        E_DOWNGRADE => b"refused a secure-to-plaintext redirect",
        _ => b"network unavailable",
    }
}

// ---------------------------------------------------------------------------
// raw socket wrappers
// ---------------------------------------------------------------------------

fn sys_socket() -> isize {
    unsafe { crate::syscall3(SYS_SOCKET, AF_INET, SOCK_TCP, 0) }
}

fn sys_connect(fd: usize, addr: &[u8; 16]) -> isize {
    unsafe { crate::syscall3(SYS_CONNECT, fd, addr.as_ptr() as usize, addr.len()) }
}

fn sys_send(fd: usize, buf: &[u8]) -> isize {
    unsafe { crate::syscall4(SYS_SEND, fd, buf.as_ptr() as usize, buf.len(), 0) }
}

fn sys_recv(fd: usize, buf: &mut [u8]) -> isize {
    unsafe { crate::syscall4(SYS_RECV, fd, buf.as_mut_ptr() as usize, buf.len(), 0) }
}

fn sys_resolve(host: &[u8]) -> Option<[u8; 4]> {
    let mut ip = [0u8; 4];
    let r = unsafe {
        crate::syscall3(
            SYS_RESOLVE,
            host.as_ptr() as usize,
            host.len(),
            ip.as_mut_ptr() as usize,
        )
    };
    if r < 0 || ip == [0, 0, 0, 0] {
        return None;
    }
    Some(ip)
}

pub fn parse_ipv4(s: &[u8]) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut n = 0usize;
    let mut i = 0usize;
    while i <= s.len() {
        if i == s.len() || s[i] == b'.' {
            if n >= 4 || i == 0 {
                return None;
            }
            // reparse this component
            let end = i;
            let mut start = end;
            while start > 0 && s[start - 1] != b'.' {
                start -= 1;
            }
            let part = &s[start..end];
            if part.is_empty() {
                return None;
            }
            let mut v: u32 = 0;
            for &b in part {
                if !b.is_ascii_digit() {
                    return None;
                }
                v = v * 10 + (b - b'0') as u32;
                if v > 255 {
                    return None;
                }
            }
            out[n] = v as u8;
            n += 1;
        }
        i += 1;
    }
    if n == 4 {
        Some(out)
    } else {
        None
    }
}

pub fn parse_http_url(url: &[u8]) -> Option<HttpUrl> {
    let url = trim(url);
    let (rest, tls, default_port) = if let Some(p) = find_ci(url, b"http://") {
        if p != 0 {
            return None;
        }
        (&url[7..], false, 80u16)
    } else if let Some(p) = find_ci(url, b"https://") {
        if p != 0 {
            return None;
        }
        (&url[8..], true, 443u16)
    } else {
        return None;
    };
    let mut u = HttpUrl::empty();
    u.tls = tls;
    u.port = default_port;
    let mut i = 0usize;
    while i < rest.len() && rest[i] != b'/' && rest[i] != b'?' && rest[i] != b'#' {
        i += 1;
    }
    let hostport = &rest[..i];
    if hostport.is_empty() {
        return None;
    }
    let (host, port) = match hostport.iter().rposition(|&b| b == b':') {
        Some(p) => {
            let ps = &hostport[p + 1..];
            if ps.is_empty() {
                (&hostport[..p], default_port)
            } else {
                let mut v: u32 = 0;
                for &b in ps {
                    if !b.is_ascii_digit() {
                        return None;
                    }
                    v = v.saturating_mul(10).saturating_add((b - b'0') as u32);
                }
                if v == 0 || v > 65535 {
                    return None;
                }
                (&hostport[..p], v as u16)
            }
        }
        None => (hostport, default_port),
    };
    if host.is_empty() || host.len() > u.host.len() {
        return None;
    }
    u.host[..host.len()].copy_from_slice(host);
    u.host_len = host.len();
    u.port = port;
    let mut pi = i;
    if pi >= rest.len() || rest[pi] != b'/' {
        u.path[0] = b'/';
        u.path_len = 1;
    } else {
        if rest[pi] == b'/' && pi + 1 < rest.len() && rest[pi + 1] == b'/' {
            return None;
        }
        while pi < rest.len() && rest[pi] != b'#' {
            if u.path_len < u.path.len() {
                u.path[u.path_len] = rest[pi];
                u.path_len += 1;
            }
            pi += 1;
        }
        if u.path_len == 0 {
            u.path[0] = b'/';
            u.path_len = 1;
        }
    }
    Some(u)
}

pub fn resolve_host(host: &[u8]) -> Option<[u8; 4]> {
    if let Some(ip) = parse_ipv4(host) {
        return Some(ip);
    }
    sys_resolve(host)
}

fn make_sockaddr(ip: [u8; 4], port: u16) -> [u8; 16] {
    let mut a = [0u8; 16];
    a[0..2].copy_from_slice(&2u16.to_le_bytes());
    a[2..4].copy_from_slice(&port.to_be_bytes());
    a[4..8].copy_from_slice(&ip);
    a
}

#[cfg(ferrum_https)]
fn tls_send(fd: usize, ptr: *const u8, len: usize) -> isize {
    unsafe { crate::syscall4(SYS_SEND, fd, ptr as usize, len, 0) }
}

#[cfg(ferrum_https)]
fn tls_recv(fd: usize, ptr: *mut u8, len: usize) -> isize {
    unsafe { crate::syscall4(SYS_RECV, fd, ptr as usize, len, 0) }
}

#[derive(Clone, Copy)]
struct TlsFailure {
    kind: u8,
    msg: [u8; 200],
    len: usize,
}

impl TlsFailure {
    fn new(kind: u8, msg: &[u8]) -> Self {
        let mut e = TlsFailure {
            kind,
            msg: [0; 200],
            len: 0,
        };
        e.len = msg.len().min(e.msg.len() - 1);
        e.msg[..e.len].copy_from_slice(&msg[..e.len]);
        e
    }
    fn message(&self) -> &[u8] {
        &self.msg[..self.len]
    }
}

#[cfg(ferrum_https)]
fn conv_tls_error(e: ferrum_tls::TlsError) -> TlsFailure {
    TlsFailure::new(e.kind, e.message())
}

/// One HTTP connection: plain TCP or an authenticated rustls session.
/// There is deliberately no fallback path from TLS to TCP.
struct Conn {
    fd: usize,
    #[cfg(ferrum_https)]
    tls: Option<ferrum_tls::TlsConn>,
    #[cfg(ferrum_https)]
    tls_err: Option<TlsFailure>,
    version: u8,
    alpn: u8,
}

impl Conn {
    fn open(url: &HttpUrl, ip: [u8; 4]) -> Result<Conn, TlsFailure> {
        let fd = sys_socket();
        if fd < 0 {
            return Err(TlsFailure::new(9, b"socket() failed"));
        }
        let fd = fd as usize;
        let addr = make_sockaddr(ip, url.port);
        if sys_connect(fd, &addr) < 0 {
            crate::close(fd);
            return Err(TlsFailure::new(
                9,
                b"TCP connect failed (offline or no route)",
            ));
        }
        if !url.tls {
            return Ok(Conn {
                fd,
                #[cfg(ferrum_https)]
                tls: None,
                #[cfg(ferrum_https)]
                tls_err: None,
                version: 0,
                alpn: 0,
            });
        }
        #[cfg(ferrum_https)]
        {
            if !crate::tls::ready() {
                crate::close(fd);
                return Err(TlsFailure::new(
                    ferrum_tls::E_MEMORY,
                    b"TLS heap or platform hooks unavailable",
                ));
            }
            crate::tls::refresh_clock();
            return match ferrum_tls::TlsConn::connect(fd, url.host(), tls_send, tls_recv) {
                Ok(t) => {
                    let version = t.protocol_version();
                    // ALPN decides the application protocol; it never
                    // changes after the handshake.  A server selecting a
                    // protocol we did not offer is a hard failure (rustls
                    // normally rejects that itself).
                    let alpn = match t.alpn_protocol() {
                        Some(b"h2") => ALPN_H2,
                        Some(b"http/1.1") => ALPN_H1,
                        None => 0,
                        Some(_) => ALPN_UNKNOWN,
                    };
                    Ok(Conn {
                        fd,
                        tls: Some(t),
                        tls_err: None,
                        version,
                        alpn,
                    })
                }
                Err(e) => {
                    crate::close(fd);
                    Err(conv_tls_error(e))
                }
            };
        }
        #[cfg(not(ferrum_https))]
        {
            crate::close(fd);
            Err(TlsFailure::new(9, b"this build has no TLS transport"))
        }
    }

    fn take_tls_error(&mut self) -> Option<TlsFailure> {
        #[cfg(ferrum_https)]
        {
            self.tls_err.take()
        }
        #[cfg(not(ferrum_https))]
        {
            None
        }
    }

    fn send_all(&mut self, data: &[u8]) -> bool {
        #[cfg(ferrum_https)]
        if let Some(t) = self.tls.as_mut() {
            return match t.write_all(data) {
                Ok(()) => true,
                Err(e) => {
                    self.tls_err = Some(conv_tls_error(e));
                    false
                }
            };
        }
        {
            let mut off = 0usize;
            let mut retries = 0;
            while off < data.len() {
                let n = sys_send(self.fd, &data[off..]);
                if n > 0 {
                    off += n as usize;
                    retries = 0;
                } else if retries < 4 {
                    retries += 1;
                } else {
                    return false;
                }
            }
            true
        }
    }

    fn recv(&mut self, out: &mut [u8]) -> isize {
        #[cfg(ferrum_https)]
        if let Some(t) = self.tls.as_mut() {
            return match t.read(out) {
                Ok(n) => n as isize,
                Err(e) => {
                    self.tls_err = Some(conv_tls_error(e));
                    -1
                }
            };
        }
        sys_recv(self.fd, out)
    }

    fn shutdown(&mut self) {
        #[cfg(ferrum_https)]
        if let Some(t) = self.tls.as_mut() {
            t.close();
        }
        crate::close(self.fd);
        self.fd = usize::MAX;
    }
}

#[cfg(ferrum_https)]
impl crate::http2::Io for Conn {
    fn send_all(&mut self, data: &[u8]) -> bool {
        Conn::send_all(self, data)
    }

    fn recv(&mut self, out: &mut [u8]) -> isize {
        Conn::recv(self, out)
    }

    fn take_error(&mut self) -> Option<(u8, [u8; 200], usize)> {
        self.take_tls_error().map(|e| (e.kind, e.msg, e.len))
    }
}

fn copy_final(out: &mut [u8; 512], url: &[u8]) -> usize {
    let n = url.len().min(out.len());
    out[..n].copy_from_slice(&url[..n]);
    n
}

/// Resolve a Location (or image src) against the current URL.  Returns the
/// URL to request next; `tls` is set for an explicitly secure reference.
/// Relative references inherit the base scheme, so an HTTPS page stays HTTPS.
pub fn resolve_location(base: &[u8], loc: &[u8], out: &mut [u8; 512], tls: &mut bool) -> usize {
    let loc = trim(loc);
    if loc.is_empty() {
        return copy_final(out, base);
    }
    if loc.len() >= 8 && eq_ci(&loc[..8], b"https://") {
        *tls = true;
        return copy_final(out, loc);
    }
    if loc.len() >= 7 && eq_ci(&loc[..7], b"http://") {
        *tls = false;
        return copy_final(out, loc);
    }
    let base_tls = base.len() >= 8 && eq_ci(&base[..8], b"https://");
    let scheme_len = if base_tls {
        8
    } else if base.len() >= 7 && eq_ci(&base[..7], b"http://") {
        7
    } else {
        0
    };
    if scheme_len == 0 {
        return 0;
    }
    *tls = base_tls;
    if loc.len() >= 2 && &loc[..2] == b"//" {
        let mut b = Buf::<512>::new();
        b.push_str(if base_tls { "https:" } else { "http:" });
        b.push_bytes(loc);
        return copy_final(out, b.as_bytes());
    }
    // Base: scheme://host[:port] + path
    let mut prefix_end = 0usize;
    let rest = &base[scheme_len..];
    if let Some(slash) = rest.iter().position(|&b| b == b'/') {
        prefix_end = scheme_len + slash;
    } else {
        prefix_end = base.len();
    }
    if loc[0] == b'/' {
        let mut b = Buf::<512>::new();
        b.push_bytes(&base[..prefix_end]);
        b.push_bytes(loc);
        return copy_final(out, b.as_bytes());
    }
    if loc[0] == b'?' {
        // keep path, replace query
        let path_start = prefix_end;
        let mut q = path_start;
        while q < base.len() && base[q] != b'?' && base[q] != b'#' {
            q += 1;
        }
        let mut b = Buf::<512>::new();
        b.push_bytes(&base[..q]);
        b.push_bytes(loc);
        return copy_final(out, b.as_bytes());
    }
    // relative path: directory of base path + loc
    let mut dir_end = base.len();
    let mut i = prefix_end;
    while i < base.len() {
        if base[i] == b'?' || base[i] == b'#' {
            dir_end = i;
            break;
        }
        i += 1;
    }
    let mut slash = None;
    let mut j = dir_end;
    while j > prefix_end {
        j -= 1;
        if base[j] == b'/' {
            slash = Some(j + 1);
            break;
        }
    }
    let cut = slash.unwrap_or(prefix_end + 1);
    let mut b = Buf::<512>::new();
    b.push_bytes(&base[..cut.min(base.len())]);
    b.push_bytes(loc);
    copy_final(out, b.as_bytes())
}

fn header_value<'a>(headers: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let mut i = 0usize;
    while i < headers.len() {
        let start = i;
        while i < headers.len() && headers[i] != b'\n' {
            i += 1;
        }
        let mut line = &headers[start..i];
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        i += 1;
        if let Some(colon) = line.iter().position(|&b| b == b':') {
            if eq_ci(trim(&line[..colon]), name) {
                return Some(trim(&line[colon + 1..]));
            }
        }
    }
    None
}

fn parse_u32(s: &[u8]) -> Option<usize> {
    let s = trim(s);
    if s.is_empty() {
        return None;
    }
    let mut v: usize = 0;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.saturating_mul(10).saturating_add((b - b'0') as usize);
        if v > 64 * 1024 * 1024 {
            return None;
        }
    }
    Some(v)
}

fn chunk_complete(buf: &[u8]) -> bool {
    let mut i = 0usize;
    loop {
        let mut j = i;
        while j < buf.len() && buf[j] != b'\n' {
            j += 1;
        }
        if j >= buf.len() {
            return false;
        }
        let line = &buf[i..j];
        let line = if line.ends_with(b"\r") {
            &line[..line.len() - 1]
        } else {
            line
        };
        let mut sz: usize = 0;
        let mut any = false;
        for &b in line {
            let d = match b {
                b'0'..=b'9' => (b - b'0') as usize,
                b'a'..=b'f' => (b - b'a' + 10) as usize,
                b'A'..=b'F' => (b - b'A' + 10) as usize,
                b';' => break,
                _ => return false,
            };
            sz = sz.saturating_mul(16).saturating_add(d);
            any = true;
            if sz > MAX_BODY {
                return false;
            }
        }
        if !any {
            return false;
        }
        i = j + 1;
        if sz == 0 {
            return true;
        }
        if i + sz + 2 > buf.len() {
            return false;
        }
        i += sz;
        if i + 1 < buf.len() && buf[i] == b'\r' && buf[i + 1] == b'\n' {
            i += 2;
        } else if i < buf.len() && buf[i] == b'\n' {
            i += 1;
        } else {
            return false;
        }
    }
}

fn dechunk(buf: &mut [u8]) -> Option<usize> {
    let mut i = 0usize;
    let mut w = 0usize;
    loop {
        let mut j = i;
        while j < buf.len() && buf[j] != b'\n' {
            j += 1;
        }
        if j >= buf.len() && j == i {
            return None;
        }
        let line = &buf[i..j];
        let line = if line.ends_with(b"\r") {
            &line[..line.len() - 1]
        } else {
            line
        };
        let mut sz: usize = 0;
        let mut any = false;
        for &b in line {
            let d = match b {
                b'0'..=b'9' => (b - b'0') as usize,
                b'a'..=b'f' => (b - b'a' + 10) as usize,
                b'A'..=b'F' => (b - b'A' + 10) as usize,
                b';' => break,
                _ => return None,
            };
            sz = sz.saturating_mul(16).saturating_add(d);
            any = true;
            if sz > MAX_BODY || w + sz > buf.len() {
                return None;
            }
        }
        if !any {
            return None;
        }
        i = j + 1;
        if sz == 0 {
            return Some(w);
        }
        if i + sz > buf.len() {
            return None;
        }
        // w <= i always, so a forward byte copy is safe.
        let mut k = 0usize;
        while k < sz {
            buf[w + k] = buf[i + k];
            k += 1;
        }
        w += sz;
        i += sz;
        if i + 1 < buf.len() && buf[i] == b'\r' && buf[i + 1] == b'\n' {
            i += 2;
        } else if i < buf.len() && buf[i] == b'\n' {
            i += 1;
        } else {
            return None;
        }
    }
}

/// Fetch an HTTP URL.  The response body is written to `out[0..body_len]`.
pub fn http_get(url: &[u8], out: &mut [u8]) -> HttpOutcome {
    let mut result = HttpOutcome::empty();
    result.final_len = copy_final(&mut result.final_url, url);
    let mut current = [0u8; 512];
    let mut current_len = copy_final(&mut current, url);
    let mut redirects = 0u8;
    loop {
        let parsed = match parse_http_url(&current[..current_len]) {
            Some(p) => p,
            None => {
                result.err = E_BADURL;
                return result;
            }
        };
        let ip = match resolve_host(parsed.host()) {
            Some(ip) => ip,
            None => {
                result.err = E_RESOLVE;
                return result;
            }
        };
        let mut conn = match Conn::open(&parsed, ip) {
            Ok(c) => c,
            Err(e) => {
                result.err = if parsed.tls { E_TLS } else { E_CONNECT };
                if parsed.tls {
                    result.tls_kind = e.kind;
                    let m = e.message();
                    result.tls_len = m.len().min(result.tls_msg.len() - 1);
                    result.tls_msg[..result.tls_len].copy_from_slice(&m[..result.tls_len]);
                }
                result.status = 0;
                result.body_len = 0;
                return result;
            }
        };
        result.tls_version = conn.version;
        if parsed.tls && conn.alpn == ALPN_UNKNOWN {
            conn.shutdown();
            result.err = E_PROTOCOL;
            let m = b"server selected an unsupported ALPN protocol";
            result.tls_len = m.len();
            result.tls_msg[..m.len()].copy_from_slice(m);
            result.body_len = 0;
            return result;
        }
        // The HTTP/2 module is only linked into the HTTPS browser build;
        // the Boa JS runtime also includes this file for plain fetch and has
        // no rustls transport.
        #[cfg(ferrum_https)]
        {
        if parsed.tls && conn.alpn == ALPN_H2 {
            // HTTP/2 over exactly this TLS connection.  A framing or HPACK
            // failure is final for this URL: we never retry HTTP/1.1 after a
            // successful h2 ALPN negotiation.
            result.proto = PROTO_H2;
            let r = crate::http2::get(
                &mut conn,
                parsed.host(),
                parsed.port,
                parsed.path(),
                parsed.tls,
                out,
            );
            conn.shutdown();
            if r.err != crate::http2::E_OK {
                result.err = match r.err {
                    crate::http2::E_PROTOCOL => E_PROTOCOL,
                    crate::http2::E_TIMEOUT => E_TIMEOUT,
                    // A header block or body that exceeds the HTTP/2
                    // implementation limits is a rejected response, not a
                    // generic network error; the detail message names the
                    // exact limit.
                    crate::http2::E_TOOBIG => E_PROTOCOL,
                    crate::http2::E_TLS => E_TLS,
                    _ => E_NET,
                };
                let m = r.message();
                result.tls_len = m.len().min(result.tls_msg.len() - 1);
                result.tls_msg[..result.tls_len].copy_from_slice(&m[..result.tls_len]);
                result.body_len = 0;
                return result;
            }
            let status = r.response.status;
            result.status = status;
            let ct = r.response.content_type();
            result.ct_len = ct.len().min(result.content_type.len());
            result.content_type[..result.ct_len].copy_from_slice(&ct[..result.ct_len]);
            result.body_len = r.response.body_len;
            result.truncated = r.response.truncated;
            let loc = r.response.location();
            if status >= 300 && status < 400 && status != 304 && !loc.is_empty() {
                if redirects >= 5 {
                    result.err = E_PROTOCOL;
                    result.body_len = 0;
                    let m = b"too many HTTP redirects";
                    result.tls_len = m.len();
                    result.tls_msg[..m.len()].copy_from_slice(m);
                    return result;
                }
                let mut next = [0u8; 512];
                let mut tls = parsed.tls;
                let next_len = resolve_location(&current[..current_len], loc, &mut next, &mut tls);
                if parsed.tls && !tls {
                    result.err = E_DOWNGRADE;
                    result.body_len = 0;
                    let m = b"https-to-http redirect blocked";
                    result.tls_len = m.len();
                    result.tls_msg[..m.len()].copy_from_slice(m);
                    return result;
                }
                if next_len == 0 || next_len > next.len() {
                    result.err = E_BADURL;
                    result.body_len = 0;
                    return result;
                }
                current[..next_len].copy_from_slice(&next[..next_len]);
                current_len = next_len;
                redirects += 1;
                result.redirects = redirects;
                result.final_len = copy_final(&mut result.final_url, &current[..current_len]);
                continue;
            }
            result.final_len = copy_final(&mut result.final_url, &current[..current_len]);
            result.ok = status >= 200 && status < 400;
            if status >= 400 {
                result.ok = false;
            }
            result.err = 0;
            return result;
        }
        } // cfg(ferrum_https) HTTP/2 branch
        result.proto = PROTO_H1;
        let mut req = Buf::<768>::new();
        req.push_str("GET ");
        req.push_bytes(parsed.path());
        req.push_str(" HTTP/1.1\r\nHost: ");
        parsed.host_header(&mut req);
        req.push_str("\r\nUser-Agent: FerrumBrowser/1.0\r\nAccept: text/html,text/plain,*/*\r\nAccept-Encoding: gzip, deflate, identity\r\nConnection: close\r\n\r\n");
        if !conn.send_all(req.as_bytes()) {
            let te = conn.take_tls_error();
            conn.shutdown();
            result.err = if te.is_some() { E_TLS } else { E_SEND };
            if let Some(e) = te {
                result.tls_kind = e.kind;
                let m = e.message();
                result.tls_len = m.len().min(result.tls_msg.len() - 1);
                result.tls_msg[..result.tls_len].copy_from_slice(&m[..result.tls_len]);
            }
            return result;
        }
        let limit = out.len().min(MAX_BODY + 96 * 1024);
        let mut total = 0usize;
        let mut header_end: Option<usize> = None;
        let mut content_len: Option<usize> = None;
        let mut chunked = false;
        let mut coding: Option<crate::gzip::Coding> = None;
        let mut status: u16 = 0;
        let mut closed = false;
        let mut timeouts = 0u32;
        let mut loc = [0u8; 512];
        let mut loc_len = 0usize;
        loop {
            if total >= limit {
                result.truncated = true;
                break;
            }
            let want = (limit - total).min(4096);
            let n = conn.recv(&mut out[total..total + want]);
            if n > 0 {
                total += n as usize;
                if header_end.is_none() {
                    if let Some(he) = find(&out[..total], b"\r\n\r\n") {
                        header_end = Some(he + 4);
                    } else if let Some(he) = find(&out[..total], b"\n\n") {
                        header_end = Some(he + 2);
                    }
                    if let Some(he) = header_end {
                        let head = &out[..he];
                        // status line
                        let line_end = head.iter().position(|&b| b == b'\n').unwrap_or(head.len());
                        let line = &head[..line_end];
                        if line.len() >= 12 && eq_ci(&line[..5], b"HTTP/") {
                            let mut k = 5;
                            while k < line.len() && line[k] != b' ' {
                                k += 1;
                            }
                            if k + 3 < line.len() {
                                let s = &line[k + 1..k + 4];
                                if s.iter().all(|b| b.is_ascii_digit()) {
                                    status = ((s[0] - b'0') as u16) * 100
                                        + ((s[1] - b'0') as u16) * 10
                                        + (s[2] - b'0') as u16;
                                }
                                let rs = trim(&line[(k + 4).min(line.len())..]);
                                result.reason_len = rs.len().min(47);
                                result.reason[..result.reason_len].copy_from_slice(&rs[..result.reason_len]);
                            }
                        }
                        if status == 0 {
                            conn.shutdown();
                            result.err = E_PROTOCOL;
                            return result;
                        }
                        if let Some(cl) = header_value(head, b"content-length") {
                            content_len = parse_u32(cl);
                        }
                        if let Some(te) = header_value(head, b"transfer-encoding") {
                            chunked = find_ci(te, b"chunked").is_some();
                        }
                        if let Some(ce) = header_value(head, b"content-encoding") {
                            coding = crate::gzip::coding_from_token(ce);
                        }
                        if let Some(ct) = header_value(head, b"content-type") {
                            let ct = ct.split(|&b| b == b';').next().unwrap_or(ct);
                            let ct = trim(ct);
                            result.ct_len = ct.len().min(63);
                            result.content_type[..result.ct_len].copy_from_slice(&ct[..result.ct_len]);
                        }
                        if let Some(l) = header_value(head, b"location") {
                            loc_len = copy_final(&mut loc, l);
                        }
                    }
                }
                if let Some(he) = header_end {
                    let body_avail = total - he;
                    if status >= 300 && status < 400 && status != 304 && loc_len > 0 {
                        break;
                    }
                    if chunked {
                        if chunk_complete(&out[he..total]) {
                            break;
                        }
                    } else if let Some(cl) = content_len {
                        if body_avail >= cl {
                            break;
                        }
                    }
                }
                continue;
            }
            if n == 0 {
                closed = true;
                break;
            }
            if n == -2 {
                timeouts += 1;
                if let Some(he) = header_end {
                    let body_avail = total - he;
                    if chunked && chunk_complete(&out[he..total]) {
                        break;
                    }
                    if !chunked {
                        if let Some(cl) = content_len {
                            if body_avail >= cl {
                                break;
                            }
                        }
                    }
                    if status >= 300 && status < 400 && loc_len > 0 {
                        break;
                    }
                }
                if timeouts >= 2 {
                    result.err = E_TIMEOUT;
                    break;
                }
                continue;
            }
            // hard socket error (TLS failures carry a reason)
            let te = conn.take_tls_error();
            if let Some(e) = te {
                result.err = E_TLS;
                result.tls_kind = e.kind;
                let m = e.message();
                result.tls_len = m.len().min(result.tls_msg.len() - 1);
                result.tls_msg[..result.tls_len].copy_from_slice(&m[..result.tls_len]);
            } else {
                result.err = E_NET;
            }
            break;
        }
        conn.shutdown();

        if result.err != E_PROTOCOL || result.status == 0 {
            // result.err was set by the timeout/error paths above
        }
        let he = header_end.unwrap_or(total);
        result.status = status;
        // Redirect handling.
        if status >= 300 && status < 400 && status != 304 && loc_len > 0 {
            if redirects >= 5 {
                result.err = E_PROTOCOL;
                result.body_len = 0;
                return result;
            }
            let mut next = [0u8; 512];
            let mut tls = parsed.tls;
            let next_len = resolve_location(&current[..current_len], &loc[..loc_len], &mut next, &mut tls);
            if parsed.tls && !tls {
                // A secure page may not silently downgrade to plaintext.
                result.err = E_DOWNGRADE;
                result.body_len = 0;
                let m = b"https-to-http redirect blocked";
                result.tls_len = m.len();
                result.tls_msg[..m.len()].copy_from_slice(m);
                return result;
            }
            if next_len == 0 || next_len > next.len() {
                result.err = E_BADURL;
                return result;
            }
            current[..next_len].copy_from_slice(&next[..next_len]);
            current_len = next_len;
            redirects += 1;
            result.redirects = redirects;
            result.final_len = copy_final(&mut result.final_url, &current[..current_len]);
            if redirects == 0 {
                return result;
            }
            continue;
        }

        // Failure with no headers at all.
        if status == 0 {
            if result.err == E_PROTOCOL {
                result.err = if total == 0 { E_NET } else { E_PROTOCOL };
            }
            result.body_len = 0;
            return result;
        }
        result.final_len = copy_final(&mut result.final_url, &current[..current_len]);

        let mut body_len = 0usize;
        if he <= total {
            if chunked {
                match dechunk(&mut out[he..total]) {
                    Some(n) => body_len = n.min(MAX_BODY),
                    None => {
                        result.err = E_PROTOCOL;
                        result.body_len = 0;
                        return result;
                    }
                }
            } else if let Some(cl) = content_len {
                let avail = total - he;
                body_len = avail.min(cl);
                if avail < cl {
                    result.truncated = true;
                }
            } else {
                body_len = total - he;
            }
        }
        if body_len > MAX_BODY {
            body_len = MAX_BODY;
            result.truncated = true;
        }
        if body_len > 0 && he != 0 {
            out.copy_within(he..he + body_len, 0);
        }
        // A compressed body is expanded into the decoder's own scratch arena
        // and its plaintext then replaces the response bytes.  This happens
        // after de-chunking and before the caller reads `out[0..body_len]`, so
        // every consumer (HTML, CSS, JS, PNG) sees plaintext.  A decode
        // failure is reported rather than rendering binary as a page.
        if body_len > 0 {
            if let Some(coding) = coding {
                match crate::gzip::decode_body(coding, &out[..body_len]) {
                    Ok(plain) => {
                        let n = plain.len().min(out.len()).min(MAX_BODY);
                        out[..n].copy_from_slice(&plain[..n]);
                        if n < plain.len() {
                            result.truncated = true;
                        }
                        body_len = n;
                    }
                    Err(_) => {
                        result.err = E_PROTOCOL;
                        result.body_len = 0;
                        result.truncated = false;
                        return result;
                    }
                }
            }
        }
        result.body_len = body_len;
        if closed && body_len == 0 && status >= 200 && status < 300 {
            result.ok = true;
        } else if result.err == E_TIMEOUT && body_len == 0 {
            // keep the error
        } else {
            result.ok = status >= 200 && status < 400;
            result.err = 0;
        }
        if status >= 400 {
            result.ok = false;
            result.err = 0; // valid HTTP error page; caller shows status
        }
        return result;
    }
}

/// Quick probe used by the status bar.  Kept best-effort: the syscall may not
/// exist in older kernels, so failure is never fatal.
pub fn net_available() -> bool {
    let mut buf = [0u8; 64];
    let r = unsafe { crate::syscall2(38, buf.as_mut_ptr() as usize, buf.len()) };
    if r < 0 {
        return false;
    }
    // The netinfo layout starts with a present flag in every draft revision.
    buf[0] != 0 || buf[1] != 0 || buf[2] != 0 || buf[3] != 0
}
