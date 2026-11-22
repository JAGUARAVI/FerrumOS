// Static Linux-ABI HTTP/2 origin used by tests/browser/http2/http2_test.py.
//
// It is a fixture, not a product server: one GET per TLS connection, one
// stream, no request body, no push/priorities/trailers.  It exists so the
// FerrumOS browser can be tested against a real TLS+ALPN+h2 endpoint over
// guest loopback, where QEMU's user-net cannot introduce host-side flakiness.
//
// Modes:
//   --mode h2       HTTP/2 (normal and deliberately malformed paths)
//   --mode h1       HTTP/1.1 page (for ALPN http/1.1 / no-ALPN fallback)
//   --mode h2http1  select h2, then send raw HTTP/1.1 bytes (no downgrade)
// --alpn h2|http1|none selects the server ALPN list.
//
// Prints H2-SERVER-READY port=N mode=M alpn=A on stdout.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

#[path = "../../../../../user/browser/hpack_tables.rs"]
mod hpack_tables;

use hpack_tables::HUFF_CODES;

const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

const DATA: u8 = 0x0;
const HEADERS: u8 = 0x1;
const RST_STREAM: u8 = 0x3;
const SETTINGS: u8 = 0x4;
const PING: u8 = 0x6;
const GOAWAY: u8 = 0x7;
const WINDOW_UPDATE: u8 = 0x8;
const CONTINUATION: u8 = 0x9;

const END_STREAM: u8 = 0x1;
const ACK: u8 = 0x1;
const END_HEADERS: u8 = 0x4;
const PADDED: u8 = 0x8;
const PRIORITY: u8 = 0x20;

const STATIC_TABLE: [(&[u8], &[u8]); 61] = [
    (b":authority", b""), (b":method", b"GET"), (b":method", b"POST"),
    (b":path", b"/"), (b":path", b"/index.html"), (b":scheme", b"http"),
    (b":scheme", b"https"), (b":status", b"200"), (b":status", b"204"),
    (b":status", b"206"), (b":status", b"304"), (b":status", b"400"),
    (b":status", b"404"), (b":status", b"500"), (b"accept-charset", b""),
    (b"accept-encoding", b"gzip, deflate"), (b"accept-language", b""),
    (b"accept-ranges", b""), (b"accept", b""),
    (b"access-control-allow-origin", b""), (b"age", b""), (b"allow", b""),
    (b"authorization", b""), (b"cache-control", b""),
    (b"content-disposition", b""), (b"content-encoding", b""),
    (b"content-language", b""), (b"content-length", b""),
    (b"content-location", b""), (b"content-range", b""),
    (b"content-type", b""), (b"cookie", b""), (b"date", b""), (b"etag", b""),
    (b"expect", b""), (b"expires", b""), (b"from", b""), (b"host", b""),
    (b"if-match", b""), (b"if-modified-since", b""), (b"if-none-match", b""),
    (b"if-range", b""), (b"if-unmodified-since", b""), (b"last-modified", b""),
    (b"link", b""), (b"location", b""), (b"max-forwards", b""),
    (b"proxy-authenticate", b""), (b"proxy-authorization", b""),
    (b"range", b""), (b"referer", b""), (b"refresh", b""),
    (b"retry-after", b""), (b"server", b""), (b"set-cookie", b""),
    (b"strict-transport-security", b""), (b"transfer-encoding", b""),
    (b"user-agent", b""), (b"vary", b""), (b"via", b""),
    (b"www-authenticate", b""),
];

// ---------------------------------------------------------------------------
// HPACK (encoder for responses, bounded decoder for requests)
// ---------------------------------------------------------------------------

fn huff_encode(src: &[u8]) -> Vec<u8> {
    let mut acc: u64 = 0;
    let mut bits: u32 = 0;
    let mut out = Vec::new();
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

fn put_str(out: &mut Vec<u8>, data: &[u8], huffman: bool) {
    if huffman {
        let enc = huff_encode(data);
        put_int(out, enc.len(), 7, 0x80);
        out.extend_from_slice(&enc);
    } else {
        put_int(out, data.len(), 7, 0);
        out.extend_from_slice(data);
    }
}

fn encode_headers(headers: &[(&[u8], &[u8])], huffman: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for &(name, value) in headers {
        let mut exact = 0usize;
        for (i, (n, v)) in STATIC_TABLE.iter().enumerate() {
            if *n == name && *v == value {
                exact = i + 1;
                break;
            }
        }
        if exact != 0 {
            put_int(&mut out, exact, 7, 0x80);
            continue;
        }
        let mut name_idx = 0usize;
        for (i, (n, _)) in STATIC_TABLE.iter().enumerate() {
            if *n == name {
                name_idx = i + 1;
                break;
            }
        }
        if name_idx != 0 {
            put_int(&mut out, name_idx, 4, 0);
        } else {
            out.push(0);
            put_str(&mut out, name, huffman);
        }
        put_str(&mut out, value, huffman);
    }
    out
}

struct HpackDec {
    dynamic: Vec<(Vec<u8>, Vec<u8>)>,
}

impl HpackDec {
    fn new() -> Self {
        HpackDec { dynamic: Vec::new() }
    }

    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Vec<u8>)> {
        if (1..=STATIC_TABLE.len()).contains(&idx) {
            let (n, v) = STATIC_TABLE[idx - 1];
            return Some((n.to_vec(), v.to_vec()));
        }
        let d = idx.checked_sub(STATIC_TABLE.len() + 1)?;
        self.dynamic.get(d).cloned()
    }

    fn get_int(block: &[u8], pos: &mut usize, prefix: u8) -> Option<usize> {
        let mask = ((1u16 << prefix) - 1) as usize;
        let mut v = (*block.get(*pos)? as usize) & mask;
        *pos += 1;
        if v < mask {
            return Some(v);
        }
        let mut shift = 0;
        let mut n = 0;
        loop {
            let b = *block.get(*pos)?;
            *pos += 1;
            v = v.checked_add((b as usize & 0x7f).checked_shl(shift)?)?;
            if b & 0x80 == 0 {
                return Some(v);
            }
            shift += 7;
            n += 1;
            if n > 4 || v > 0xffffff {
                return None;
            }
        }
    }

    fn get_str(block: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
        let huff = *block.get(*pos)? & 0x80 != 0;
        let len = Self::get_int(block, pos, 7)?;
        if len > block.len().checked_sub(*pos)? {
            return None;
        }
        let raw = &block[*pos..*pos + len];
        *pos += len;
        if huff {
            Some(huff_decode(raw)?)
        } else {
            Some(raw.to_vec())
        }
    }

    fn decode(&mut self, block: &[u8]) -> Option<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos < block.len() {
            let b = block[pos];
            let (name, value);
            if b & 0x80 != 0 {
                let idx = Self::get_int(block, &mut pos, 7)?;
                if idx == 0 {
                    return None;
                }
                (name, value) = self.entry(idx)?;
            } else if b & 0x40 != 0 {
                let idx = Self::get_int(block, &mut pos, 6)?;
                let n = if idx != 0 {
                    self.entry(idx)?.0
                } else {
                    Self::get_str(block, &mut pos)?
                };
                let v = Self::get_str(block, &mut pos)?;
                self.dynamic.insert(0, (n.clone(), v.clone()));
                while self
                    .dynamic
                    .iter()
                    .map(|(a, b)| a.len() + b.len() + 32)
                    .sum::<usize>()
                    > 4096
                {
                    self.dynamic.pop();
                }
                name = n;
                value = v;
            } else if b & 0x20 != 0 {
                let _ = Self::get_int(block, &mut pos, 5)?;
                continue;
            } else {
                let idx = Self::get_int(block, &mut pos, 4)?;
                let n = if idx != 0 {
                    self.entry(idx)?.0
                } else {
                    Self::get_str(block, &mut pos)?
                };
                let v = Self::get_str(block, &mut pos)?;
                name = n;
                value = v;
            }
            if out.len() > 256 {
                return None;
            }
            out.push((name, value));
        }
        Some(out)
    }
}

fn huff_decode(src: &[u8]) -> Option<Vec<u8>> {
    // The request encoder used by the browser never sets the Huffman bit,
    // but accepting it keeps the fixture honest and exercises the shared
    // generated table.
    let mut out = Vec::new();
    let mut node = 0i16;
    let mut pending = 0u32;
    let mut ones = true;
    for &byte in src {
        for k in (0..8).rev() {
            let bit = ((byte >> k) & 1) as usize;
            pending += 1;
            if bit == 0 {
                ones = false;
            }
            let pair = hpack_tables::HUFF_TREE.get(node as usize)?;
            let child = if bit == 0 { pair.0 } else { pair.1 };
            if child < 0 {
                let sym = (-(child as i32) - 1) as usize;
                if sym == 256 {
                    return None;
                }
                out.push(sym as u8);
                node = 0;
                pending = 0;
                ones = true;
            } else {
                node = child;
            }
        }
    }
    if pending > 7 || (pending > 0 && !ones) {
        return None;
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// HTTP/2 framing
// ---------------------------------------------------------------------------

fn frame(out: &mut Vec<u8>, typ: u8, flags: u8, sid: u32, payload: &[u8]) {
    let n = payload.len();
    out.push((n >> 16) as u8);
    out.push((n >> 8) as u8);
    out.push(n as u8);
    out.push(typ);
    out.push(flags);
    out.extend_from_slice(&sid.to_be_bytes());
    out.extend_from_slice(payload);
}

fn write_frame(
    stream: &mut impl Write,
    typ: u8,
    flags: u8,
    sid: u32,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut out = Vec::with_capacity(9 + payload.len());
    frame(&mut out, typ, flags, sid, payload);
    stream.write_all(&out)
}

fn read_frame(stream: &mut impl Read) -> std::io::Result<(u8, u8, u32, Vec<u8>)> {
    let mut hdr = [0u8; 9];
    stream.read_exact(&mut hdr)?;
    let len = ((hdr[0] as usize) << 16) | ((hdr[1] as usize) << 8) | hdr[2] as usize;
    if len > 16 * 1024 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "client frame >16 KiB",
        ));
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload)?;
    let sid = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) & 0x7fff_ffff;
    Ok((hdr[3], hdr[4], sid, payload))
}

fn read_exact(stream: &mut impl Read, buf: &mut [u8]) -> std::io::Result<()> {
    stream.read_exact(buf)
}

fn send_header_block(
    stream: &mut impl Write,
    block: &[u8],
    end_stream: bool,
) -> std::io::Result<()> {
    let mut off = 0usize;
    let mut first = true;
    loop {
        let end = (off + 1024).min(block.len());
        let last = end == block.len();
        let mut flags = if last { END_HEADERS } else { 0 };
        if first && end_stream {
            flags |= END_STREAM;
        }
        write_frame(
            stream,
            if first { HEADERS } else { CONTINUATION },
            flags,
            1,
            &block[off..end],
        )?;
        first = false;
        off = end;
        if last {
            break;
        }
    }
    Ok(())
}

fn send_body(
    stream: &mut (impl Read + Write),
    body: &[u8],
    conn_window: &mut i64,
    stream_window: &mut i64,
) -> std::io::Result<()> {
    let mut off = 0usize;
    while off < body.len() {
        let n = (1024)
            .min(body.len() - off)
            .min((*conn_window).max(0) as usize)
            .min((*stream_window).max(0) as usize);
        if n == 0 {
            // Our client always advertises 1 MiB, so this is only a safety
            // valve for a genuinely window-limited peer.
            let (typ, _flags, sid, payload) = read_frame(stream)?;
            if typ == WINDOW_UPDATE && payload.len() == 4 {
                let inc = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) as i64;
                if sid == 0 {
                    *conn_window += inc;
                } else if sid == 1 {
                    *stream_window += inc;
                }
            }
            continue;
        }
        let end = off + n;
        write_frame(
            stream,
            DATA,
            if end == body.len() { END_STREAM } else { 0 },
            1,
            &body[off..end],
        )?;
        *conn_window -= n as i64;
        *stream_window -= n as i64;
        off = end;
    }
    Ok(())
}

fn serve_h2(stream: &mut StreamOwned<ServerConnection, TcpStream>) -> std::io::Result<()> {
    let mut preface = [0u8; 24];
    read_exact(stream, &mut preface)?;
    if &preface != PREFACE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "bad HTTP/2 preface",
        ));
    }
    write_frame(stream, SETTINGS, 0, 0, &[])?;
    let mut conn_window: i64 = 65535;
    let mut stream_window: i64 = 65535;
    let mut block = Vec::new();
    let mut path = String::from("/");
    loop {
        let (typ, flags, sid, payload) = read_frame(stream)?;
        match typ {
            SETTINGS => {
                if flags & ACK == 0 {
                    let mut i = 0usize;
                    while i + 6 <= payload.len() {
                        let key = u16::from_be_bytes([payload[i], payload[i + 1]]);
                        let val = u32::from_be_bytes([
                            payload[i + 2],
                            payload[i + 3],
                            payload[i + 4],
                            payload[i + 5],
                        ]);
                        if key == 0x4 {
                            stream_window = val as i64;
                        }
                        i += 6;
                    }
                    write_frame(stream, SETTINGS, ACK, 0, &[])?;
                }
            }
            WINDOW_UPDATE => {
                if payload.len() == 4 {
                    let inc = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) as i64;
                    if sid == 0 {
                        conn_window += inc;
                    } else if sid == 1 {
                        stream_window += inc;
                    }
                }
            }
            HEADERS => {
                let mut frag = &payload[..];
                if flags & PADDED != 0 {
                    let pad = *frag.first().ok_or_else(|| {
                        std::io::Error::new(std::io::ErrorKind::InvalidData, "empty padded headers")
                    })? as usize;
                    if pad + 1 > frag.len() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "bad header padding",
                        ));
                    }
                    frag = &frag[1..frag.len() - pad];
                }
                if flags & PRIORITY != 0 {
                    if frag.len() < 5 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "short priority",
                        ));
                    }
                    frag = &frag[5..];
                }
                block.extend_from_slice(frag);
                let mut end = flags & END_HEADERS != 0;
                while !end {
                    let (t2, f2, s2, p2) = read_frame(stream)?;
                    if t2 != CONTINUATION || s2 != 1 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "bad continuation",
                        ));
                    }
                    if block.len() + p2.len() > 64 * 1024 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "request headers too large",
                        ));
                    }
                    block.extend_from_slice(&p2);
                    end = f2 & END_HEADERS != 0;
                }
                let mut dec = HpackDec::new();
                if let Some(hdrs) = dec.decode(&block) {
                    for (n, v) in hdrs {
                        if n == b":path" {
                            path = String::from_utf8_lossy(&v).into_owned();
                        }
                    }
                }
                println!("H2-REQUEST {}", path);
                let _ = std::io::stdout().flush();
                break;
            }
            PING => {
                if flags & ACK == 0 {
                    write_frame(stream, PING, ACK, 0, &payload)?;
                }
            }
            GOAWAY => return Ok(()),
            _ => {}
        }
    }
    respond(stream, &path, &mut conn_window, &mut stream_window)
}

fn respond(
    stream: &mut (impl Read + Write),
    path: &str,
    conn_window: &mut i64,
    stream_window: &mut i64,
) -> std::io::Result<()> {
    let base = path.split('?').next().unwrap_or(path);
    match base {
        "/bad-frame" => {
            write_frame(stream, HEADERS, END_HEADERS | END_STREAM, 0, &[0x88])?;
            return Ok(());
        }
        "/bad-hpack" => {
            write_frame(stream, HEADERS, END_HEADERS | END_STREAM, 1, &[0x80])?;
            return Ok(());
        }
        "/bad-continuation" => {
            let block = encode_headers(&[(b":status", b"200")], false);
            write_frame(stream, HEADERS, END_STREAM, 1, &block)?;
            write_frame(stream, PING, 0, 0, b"interleave")?;
            return Ok(());
        }
        "/oversize-headers" => {
            let big = vec![b'A'; 70_000];
            let block = encode_headers(
                &[(b":status", b"200"), (b"x-oversize", &big)],
                false,
            );
            send_header_block(stream, &block, true)?;
            return Ok(());
        }
        "/rst" => {
            let block = encode_headers(
                &[(b":status", b"200"), (b"content-type", b"text/html")],
                false,
            );
            write_frame(stream, HEADERS, END_HEADERS, 1, &block)?;
            write_frame(stream, RST_STREAM, 0, 1, &2u32.to_be_bytes())?;
            return Ok(());
        }
        "/goaway" => {
            let mut p = Vec::new();
            p.extend_from_slice(&1u32.to_be_bytes());
            p.extend_from_slice(&0u32.to_be_bytes());
            write_frame(stream, GOAWAY, 0, 0, &p)?;
            return Ok(());
        }
        "/redirect" => {
            let block = encode_headers(
                &[
                    (b":status", b"302"),
                    (b"location", b"/final"),
                    (b"content-length", b"0"),
                ],
                false,
            );
            send_header_block(stream, &block, true)?;
            return Ok(());
        }
        "/huff-redirect" => {
            let block = encode_headers(
                &[
                    (b":status", b"302"),
                    (b"location", b"/huffman-final"),
                    (b"content-length", b"0"),
                ],
                true,
            );
            send_header_block(stream, &block, true)?;
            return Ok(());
        }
        "/empty" => {
            let block = encode_headers(
                &[(b":status", b"204"), (b"content-length", b"0")],
                false,
            );
            send_header_block(stream, &block, true)?;
            return Ok(());
        }
        _ => {}
    }

    let (title, extra): (&str, Vec<(&[u8], &[u8])>) = match base {
        "/large-header" => ("H2-LARGE-HEADER", vec![(b"x-large", b"BBBBBBBBBBBBBBBBBBBB")]),
        "/large-body" => ("H2-LARGE-BODY", Vec::new()),
        "/final" => ("H2-FINAL", Vec::new()),
        "/huffman-final" => ("H2-HUFF", vec![(b"x-huffman", b"huffman header value works")]),
        _ => ("H2-OK", Vec::new()),
    };
    let mut body = format!(
        "<html><head><title>{title}</title></head><body>\
         <div style=\"background:#2fbf71;height:14px;width:520px\"></div>\
         <h1>HTTP/2 over rustls</h1><p>{title}</p>\
         <p>The in-tree FerrumOS browser fetched this page over ALPN h2, \
         decoded the HPACK header block and the DATA frames, and rendered \
         the HTML through its normal layout path.</p>"
    );
    if base == "/large-header" {
        // A 20 KiB header value forces HEADERS + CONTINUATION.  The value is
        // padded with a repeated token so the test proves it survived.
        let mut v = String::from("large-header:");
        v.push_str(&"C".repeat(20_000 - v.len()));
        let leaked: &'static [u8] = Box::leak(v.into_bytes().into_boxed_slice());
        let mut e = extra;
        e.push((b"x-large", leaked));
        let mut block = encode_headers(
            &[(b":status", b"200"), (b"content-type", b"text/html")],
            false,
        );
        let mut block2 = encode_headers(&e, false);
        block.append(&mut block2);
        send_header_block(stream, &block, false)?;
        let body = body.into_bytes();
        return send_body(stream, &body, conn_window, stream_window);
    }
    if base == "/large-body" {
        let mut b = body.into_bytes();
        b.extend_from_slice(b"<!--");
        b.extend(std::iter::repeat(b'Z').take(300_000));
        b.extend_from_slice(b"-->");
        body = String::from_utf8(b).unwrap();
    }
    let body = body.into_bytes();
    let mut headers: Vec<(&[u8], &[u8])> = vec![
        (b":status", b"200"),
        (b"content-type", b"text/html"),
    ];
    let clen = body.len().to_string();
    // The Vec<(&[u8], &[u8])> borrows from `clen`; keep it in scope.
    headers.push((b"content-length", clen.as_bytes()));
    headers.extend_from_slice(&extra);
    let block = encode_headers(&headers, base == "/huffman-final");
    send_header_block(stream, &block, false)?;
    send_body(stream, &body, conn_window, stream_window)
}

fn serve_h1(stream: &mut impl Read, out: &mut impl Write, no_alpn: bool) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 8192 {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let line = String::from_utf8_lossy(&buf);
    let p = line.split_whitespace().nth(1).unwrap_or("/");
    println!("H1-REQUEST {}", p);
    let _ = std::io::stdout().flush();
    let title = if no_alpn { "H1-NOALPN" } else { "H1-FALLBACK" };
    let body = format!(
        "<html><head><title>{title}</title></head><body>\
         <div style=\"background:#2fbf71;height:12px;width:420px\"></div>\
         <h1>{title}</h1><p>HTTP/1.1 path</p></body></html>"
    );
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    out.write_all(head.as_bytes())?;
    out.write_all(body.as_bytes())
}

fn handle(
    cfg: Arc<ServerConfig>,
    mode: String,
    no_alpn: bool,
    sock: TcpStream,
) -> std::io::Result<()> {
    sock.set_read_timeout(Some(Duration::from_secs(10)))?;
    sock.set_write_timeout(Some(Duration::from_secs(10)))?;
    let conn = ServerConnection::new(cfg).map_err(|e| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{e}"))
    })?;
    let mut tls = StreamOwned::new(conn, sock);
    match mode.as_str() {
        "h2http1" => {
            tls.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 9\r\n\
                  Connection: close\r\n\r\nH1-ON-H2!",
            )
        }
        "h1" => {
            let mut out = Vec::new();
            serve_h1(&mut tls, &mut out, no_alpn)?;
            tls.write_all(&out)
        }
        _ => {
            let r = serve_h2(&mut tls);
            // Drain the client's GOAWAY before closing the TCP socket; a
            // close with unread bytes becomes an RST and can discard the
            // final DATA frame on loopback.
            let _ = tls.sock.set_read_timeout(Some(Duration::from_millis(500)));
            let mut hdr = [0u8; 9];
            while tls.read_exact(&mut hdr).is_ok() {
                let len = ((hdr[0] as usize) << 16) | ((hdr[1] as usize) << 8) | hdr[2] as usize;
                let mut p = vec![0u8; len.min(16 * 1024)];
                let _ = tls.read_exact(&mut p);
                if hdr[3] == GOAWAY {
                    break;
                }
            }
            r
        }
    }
}

fn main() {
    let mut port = 0u16;
    let mut cert = String::new();
    let mut key = String::new();
    let mut alpn = String::from("h2");
    let mut mode = String::from("h2");
    let mut it = std::env::args().skip(1);
    while let Some(x) = it.next() {
        match x.as_str() {
            "--port" => port = it.next().and_then(|s| s.parse().ok()).unwrap_or(0),
            "--cert" => cert = it.next().unwrap_or_default(),
            "--key" => key = it.next().unwrap_or_default(),
            "--alpn" => alpn = it.next().unwrap_or_default(),
            "--mode" => mode = it.next().unwrap_or_default(),
            _ => {}
        }
    }
    if port == 0 || cert.is_empty() || key.is_empty() {
        eprintln!("usage: ferrum-h2server --port N --cert cert.der --key key.der [--alpn h2|http1|none] [--mode h2|h1|h2http1]");
        std::process::exit(2);
    }
    let cert = std::fs::read(&cert).expect("cert.der");
    let key = std::fs::read(&key).expect("key.der");
    let certs = vec![CertificateDer::from(cert)];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("cert/key");
    cfg.alpn_protocols = match alpn.as_str() {
        "h2" => vec![b"h2".to_vec()],
        "http1" => vec![b"http/1.1".to_vec()],
        _ => Vec::new(),
    };
    let no_alpn = cfg.alpn_protocols.is_empty();
    let cfg = Arc::new(cfg);
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port)))
        .expect("bind loopback");
    println!(
        "H2-SERVER-READY port={} mode={} alpn={}",
        port,
        mode,
        if cfg.alpn_protocols.is_empty() { "none".to_string() } else { alpn }
    );
    let _ = std::io::stdout().flush();
    for sock in listener.incoming() {
        let Ok(sock) = sock else { continue };
        let cfg = Arc::clone(&cfg);
        let mode = mode.clone();
        std::thread::spawn(move || {
            if let Err(e) = handle(cfg, mode, no_alpn, sock) {
                eprintln!("H2-SERVER-ERROR {e}");
            }
        });
    }
}
