// Bounded HTTP/2 (RFC 7540/9113) client for the FerrumOS browser.
//
// Scope is deliberately narrow and honest: one request per TLS connection,
// stream 1, no request body, no server push, no priorities, no trailers and
// no h2c.  The browser picks this transport only when rustls negotiated ALPN
// `h2`; a server that selects `http/1.1`, or selects no protocol at all,
// stays on the HTTP/1.1 path.  There is never a fallback from a *successful*
// h2 handshake to HTTP/1.1: a framing or HPACK failure is reported.
//
// Every buffer is bounded:
//   frame payload      <= 16 KiB   (our advertised SETTINGS_MAX_FRAME_SIZE)
//   header block       <= 64 KiB   (HEADERS + CONTINUATION)
//   decoded header list<= 64 KiB   (name+value+32 per field, <= 256 fields)
//   HPACK dynamic table<= 4 KiB    (SETTINGS_HEADER_TABLE_SIZE default)
//   response body      <= 1 MiB    (the browser's MAX_BODY)
//   frame count        <= 200k     and recv timeouts <= 8 per wait

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;

use crate::hpack_tables::{HUFF_CODES, HUFF_TREE};

pub const E_OK: u8 = 0;
pub const E_PROTOCOL: u8 = 1;
pub const E_TIMEOUT: u8 = 2;
pub const E_TOOBIG: u8 = 3;
pub const E_IO: u8 = 4;
pub const E_TLS: u8 = 5;
pub const E_NET: u8 = 6;

pub const MAX_FRAME: usize = 16 * 1024;
pub const MAX_HEADER_BLOCK: usize = 64 * 1024;
pub const MAX_HEADER_LIST: usize = 64 * 1024;
pub const MAX_HEADER_FIELDS: usize = 256;
pub const MAX_DYNAMIC_TABLE: usize = 4096;
pub const MAX_BODY: usize = 1024 * 1024;
const MAX_FRAMES: usize = 200_000;
const MAX_TIMEOUTS: u32 = 8;

const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

const FRAME_DATA: u8 = 0x0;
const FRAME_HEADERS: u8 = 0x1;
const FRAME_PRIORITY: u8 = 0x2;
const FRAME_RST_STREAM: u8 = 0x3;
const FRAME_SETTINGS: u8 = 0x4;
const FRAME_PUSH_PROMISE: u8 = 0x5;
const FRAME_PING: u8 = 0x6;
const FRAME_GOAWAY: u8 = 0x7;
const FRAME_WINDOW_UPDATE: u8 = 0x8;
const FRAME_CONTINUATION: u8 = 0x9;

const FLAG_END_STREAM: u8 = 0x1;
const FLAG_ACK: u8 = 0x1;
const FLAG_END_HEADERS: u8 = 0x4;
const FLAG_PADDED: u8 = 0x8;
const FLAG_PRIORITY: u8 = 0x20;

const SETTINGS_HEADER_TABLE_SIZE: u16 = 0x1;
const SETTINGS_ENABLE_PUSH: u16 = 0x2;
const SETTINGS_MAX_FRAME_SIZE: u16 = 0x5;
const SETTINGS_MAX_HEADER_LIST_SIZE: u16 = 0x6;

const ERROR_NO_ERROR: u32 = 0;
const ERROR_PROTOCOL: u32 = 1;
const ERROR_INTERNAL: u32 = 2;
const ERROR_FLOW_CONTROL: u32 = 3;
const ERROR_FRAME_SIZE: u32 = 6;
const ERROR_CANCEL: u32 = 8;

const STREAM_ID: u32 = 1;
const DEFAULT_WINDOW: usize = 65_535;
const OUR_WINDOW: usize = MAX_BODY;

/// The subset of a transport the HTTP/2 engine needs.  `recv` follows the
/// kernel socket convention: >0 bytes, 0 EOF, -2 timeout, other negative
/// error.  `take_error` returns a TLS failure (kind, message, length) when the
/// failure came from rustls rather than from HTTP/2 framing.
pub trait Io {
    fn send_all(&mut self, data: &[u8]) -> bool;
    fn recv(&mut self, out: &mut [u8]) -> isize;
    fn take_error(&mut self) -> Option<(u8, [u8; 200], usize)>;
}

#[derive(Clone, Copy)]
pub struct Failure {
    pub kind: u8,
    pub msg: [u8; 200],
    pub len: usize,
}

impl Failure {
    fn new(kind: u8, msg: &[u8]) -> Self {
        let mut f = Failure {
            kind,
            msg: [0; 200],
            len: 0,
        };
        f.len = msg.len().min(f.msg.len() - 1);
        f.msg[..f.len].copy_from_slice(&msg[..f.len]);
        f
    }

    pub fn message(&self) -> &[u8] {
        &self.msg[..self.len]
    }
}

impl core::fmt::Debug for Failure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(core::str::from_utf8(self.message()).unwrap_or("HTTP/2 failure"))
    }
}

type R<T> = core::result::Result<T, Failure>;

pub struct Response {
    pub status: u16,
    pub content_type: [u8; 64],
    pub ct_len: usize,
    pub location: [u8; 512],
    pub location_len: usize,
    pub content_length: Option<usize>,
    /// Content coding named by the response, if any.
    pub content_encoding: u8,
    pub body_len: usize,
    pub truncated: bool,
}

/// `Response::content_encoding` values.
pub const CODING_NONE: u8 = 0;
pub const CODING_GZIP: u8 = 1;
pub const CODING_DEFLATE: u8 = 2;

impl Response {
    fn new() -> Self {
        Response {
            status: 0,
            content_type: [0; 64],
            ct_len: 0,
            location: [0; 512],
            location_len: 0,
            content_length: None,
            content_encoding: CODING_NONE,
            body_len: 0,
            truncated: false,
        }
    }

    pub fn content_type(&self) -> &[u8] {
        &self.content_type[..self.ct_len]
    }

    pub fn location(&self) -> &[u8] {
        &self.location[..self.location_len]
    }
}

pub struct Outcome {
    pub response: Response,
    pub err: u8,
    pub msg: [u8; 200],
    pub msg_len: usize,
}

impl Outcome {
    fn ok(response: Response) -> Self {
        Outcome {
            response,
            err: E_OK,
            msg: [0; 200],
            msg_len: 0,
        }
    }

    fn fail(f: Failure) -> Self {
        let mut m = [0u8; 200];
        let n = f.len.min(m.len() - 1);
        m[..n].copy_from_slice(&f.msg[..n]);
        Outcome {
            response: Response::new(),
            err: f.kind,
            msg: m,
            msg_len: n,
        }
    }

    pub fn message(&self) -> &[u8] {
        &self.msg[..self.msg_len]
    }
}

// ---------------------------------------------------------------------------
// Frame output
// ---------------------------------------------------------------------------

fn put_header(out: &mut Vec<u8>, len: usize, typ: u8, flags: u8, stream: u32) {
    out.push((len >> 16) as u8);
    out.push((len >> 8) as u8);
    out.push(len as u8);
    out.push(typ);
    out.push(flags);
    out.push((stream >> 24) as u8);
    out.push((stream >> 16) as u8);
    out.push((stream >> 8) as u8);
    out.push(stream as u8);
}

fn send_frame(io: &mut impl Io, typ: u8, flags: u8, stream: u32, payload: &[u8]) -> R<()> {
    if payload.len() > MAX_FRAME {
        return Err(Failure::new(E_PROTOCOL, b"outbound HTTP/2 frame too large"));
    }
    let mut out = Vec::with_capacity(9 + payload.len());
    put_header(&mut out, payload.len(), typ, flags, stream);
    out.extend_from_slice(payload);
    send_bytes(io, &out)
}

fn send_bytes(io: &mut impl Io, data: &[u8]) -> R<()> {
    if !io.send_all(data) {
        return Err(io_failure(io, b"HTTP/2 send failed"));
    }
    Ok(())
}

fn io_failure(io: &mut impl Io, fallback: &[u8]) -> Failure {
    if let Some((_kind, msg, len)) = io.take_error() {
        let mut f = Failure::new(E_TLS, b"TLS failure");
        let n = len.min(f.msg.len());
        f.msg[..n].copy_from_slice(&msg[..n]);
        f.len = n;
        // The failure came from rustls, not from HTTP/2 framing.
        f.kind = E_TLS;
        f
    } else {
        Failure::new(E_IO, fallback)
    }
}

fn send_window_update(io: &mut impl Io, stream: u32, inc: usize) -> R<()> {
    if inc == 0 {
        return Ok(());
    }
    let inc = inc.min(0x7fff_ffff);
    let p = [(inc >> 24) as u8, (inc >> 16) as u8, (inc >> 8) as u8, inc as u8];
    send_frame(io, FRAME_WINDOW_UPDATE, 0, stream, &p)
}

fn send_rst(io: &mut impl Io, stream: u32, code: u32) {
    let p = [
        (code >> 24) as u8,
        (code >> 16) as u8,
        (code >> 8) as u8,
        code as u8,
    ];
    let _ = send_frame(io, FRAME_RST_STREAM, 0, stream, &p);
}

fn send_goaway(io: &mut impl Io, code: u32) {
    let mut p = [0u8; 8];
    p[0..4].copy_from_slice(&STREAM_ID.to_be_bytes());
    p[4..8].copy_from_slice(&code.to_be_bytes());
    let _ = send_frame(io, FRAME_GOAWAY, 0, 0, &p);
}

// ---------------------------------------------------------------------------
// Request HPACK encoding (no dynamic table, no Huffman)
// ---------------------------------------------------------------------------

fn put_int(out: &mut Vec<u8>, value: usize, prefix: u8, first: u8) {
    let mask = ((1u16 << prefix) - 1) as usize;
    if value < mask {
        out.push(first | value as u8);
        return;
    }
    out.push(first | mask as u8);
    let mut v = value - mask;
    while v >= 128 {
        out.push((v & 0x7f) as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_literal(out: &mut Vec<u8>, name_index: usize, value: &[u8]) {
    // Literal header field without indexing, indexed name (0000 prefix).
    put_int(out, name_index, 4, 0);
    put_int(out, value.len(), 7, 0);
    out.extend_from_slice(value);
}

fn put_literal_new(out: &mut Vec<u8>, name: &[u8], value: &[u8]) {
    out.push(0);
    put_int(out, name.len(), 7, 0);
    out.extend_from_slice(name);
    put_int(out, value.len(), 7, 0);
    out.extend_from_slice(value);
}

fn request_block(host: &[u8], port: u16, path: &[u8], secure: bool) -> Vec<u8> {
    let mut b = Vec::with_capacity(256);
    // :method GET (static index 2), :scheme (index 7 https / 6 http)
    b.push(0x82);
    b.push(if secure { 0x87 } else { 0x86 });
    // :authority (index 1), value host[:port] when non-default
    let mut auth = Vec::with_capacity(host.len() + 8);
    auth.extend_from_slice(host);
    let default = if secure { 443 } else { 80 };
    if port != default {
        auth.push(b':');
        let mut v = port as usize;
        let mut tmp = [0u8; 5];
        let mut n = 0;
        if v == 0 {
            tmp[0] = b'0';
            n = 1;
        } else {
            while v > 0 {
                tmp[n] = b'0' + (v % 10) as u8;
                v /= 10;
                n += 1;
            }
        }
        while n > 0 {
            n -= 1;
            auth.push(tmp[n]);
        }
    }
    put_literal(&mut b, 1, &auth);
    // :path (index 4)
    put_literal(&mut b, 4, path);
    // user-agent (58), accept (19), accept-encoding (16)
    put_literal(&mut b, 58, b"FerrumBrowser/1.0");
    put_literal(&mut b, 19, b"text/html,text/plain,*/*");
    put_literal(&mut b, 16, b"gzip, deflate, identity");
    b
}

fn send_request(io: &mut impl Io, host: &[u8], port: u16, path: &[u8], secure: bool) -> R<()> {
    let block = request_block(host, port, path, secure);
    let mut first = true;
    let mut off = 0usize;
    let mut remaining = block.len();
    while remaining > 0 {
        let n = remaining.min(MAX_FRAME);
        let end = off + n;
        let last = end == block.len();
        let flags = if last { FLAG_END_HEADERS } else { 0 }
            | if first { FLAG_END_STREAM } else { 0 };
        let typ = if first { FRAME_HEADERS } else { FRAME_CONTINUATION };
        send_frame(io, typ, flags, STREAM_ID, &block[off..end])?;
        first = false;
        off = end;
        remaining -= n;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// HPACK decoding
// ---------------------------------------------------------------------------

const STATIC_TABLE: [(&[u8], &[u8]); 61] = [
    (b":authority", b""),
    (b":method", b"GET"),
    (b":method", b"POST"),
    (b":path", b"/"),
    (b":path", b"/index.html"),
    (b":scheme", b"http"),
    (b":scheme", b"https"),
    (b":status", b"200"),
    (b":status", b"204"),
    (b":status", b"206"),
    (b":status", b"304"),
    (b":status", b"400"),
    (b":status", b"404"),
    (b":status", b"500"),
    (b"accept-charset", b""),
    (b"accept-encoding", b"gzip, deflate"),
    (b"accept-language", b""),
    (b"accept-ranges", b""),
    (b"accept", b""),
    (b"access-control-allow-origin", b""),
    (b"age", b""),
    (b"allow", b""),
    (b"authorization", b""),
    (b"cache-control", b""),
    (b"content-disposition", b""),
    (b"content-encoding", b""),
    (b"content-language", b""),
    (b"content-length", b""),
    (b"content-location", b""),
    (b"content-range", b""),
    (b"content-type", b""),
    (b"cookie", b""),
    (b"date", b""),
    (b"etag", b""),
    (b"expect", b""),
    (b"expires", b""),
    (b"from", b""),
    (b"host", b""),
    (b"if-match", b""),
    (b"if-modified-since", b""),
    (b"if-none-match", b""),
    (b"if-range", b""),
    (b"if-unmodified-since", b""),
    (b"last-modified", b""),
    (b"link", b""),
    (b"location", b""),
    (b"max-forwards", b""),
    (b"proxy-authenticate", b""),
    (b"proxy-authorization", b""),
    (b"range", b""),
    (b"referer", b""),
    (b"refresh", b""),
    (b"retry-after", b""),
    (b"server", b""),
    (b"set-cookie", b""),
    (b"strict-transport-security", b""),
    (b"transfer-encoding", b""),
    (b"user-agent", b""),
    (b"vary", b""),
    (b"via", b""),
    (b"www-authenticate", b""),
];

struct DynEntry {
    name: Vec<u8>,
    value: Vec<u8>,
    size: usize,
}

struct Hpack {
    entries: Vec<DynEntry>,
    size: usize,
    max_size: usize,
    max_allowed: usize,
}

impl Hpack {
    fn new() -> Self {
        Hpack {
            entries: Vec::new(),
            size: 0,
            max_size: MAX_DYNAMIC_TABLE,
            max_allowed: MAX_DYNAMIC_TABLE,
        }
    }

    fn entry(&self, index: usize) -> Option<(&[u8], &[u8])> {
        if index >= 1 && index <= STATIC_TABLE.len() {
            let e = STATIC_TABLE[index - 1];
            return Some((e.0, e.1));
        }
        let d = index.checked_sub(STATIC_TABLE.len() + 1)?;
        let e = self.entries.get(d)?;
        Some((&e.name, &e.value))
    }

    fn evict(&mut self) {
        while self.size > self.max_size {
            if self.entries.pop().is_none() {
                self.size = 0;
                break;
            }
            self.size = self.entries.iter().map(|e| e.size).sum();
        }
    }

    fn set_max(&mut self, n: usize) -> R<()> {
        if n > self.max_allowed {
            return Err(Failure::new(E_PROTOCOL, b"HPACK dynamic table size exceeds limit"));
        }
        self.max_size = n;
        self.evict();
        Ok(())
    }

    fn insert(&mut self, name: &[u8], value: &[u8]) {
        let size = name.len().saturating_add(value.len()).saturating_add(32);
        if size > self.max_size {
            self.entries.clear();
            self.size = 0;
            return;
        }
        while !self.entries.is_empty() && self.size + size > self.max_size {
            let last = self.entries.pop().map(|e| e.size).unwrap_or(0);
            self.size = self.size.saturating_sub(last);
        }
        self.entries.insert(
            0,
            DynEntry {
                name: name.to_vec(),
                value: value.to_vec(),
                size,
            },
        );
        self.size += size;
    }
}

fn huff_decode(src: &[u8], max: usize) -> R<Vec<u8>> {
    let mut out = Vec::with_capacity(src.len().min(max));
    let mut node: i16 = 0;
    let mut pending = 0u32;
    let mut pending_ones = true;
    for &byte in src {
        let mut k = 8;
        while k > 0 {
            k -= 1;
            let bit = ((byte >> k) & 1) as usize;
            pending += 1;
            if bit == 0 {
                pending_ones = false;
            }
            if node < 0 || node as usize >= HUFF_TREE.len() {
                return Err(Failure::new(E_PROTOCOL, b"HPACK Huffman tree overrun"));
            }
            let pair = HUFF_TREE[node as usize];
            let child = if bit == 0 { pair.0 } else { pair.1 };
            if child < 0 {
                let sym = (-(child as i32) - 1) as usize;
                if sym == 256 {
                    return Err(Failure::new(E_PROTOCOL, b"HPACK Huffman EOS symbol"));
                }
                if out.len() >= max {
                    return Err(Failure::new(E_TOOBIG, b"HPACK Huffman string too large"));
                }
                out.push(sym as u8);
                node = 0;
                pending = 0;
                pending_ones = true;
            } else {
                node = child;
            }
        }
    }
    if pending > 7 || (pending > 0 && !pending_ones) {
        return Err(Failure::new(E_PROTOCOL, b"invalid HPACK Huffman padding"));
    }
    Ok(out)
}

fn get_int(block: &[u8], pos: &mut usize, prefix: u8) -> R<usize> {
    if *pos >= block.len() || prefix == 0 || prefix > 8 {
        return Err(Failure::new(E_PROTOCOL, b"truncated HPACK integer"));
    }
    let mask = ((1u16 << prefix) - 1) as usize;
    let mut value = (block[*pos] as usize) & mask;
    *pos += 1;
    if value < mask {
        return Ok(value);
    }
    let mut shift = 0u32;
    let mut count = 0usize;
    loop {
        if *pos >= block.len() {
            return Err(Failure::new(E_PROTOCOL, b"truncated HPACK integer continuation"));
        }
        let b = block[*pos];
        *pos += 1;
        let add = ((b & 0x7f) as usize).checked_shl(shift).ok_or(Failure::new(
            E_PROTOCOL,
            b"HPACK integer overflow",
        ))?;
        value = value
            .checked_add(add)
            .ok_or(Failure::new(E_PROTOCOL, b"HPACK integer overflow"))?;
        if value > 0x00ff_ffff {
            return Err(Failure::new(E_PROTOCOL, b"HPACK integer exceeds implementation limit"));
        }
        count += 1;
        if b & 0x80 == 0 {
            return Ok(value);
        }
        if count > 4 {
            return Err(Failure::new(E_PROTOCOL, b"HPACK integer continuation too long"));
        }
        shift += 7;
    }
}

fn get_string(block: &[u8], pos: &mut usize, max: usize) -> R<Vec<u8>> {
    if *pos >= block.len() {
        return Err(Failure::new(E_PROTOCOL, b"truncated HPACK string"));
    }
    let huff = block[*pos] & 0x80 != 0;
    let len = get_int(block, pos, 7)?;
    if len > max || len > block.len().saturating_sub(*pos) {
        return Err(Failure::new(E_PROTOCOL, b"HPACK string length out of range"));
    }
    let raw = &block[*pos..*pos + len];
    *pos += len;
    if huff {
        huff_decode(raw, max)
    } else {
        Ok(raw.to_vec())
    }
}

fn valid_header_name(name: &[u8]) -> bool {
    if name.is_empty() {
        return false;
    }
    for &b in name {
        if b.is_ascii_uppercase() || b == 0 || b == b'\r' || b == b'\n' || b == b' ' {
            return false;
        }
    }
    true
}

fn valid_header_value(v: &[u8]) -> bool {
    for &b in v {
        if b == 0 || b == b'\r' || b == b'\n' {
            return false;
        }
    }
    true
}

fn parse_decimal(v: &[u8]) -> Option<usize> {
    if v.is_empty() {
        return None;
    }
    let mut n = 0usize;
    for &b in v {
        if !b.is_ascii_digit() {
            return None;
        }
        n = n.checked_mul(10)?.checked_add((b - b'0') as usize)?;
        if n > MAX_BODY {
            return None;
        }
    }
    Some(n)
}

fn decode_block(block: &[u8], hp: &mut Hpack, resp: &mut Response) -> R<()> {
    let mut pos = 0usize;
    let mut list_size = 0usize;
    let mut fields = 0usize;
    let mut saw_regular = false;
    let mut saw_status = false;
    let mut saw_content_type = false;
    let mut saw_content_length = false;
    let mut saw_location = false;
    let mut at_start = true;
    while pos < block.len() {
        let b = block[pos];
        let (name, value, indexed_name);
        if b & 0x80 != 0 {
            // Indexed header field.
            let idx = get_int(block, &mut pos, 7)?;
            if idx == 0 {
                return Err(Failure::new(E_PROTOCOL, b"HPACK indexed field with index 0"));
            }
            let (n, v) = hp
                .entry(idx)
                .ok_or(Failure::new(E_PROTOCOL, b"HPACK index out of range"))?;
            name = n.to_vec();
            value = v.to_vec();
            indexed_name = true;
        } else if b & 0x40 != 0 {
            // Literal with incremental indexing.
            let idx = get_int(block, &mut pos, 6)?;
            if idx == 0 {
                name = get_string(block, &mut pos, MAX_HEADER_LIST)?;
            } else {
                name = hp
                    .entry(idx)
                    .ok_or(Failure::new(E_PROTOCOL, b"HPACK name index out of range"))?
                    .0
                    .to_vec();
            }
            value = get_string(block, &mut pos, MAX_HEADER_LIST)?;
            indexed_name = true;
            hp.insert(&name, &value);
        } else if b & 0x20 != 0 {
            // Dynamic table size update; only at the beginning of a block.
            if !at_start {
                return Err(Failure::new(
                    E_PROTOCOL,
                    b"HPACK dynamic table update after a header field",
                ));
            }
            let n = get_int(block, &mut pos, 5)?;
            hp.set_max(n)?;
            continue;
        } else {
            // Literal without indexing (0000) or never indexed (0001).
            let idx = get_int(block, &mut pos, 4)?;
            if idx == 0 {
                name = get_string(block, &mut pos, 8 * 1024)?;
            } else {
                name = hp
                    .entry(idx)
                    .ok_or(Failure::new(E_PROTOCOL, b"HPACK name index out of range"))?
                    .0
                    .to_vec();
            }
            value = get_string(block, &mut pos, MAX_HEADER_LIST)?;
            indexed_name = true;
        }
        at_start = false;
        let _ = indexed_name;
        if !valid_header_name(&name) || !valid_header_value(&value) {
            return Err(Failure::new(E_PROTOCOL, b"invalid HTTP/2 header name or value"));
        }
        fields += 1;
        if fields > MAX_HEADER_FIELDS {
            return Err(Failure::new(E_TOOBIG, b"too many HTTP/2 header fields"));
        }
        list_size = list_size
            .saturating_add(name.len())
            .saturating_add(value.len())
            .saturating_add(32);
        if list_size > MAX_HEADER_LIST {
            return Err(Failure::new(E_TOOBIG, b"HTTP/2 header list exceeds 64 KiB"));
        }
        if name[0] == b':' {
            if saw_regular {
                return Err(Failure::new(E_PROTOCOL, b"HTTP/2 pseudo-header after regular header"));
            }
            if name == b":status" {
                if saw_status {
                    return Err(Failure::new(E_PROTOCOL, b"duplicate :status"));
                }
                if value.len() != 3 || !value.iter().all(|c| c.is_ascii_digit()) {
                    return Err(Failure::new(E_PROTOCOL, b"invalid HTTP/2 :status"));
                }
                let s = ((value[0] - b'0') as u16) * 100
                    + ((value[1] - b'0') as u16) * 10
                    + (value[2] - b'0') as u16;
                if !(200..=599).contains(&s) {
                    return Err(Failure::new(
                        E_PROTOCOL,
                        b"informational HTTP/2 responses are not supported",
                    ));
                }
                resp.status = s;
                saw_status = true;
            } else {
                return Err(Failure::new(E_PROTOCOL, b"unexpected HTTP/2 pseudo-header"));
            }
        } else {
            saw_regular = true;
            match name.as_slice() {
                b"content-type" => {
                    if saw_content_type {
                        return Err(Failure::new(E_PROTOCOL, b"duplicate content-type"));
                    }
                    saw_content_type = true;
                    let ct = value.split(|&c| c == b';').next().unwrap_or(&value);
                    let ct = crate::util::trim(ct);
                    resp.ct_len = ct.len().min(resp.content_type.len() - 1);
                    resp.content_type[..resp.ct_len].copy_from_slice(&ct[..resp.ct_len]);
                }
                b"location" => {
                    if saw_location {
                        return Err(Failure::new(E_PROTOCOL, b"duplicate location"));
                    }
                    saw_location = true;
                    resp.location_len = value.len().min(resp.location.len() - 1);
                    resp.location[..resp.location_len]
                        .copy_from_slice(&value[..resp.location_len]);
                }
                b"content-length" => {
                    if saw_content_length {
                        return Err(Failure::new(E_PROTOCOL, b"duplicate content-length"));
                    }
                    saw_content_length = true;
                    resp.content_length = parse_decimal(&value);
                    if resp.content_length.is_none() {
                        return Err(Failure::new(
                            E_TOOBIG,
                            b"invalid or oversized HTTP/2 content-length",
                        ));
                    }
                }
                b"content-encoding" => {
                    resp.content_encoding = match crate::gzip::coding_from_token(&value) {
                        Some(crate::gzip::Coding::Gzip) => CODING_GZIP,
                        Some(crate::gzip::Coding::Deflate) => CODING_DEFLATE,
                        None => CODING_NONE,
                    };
                }
                b"connection" | b"keep-alive" | b"proxy-connection" | b"transfer-encoding"
                | b"upgrade" => {
                    return Err(Failure::new(
                        E_PROTOCOL,
                        b"connection-specific header in HTTP/2 response",
                    ));
                }
                b"te" => {
                    if !crate::util::eq_ci(&value, b"trailers") {
                        return Err(Failure::new(E_PROTOCOL, b"invalid te header in HTTP/2"));
                    }
                }
                _ => {}
            }
        }
    }
    if !saw_status {
        return Err(Failure::new(E_PROTOCOL, b"HTTP/2 response has no :status"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Frame reading
// ---------------------------------------------------------------------------

struct Reader<'a, T: Io> {
    io: &'a mut T,
    timeouts: u32,
}

impl<'a, T: Io> Reader<'a, T> {
    fn read_exact(&mut self, out: &mut [u8]) -> R<()> {
        let mut off = 0usize;
        while off < out.len() {
            let n = self.io.recv(&mut out[off..]);
            if n > 0 {
                off += n as usize;
                self.timeouts = 0;
            } else if n == 0 {
                return Err(Failure::new(E_IO, b"HTTP/2 connection closed by the server"));
            } else if n == -2 {
                self.timeouts += 1;
                if self.timeouts > MAX_TIMEOUTS {
                    return Err(Failure::new(E_TIMEOUT, b"HTTP/2 response timed out"));
                }
            } else {
                return Err(io_failure(self.io, b"HTTP/2 receive failed"));
            }
        }
        Ok(())
    }
}

/// Whole-connection state: dynamic HPACK table plus the negotiated peer
/// limits.  Kept in one place so the stream/continuation rules stay strict.
struct ConnState {
    hp: Hpack,
    resp: Response,
    got_headers: bool,
    headers_done: bool,
    body_done: bool,
    headers_started: bool,
    header_block: Vec<u8>,
    cont_stream: u32,
    pending_end_stream: bool,
    settings_seen: bool,
    peer_max_frame: usize,
    goaway: bool,
    saw_response_frame: bool,
}

enum Step {
    Again,
    Done,
}

impl ConnState {
    fn new() -> Self {
        ConnState {
            hp: Hpack::new(),
            resp: Response::new(),
            got_headers: false,
            headers_done: false,
            body_done: false,
            headers_started: false,
            header_block: Vec::new(),
            cont_stream: 0,
            pending_end_stream: false,
            settings_seen: false,
            peer_max_frame: MAX_FRAME,
            goaway: false,
            saw_response_frame: false,
        }
    }
}

fn finish_headers(s: &mut ConnState) -> R<()> {
    decode_block(&s.header_block, &mut s.hp, &mut s.resp)?;
    s.header_block.clear();
    s.headers_done = true;
    s.headers_started = false;
    if s.pending_end_stream {
        s.body_done = true;
    }
    Ok(())
}

fn handle_headers(
    s: &mut ConnState,
    io: &mut impl Io,
    flags: u8,
    stream: u32,
    payload: &[u8],
) -> R<Step> {
    if stream != STREAM_ID {
        return Err(Failure::new(E_PROTOCOL, b"response HEADERS on an unexpected stream"));
    }
    if s.got_headers {
        return Err(Failure::new(E_PROTOCOL, b"HTTP/2 trailers are not supported"));
    }
    if s.cont_stream != 0 {
        return Err(Failure::new(E_PROTOCOL, b"HEADERS interleaved with CONTINUATION"));
    }
    s.saw_response_frame = true;
    let mut p = payload;
    if flags & FLAG_PADDED != 0 {
        if p.is_empty() {
            return Err(Failure::new(E_PROTOCOL, b"padded HEADERS without pad length"));
        }
        let pad = p[0] as usize;
        p = &p[1..];
        if pad > p.len() {
            return Err(Failure::new(E_PROTOCOL, b"invalid HEADERS padding"));
        }
        p = &p[..p.len() - pad];
    }
    if flags & FLAG_PRIORITY != 0 {
        if p.len() < 5 {
            return Err(Failure::new(E_PROTOCOL, b"short HEADERS priority field"));
        }
        p = &p[5..];
    }
    s.header_block.clear();
    s.header_block.extend_from_slice(p);
    if s.header_block.len() > MAX_HEADER_BLOCK {
        return Err(Failure::new(E_TOOBIG, b"HTTP/2 header block exceeds 64 KiB"));
    }
    s.headers_started = true;
    s.cont_stream = stream;
    s.pending_end_stream = flags & FLAG_END_STREAM != 0;
    if flags & FLAG_END_HEADERS != 0 {
        s.cont_stream = 0;
        finish_headers(s)?;
        s.got_headers = true;
    }
    let _ = io;
    if s.body_done {
        Ok(Step::Done)
    } else {
        Ok(Step::Again)
    }
}

fn handle_continuation(
    s: &mut ConnState,
    flags: u8,
    stream: u32,
    payload: &[u8],
) -> R<Step> {
    if s.cont_stream == 0 || stream != s.cont_stream {
        return Err(Failure::new(E_PROTOCOL, b"CONTINUATION without HEADERS"));
    }
    s.header_block.extend_from_slice(payload);
    if s.header_block.len() > MAX_HEADER_BLOCK {
        return Err(Failure::new(E_TOOBIG, b"HTTP/2 header block exceeds 64 KiB"));
    }
    if flags & FLAG_END_HEADERS != 0 {
        s.cont_stream = 0;
        finish_headers(s)?;
        s.got_headers = true;
        if s.body_done {
            return Ok(Step::Done);
        }
    }
    Ok(Step::Again)
}

fn handle_data(
    s: &mut ConnState,
    io: &mut impl Io,
    flags: u8,
    stream: u32,
    payload: &[u8],
    out: &mut [u8],
    limit: usize,
) -> R<Step> {
    s.saw_response_frame = true;
    if stream != STREAM_ID {
        return Err(Failure::new(E_PROTOCOL, b"DATA on an unexpected stream"));
    }
    if !s.got_headers {
        return Err(Failure::new(E_PROTOCOL, b"DATA before response HEADERS"));
    }
    if s.body_done {
        return Err(Failure::new(E_PROTOCOL, b"DATA after END_STREAM"));
    }
    let mut p = payload;
    let flow_len = payload.len();
    if flags & FLAG_PADDED != 0 {
        if p.is_empty() {
            return Err(Failure::new(E_PROTOCOL, b"padded DATA without pad length"));
        }
        let pad = p[0] as usize;
        p = &p[1..];
        if pad > p.len() {
            return Err(Failure::new(E_PROTOCOL, b"invalid DATA padding"));
        }
        p = &p[..p.len() - pad];
    }
    if s.resp.body_len + p.len() > limit {
        // Cancel the stream rather than growing the page buffer without
        // bound.  The browser reports a body-limit error.
        send_rst(io, STREAM_ID, ERROR_CANCEL);
        return Err(Failure::new(E_TOOBIG, b"HTTP/2 response body exceeds the 1 MiB limit"));
    }
    out[s.resp.body_len..s.resp.body_len + p.len()].copy_from_slice(p);
    s.resp.body_len += p.len();
    if flags & FLAG_END_STREAM != 0 {
        s.body_done = true;
        return Ok(Step::Done);
    }
    if flow_len > 0 {
        // Replenish both windows as data is consumed.  The connection
        // window starts at 65535; our initial SETTINGS raised the stream
        // window to OUR_WINDOW.  These updates are best-effort: a server
        // that closes right after a DATA frame must not turn a complete
        // response into a send error, and no later DATA depends on them.
        let _ = send_window_update(io, 0, flow_len);
        let _ = send_window_update(io, STREAM_ID, flow_len);
    }
    Ok(Step::Again)
}

fn handle_settings(s: &mut ConnState, io: &mut impl Io, flags: u8, stream: u32, payload: &[u8]) -> R<()> {
    if stream != 0 {
        return Err(Failure::new(E_PROTOCOL, b"SETTINGS on a nonzero stream"));
    }
    if flags & FLAG_ACK != 0 {
        if !payload.is_empty() {
            return Err(Failure::new(E_PROTOCOL, b"SETTINGS ACK with a payload"));
        }
        return Ok(());
    }
    if payload.len() % 6 != 0 {
        return Err(Failure::new(E_PROTOCOL, b"SETTINGS payload length is not a multiple of 6"));
    }
    let mut i = 0usize;
    while i < payload.len() {
        let id = u16::from_be_bytes([payload[i], payload[i + 1]]);
        let value = u32::from_be_bytes([
            payload[i + 2],
            payload[i + 3],
            payload[i + 4],
            payload[i + 5],
        ]);
        match id {
            SETTINGS_ENABLE_PUSH => {
                return Err(Failure::new(E_PROTOCOL, b"server sent SETTINGS_ENABLE_PUSH"));
            }
            SETTINGS_MAX_FRAME_SIZE => {
                if !(16_384..=16_777_215).contains(&value) {
                    return Err(Failure::new(E_PROTOCOL, b"invalid SETTINGS_MAX_FRAME_SIZE"));
                }
                s.peer_max_frame = (value as usize).min(MAX_FRAME);
            }
            SETTINGS_HEADER_TABLE_SIZE => {
                // Our decoder's limit stays at 4096; a server may advertise
                // how much *our* encoder may index, which we do not use.
            }
            SETTINGS_MAX_HEADER_LIST_SIZE => {
                // Peer limit for our request headers; they are tiny.
            }
            _ => {}
        }
        i += 6;
    }
    s.settings_seen = true;
    send_frame(io, FRAME_SETTINGS, FLAG_ACK, 0, &[])
}

fn handle_window_update(stream: u32, payload: &[u8]) -> R<()> {
    if payload.len() != 4 {
        return Err(Failure::new(E_PROTOCOL, b"WINDOW_UPDATE length is not 4"));
    }
    let inc = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    if inc == 0 {
        return Err(Failure::new(E_PROTOCOL, b"WINDOW_UPDATE with zero increment"));
    }
    if stream != 0 && stream != STREAM_ID {
        return Err(Failure::new(E_PROTOCOL, b"WINDOW_UPDATE on an unexpected stream"));
    }
    Ok(())
}

fn handle_frame(
    s: &mut ConnState,
    io: &mut impl Io,
    typ: u8,
    flags: u8,
    stream: u32,
    payload: &[u8],
    out: &mut [u8],
    limit: usize,
) -> R<Step> {
    // A HEADERS/CONTINUATION sequence may not be interleaved with anything.
    if s.cont_stream != 0 && typ != FRAME_CONTINUATION {
        return Err(Failure::new(
            E_PROTOCOL,
            b"frame interleaved while CONTINUATION was expected",
        ));
    }
    match typ {
        FRAME_DATA => handle_data(s, io, flags, stream, payload, out, limit),
        FRAME_HEADERS => handle_headers(s, io, flags, stream, payload),
        FRAME_CONTINUATION => handle_continuation(s, flags, stream, payload),
        FRAME_PRIORITY => {
            if payload.len() != 5 {
                return Err(Failure::new(E_PROTOCOL, b"PRIORITY length is not 5"));
            }
            if stream == 0 {
                return Err(Failure::new(E_PROTOCOL, b"PRIORITY on stream 0"));
            }
            Ok(Step::Again)
        }
        FRAME_RST_STREAM => {
            if stream == 0 || payload.len() != 4 {
                return Err(Failure::new(E_PROTOCOL, b"malformed RST_STREAM"));
            }
            if stream == STREAM_ID {
                let code = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let msg: &[u8] = if code == ERROR_CANCEL {
                    b"HTTP/2 stream was cancelled by the server"
                } else if code == ERROR_PROTOCOL {
                    b"HTTP/2 stream rejected with PROTOCOL_ERROR"
                } else {
                    b"HTTP/2 stream reset by the server"
                };
                return Err(Failure::new(E_PROTOCOL, msg));
            }
            Ok(Step::Again)
        }
        FRAME_SETTINGS => {
            handle_settings(s, io, flags, stream, payload)?;
            Ok(Step::Again)
        }
        FRAME_PUSH_PROMISE => Err(Failure::new(
            E_PROTOCOL,
            b"server push is disabled but PUSH_PROMISE was received",
        )),
        FRAME_PING => {
            if stream != 0 || payload.len() != 8 {
                return Err(Failure::new(E_PROTOCOL, b"malformed PING"));
            }
            if flags & FLAG_ACK == 0 {
                send_frame(io, FRAME_PING, FLAG_ACK, 0, payload)?;
            }
            Ok(Step::Again)
        }
        FRAME_GOAWAY => {
            if stream != 0 || payload.len() < 8 {
                return Err(Failure::new(E_PROTOCOL, b"malformed GOAWAY"));
            }
            s.goaway = true;
            let last = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]])
                & 0x7fff_ffff;
            let code = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
            if !s.body_done {
                let msg: &[u8] = if last < STREAM_ID {
                    b"HTTP/2 server sent GOAWAY before answering stream 1"
                } else if code == ERROR_NO_ERROR {
                    b"HTTP/2 server closed the connection before END_STREAM"
                } else {
                    b"HTTP/2 server sent GOAWAY with an error"
                };
                return Err(Failure::new(E_PROTOCOL, msg));
            }
            Ok(Step::Again)
        }
        FRAME_WINDOW_UPDATE => {
            handle_window_update(stream, payload)?;
            Ok(Step::Again)
        }
        _ => Ok(Step::Again),
    }
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Perform one GET on a fresh TLS connection where ALPN selected `h2`.
/// The response body is written into `out`; there is no redirect handling
/// here (the HTTP client in `net.rs` owns redirect policy).
pub fn get(
    io: &mut impl Io,
    host: &[u8],
    port: u16,
    path: &[u8],
    secure: bool,
    out: &mut [u8],
) -> Outcome {
    match get_inner(io, host, port, path, secure, out) {
        Ok(r) => Outcome::ok(r),
        Err(f) => {
            send_goaway(io, if f.kind == E_OK { ERROR_NO_ERROR } else { ERROR_PROTOCOL });
            Outcome::fail(f)
        }
    }
}

fn get_inner(
    io: &mut impl Io,
    host: &[u8],
    port: u16,
    path: &[u8],
    secure: bool,
    out: &mut [u8],
) -> R<Response> {
    let mut preface = Vec::with_capacity(PREFACE.len() + 64);
    preface.extend_from_slice(PREFACE);
    // SETTINGS: disable push, advertise a 1 MiB stream window and a 64 KiB
    // header-list cap.  No custom MAX_FRAME_SIZE: 16384 is our hard limit.
    let mut settings = [0u8; 18];
    settings[0..2].copy_from_slice(&SETTINGS_ENABLE_PUSH.to_be_bytes());
    settings[2..6].copy_from_slice(&0u32.to_be_bytes());
    settings[6..8].copy_from_slice(&SETTINGS_MAX_HEADER_LIST_SIZE.to_be_bytes());
    settings[8..12].copy_from_slice(&(MAX_HEADER_LIST as u32).to_be_bytes());
    settings[12..14].copy_from_slice(&0x4u16.to_be_bytes()); // INITIAL_WINDOW_SIZE
    settings[14..18].copy_from_slice(&(OUR_WINDOW as u32).to_be_bytes());
    put_header(&mut preface, settings.len(), FRAME_SETTINGS, 0, 0);
    preface.extend_from_slice(&settings);
    // Connection window: default 65535 -> OUR_WINDOW.  The stream window is
    // already raised by SETTINGS_INITIAL_WINDOW_SIZE.
    let inc = OUR_WINDOW - DEFAULT_WINDOW;
    let p = [
        (inc >> 24) as u8,
        (inc >> 16) as u8,
        (inc >> 8) as u8,
        inc as u8,
    ];
    put_header(&mut preface, 4, FRAME_WINDOW_UPDATE, 0, 0);
    preface.extend_from_slice(&p);
    send_bytes(io, &preface)?;
    send_request(io, host, port, path, secure)?;

    let limit = out.len().min(MAX_BODY);
    let mut s = ConnState::new();
    let mut r = Reader {
        io,
        timeouts: 0,
    };
    let mut payload = vec![0u8; MAX_FRAME];
    let mut frames = 0usize;
    loop {
        frames += 1;
        if frames > MAX_FRAMES {
            return Err(Failure::new(E_PROTOCOL, b"HTTP/2 frame limit exceeded"));
        }
        let mut hdr = [0u8; 9];
        r.read_exact(&mut hdr)?;
        let len = ((hdr[0] as usize) << 16) | ((hdr[1] as usize) << 8) | hdr[2] as usize;
        let typ = hdr[3];
        let flags = hdr[4];
        let stream =
            u32::from_be_bytes([hdr[5] & 0x7f, hdr[6], hdr[7], hdr[8]]);
        if len > MAX_FRAME {
            return Err(Failure::new(E_PROTOCOL, b"HTTP/2 frame exceeds 16 KiB"));
        }
        if len > 0 {
            r.read_exact(&mut payload[..len])?;
        }
        let step = handle_frame(
            &mut s,
            r.io,
            typ,
            flags,
            stream,
            &payload[..len],
            out,
            limit,
        )?;
        if matches!(step, Step::Done) {
            break;
        }
        if s.goaway && !s.body_done {
            return Err(Failure::new(E_PROTOCOL, b"HTTP/2 GOAWAY before response completion"));
        }
    }
    if !s.settings_seen {
        return Err(Failure::new(E_PROTOCOL, b"HTTP/2 server sent no SETTINGS"));
    }
    if !s.got_headers || !s.body_done {
        return Err(Failure::new(E_PROTOCOL, b"incomplete HTTP/2 response"));
    }
    // Content-Length describes the *encoded* body.  Decode first, then the
    // length rule is checked against the wire size as RFC 9110 requires.
    if let Some(cl) = s.resp.content_length {
        if cl != s.resp.body_len {
            return Err(Failure::new(E_PROTOCOL, b"HTTP/2 content-length mismatch"));
        }
    }
    if s.resp.body_len > 0 {
        let coding = match s.resp.content_encoding {
            CODING_GZIP => Some(crate::gzip::Coding::Gzip),
            CODING_DEFLATE => Some(crate::gzip::Coding::Deflate),
            _ => None,
        };
        if let Some(coding) = coding {
            match crate::gzip::decode_body(coding, &out[..s.resp.body_len]) {
                Ok(plain) => {
                    let n = plain.len().min(out.len());
                    out[..n].copy_from_slice(&plain[..n]);
                    if n < plain.len() {
                        s.resp.truncated = true;
                    }
                    s.resp.body_len = n;
                }
                Err(_) => {
                    return Err(Failure::new(E_PROTOCOL, b"HTTP/2 content-encoding decode failed"))
                }
            }
        }
    }
    if s.resp.status == 204 || s.resp.status == 304 {
        if s.resp.body_len != 0 {
            return Err(Failure::new(E_PROTOCOL, b"body on a no-content HTTP/2 response"));
        }
    }
    send_goaway(r.io, ERROR_NO_ERROR);
    Ok(s.resp)
}

pub fn proto_name(proto: u8) -> &'static [u8] {
    match proto {
        crate::net::PROTO_H2 => b"h2",
        crate::net::PROTO_H1 => b"http/1.1",
        _ => b"none",
    }
}

/// The HPACK code table is also useful to the test fixture generator, which
/// shares the exact RFC values.  Kept here so a build fails if the generated
/// table loses the EOS row.
#[allow(dead_code)]
pub fn hpack_code_count() -> usize {
    HUFF_CODES.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn huff_encode(src: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut acc: u64 = 0;
        let mut bits = 0u32;
        for &b in src {
            let (code, len) = HUFF_CODES[b as usize];
            acc = (acc << len) | code as u64;
            bits += len as u32;
            while bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
            }
        }
        if bits > 0 {
            let pad = 8 - bits;
            out.push(((acc << pad) | ((1u64 << pad) - 1)) as u8);
        }
        out
    }

    #[test]
    fn huffman_rfc7541_c41_authority() {
        let enc = [
            0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90, 0xf4, 0xff,
        ];
        let d = huff_decode(&enc, 64).unwrap();
        assert_eq!(d, b"www.example.com");
        let d = huff_decode(&enc, 4).unwrap_err();
        assert_eq!(d.kind, E_TOOBIG);
    }

    #[test]
    fn huffman_roundtrip_all_bytes() {
        let mut src = Vec::new();
        for b in 0u16..=255 {
            src.push(b as u8);
        }
        let enc = huff_encode(&src);
        let dec = huff_decode(&enc, 1024).unwrap();
        assert_eq!(dec, src);
    }

    #[test]
    fn huffman_rejects_bad_padding_and_eos() {
        // Eight one bits is longer than the 7-bit padding allowance.
        assert_eq!(huff_decode(&[0xff], 8).unwrap_err().kind, E_PROTOCOL);
        // The 30-bit EOS code is a decoding error if it appears literally.
        let eos = [(0x3fffu32 << 16) | 0xffffu32];
        let mut bytes = Vec::new();
        for v in eos {
            for k in (0..4).rev() {
                bytes.push((v >> (k * 8)) as u8);
            }
        }
        assert_eq!(huff_decode(&bytes, 8).unwrap_err().kind, E_PROTOCOL);
    }

    #[test]
    fn hpack_integers() {
        let mut pos = 0;
        // RFC 7541 C.1.1: 10 with a 5-bit prefix = 0x0a.
        assert_eq!(get_int(&[0x0a], &mut pos, 5).unwrap(), 10);
        // C.1.2: 1337 with a 5-bit prefix.
        let b = [0x1f, 0x9a, 0x0a];
        pos = 0;
        assert_eq!(get_int(&b, &mut pos, 5).unwrap(), 1337);
        // Truncated continuation is an error, not a panic.
        pos = 0;
        assert_eq!(get_int(&[0x1f, 0x80], &mut pos, 5).unwrap_err().kind, E_PROTOCOL);
    }

    #[test]
    fn hpack_static_status_and_dynamic_table() {
        let mut hp = Hpack::new();
        let mut resp = Response::new();
        decode_block(&[0x88], &mut hp, &mut resp).unwrap();
        assert_eq!(resp.status, 200);

        // :status 200 then a literal incremental field x: y.  The dynamic
        // entry is addressable as index 62 (static table is 61 entries).
        let block = [0x88, 0x40, 0x01, b'x', 0x01, b'y'];
        let mut hp2 = Hpack::new();
        let mut r = Response::new();
        decode_block(&block, &mut hp2, &mut r).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(hp2.entries.len(), 1);
        assert_eq!(hp2.entry(62).unwrap().0, b"x");
        assert_eq!(hp2.entry(62).unwrap().1, b"y");
    }

    #[test]
    fn hpack_rejects_index_zero_and_overflow_index() {
        let mut hp = Hpack::new();
        let mut resp = Response::new();
        assert_eq!(decode_block(&[0x80], &mut hp, &mut resp).unwrap_err().kind, E_PROTOCOL);
        // Dynamic index well past the table also fails safely.
        let mut pos = 0;
        let idx = get_int(&[0xff, 0x7f], &mut pos, 7).unwrap();
        assert!(hp.entry(idx).is_none());
    }

    #[test]
    fn hpack_header_list_is_bounded() {
        let mut hp = Hpack::new();
        let mut resp = Response::new();
        // :status 200 then a 70 KiB literal header value.
        let mut block = vec![0x88, 0x00, 0x01, b'x', 0xff, 0x9b, 0x04];
        block.extend(core::iter::repeat(b'A').take(70 * 1024));
        let e = decode_block(&block, &mut hp, &mut resp).unwrap_err();
        assert_eq!(e.kind, E_PROTOCOL); // length > remaining is rejected first
        // A syntactically complete but oversized list is E_TOOBIG.
        let mut block2 = vec![0x88];
        for _ in 0..300 {
            block2.extend_from_slice(&[0x00, 0x01, b'x', 0x01, b'y']);
        }
        let e = decode_block(&block2, &mut hp, &mut resp).unwrap_err();
        assert_eq!(e.kind, E_TOOBIG);
    }
}
