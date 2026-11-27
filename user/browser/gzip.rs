// Bounded gzip / zlib / DEFLATE decoder for real-world HTTP responses.
//
// Real origins and CDNs frequently answer gzip even when the request says
// `Accept-Encoding: identity`, so an HTTP client that cannot decode a
// compressed body renders garbage.  This module decodes RFC 1952 gzip,
// RFC 1950 zlib and raw RFC 1951 DEFLATE (the `deflate` token is tried as
// zlib first, then raw, because both appear in the wild).
//
// Memory: one lazily-created 1 MiB scratch buffer (the browser's MAX_BODY)
// receives the plaintext; the caller's buffer keeps the compressed bytes.
// Decoding is therefore a plain copy, never in place, and there is no
// aliasing between the input and output slices.
//
// Every loop is bounded and every read/write is checked:
//   * input    <= the caller's slice (no allocation here)
//   * output   <= SCRATCH_BYTES; a body that expands past it fails cleanly
//   * huffman  <= 15-bit codes, canonical, over-subscription rejected
//   * distance <= 32 KiB window (RFC 1951) and <= bytes written so far
//   * copies   are byte-wise so overlap (distance < length) is legal
//
// No CRC32/Adler32 verification: TCP/TLS already cover integrity, and this
// decoder runs after the transport accepted the bytes.  The gzip ISIZE field
// is not required to match.

pub const E_FORMAT: &str = "gzip-format";
pub const E_TRUNC: &str = "gzip-truncated";
pub const E_HUFF: &str = "gzip-huffman";
pub const E_SIZE: &str = "gzip-size";
pub const E_DATA: &str = "gzip-data";

/// Plaintext cap.  Matches `net::MAX_BODY`; a body larger than this is
/// truncated by the HTTP layer anyway.
pub const MAX_OUTPUT: usize = 1024 * 1024;

const MAX_BITS: usize = 15;
const MAX_SYMBOLS: usize = 288;
const WINDOW: usize = 32 * 1024;

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
    131, 163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
    13, 13,
];
const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

static mut SCRATCH: usize = 0;

#[inline]
fn alloc_scratch(len: usize, writable: u32) -> isize {
    // The browser exports `mmap` at the crate root; the standalone `js`
    // program routes the same native call through its `rt` module.
    #[cfg(not(ferrum_std_program))]
    {
        crate::mmap(len, writable)
    }
    #[cfg(ferrum_std_program)]
    {
        crate::rt::mmap(len, writable)
    }
}

fn scratch() -> Option<&'static mut [u8]> {
    unsafe {
        if SCRATCH == 0 {
            let p = alloc_scratch(MAX_OUTPUT, 3);
            if p < 0 {
                return None;
            }
            SCRATCH = p as usize;
        }
        Some(core::slice::from_raw_parts_mut(
            SCRATCH as *mut u8,
            MAX_OUTPUT,
        ))
    }
}

/// True once the scratch arena exists (diagnostics only).
pub fn available() -> bool {
    unsafe { SCRATCH != 0 }
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u32,
    nbits: u32,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Bits { data, pos: 0, bit: 0, nbits: 0 }
    }

    /// Consume `need` bits LSB-first, at most 16 at a time.
    fn take(&mut self, need: u32) -> Option<u32> {
        while self.nbits < need {
            let b = *self.data.get(self.pos)? as u32;
            self.pos += 1;
            self.bit |= b << self.nbits;
            self.nbits += 8;
        }
        let v = self.bit & ((1u32 << need) - 1);
        self.bit >>= need;
        self.nbits -= need;
        Some(v)
    }

    fn align(&mut self) {
        self.bit = 0;
        self.nbits = 0;
    }
}

struct Huff {
    count: [u16; MAX_BITS + 1],
    symbol: [u16; MAX_SYMBOLS],
}

impl Huff {
    fn build(lengths: &[u8]) -> Result<Huff, &'static str> {
        let mut h = Huff { count: [0; MAX_BITS + 1], symbol: [0; MAX_SYMBOLS] };
        for &l in lengths {
            if l as usize > MAX_BITS {
                return Err(E_HUFF);
            }
            h.count[l as usize] += 1;
        }
        // Over-subscribed trees are invalid.  An incomplete tree is accepted:
        // the canonical decode simply never assigns those codes.
        let mut left = 1i32;
        for len in 1..=MAX_BITS {
            left = (left << 1) - h.count[len] as i32;
            if left < 0 {
                return Err(E_HUFF);
            }
        }
        let mut offs = [0u16; MAX_BITS + 1];
        for i in 2..=MAX_BITS {
            offs[i] = offs[i - 1] + h.count[i - 1];
        }
        let mut sym = 0usize;
        for &l in lengths {
            if l != 0 {
                let slot = offs[l as usize] as usize;
                if slot >= MAX_SYMBOLS {
                    return Err(E_HUFF);
                }
                h.symbol[slot] = sym as u16;
                offs[l as usize] += 1;
            }
            sym += 1;
        }
        Ok(h)
    }

    fn decode(&self, b: &mut Bits<'_>) -> Option<u16> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0i32;
        for len in 1..=MAX_BITS {
            code |= b.take(1)? as i32;
            let count = self.count[len] as i32;
            if code - first < count {
                let at = index + (code - first);
                if at < 0 {
                    return None;
                }
                return self.symbol.get(at as usize).copied();
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        None
    }
}

struct Out<'a> {
    buf: &'a mut [u8],
    n: usize,
}

impl<'a> Out<'a> {
    fn put(&mut self, b: u8) -> Result<(), &'static str> {
        if self.n >= self.buf.len() {
            return Err(E_SIZE);
        }
        self.buf[self.n] = b;
        self.n += 1;
        Ok(())
    }

    fn backtrack(&mut self, dist: usize) -> Option<u8> {
        if dist == 0 || dist > self.n || dist > WINDOW {
            return None;
        }
        Some(self.buf[self.n - dist])
    }
}

fn inflate_block(
    bits: &mut Bits<'_>,
    lit: &Huff,
    dist: &Huff,
    out: &mut Out<'_>,
) -> Result<(), &'static str> {
    loop {
        let sym = lit.decode(bits).ok_or(E_HUFF)?;
        if sym < 256 {
            out.put(sym as u8)?;
            continue;
        }
        if sym == 256 {
            return Ok(());
        }
        if sym > 285 {
            return Err(E_HUFF);
        }
        let li = (sym - 257) as usize;
        let len = LEN_BASE[li] as usize + bits.take(LEN_EXTRA[li] as u32).ok_or(E_TRUNC)? as usize;
        let ds = dist.decode(bits).ok_or(E_HUFF)? as usize;
        if ds >= 30 {
            return Err(E_HUFF);
        }
        let distance =
            DIST_BASE[ds] as usize + bits.take(DIST_EXTRA[ds] as u32).ok_or(E_TRUNC)? as usize;
        for _ in 0..len {
            let b = out.backtrack(distance).ok_or(E_DATA)?;
            out.put(b)?;
        }
    }
}

fn inflate_stream(bits: &mut Bits<'_>, out: &mut Out<'_>) -> Result<(), &'static str> {
    let mut final_block = false;
    while !final_block {
        final_block = bits.take(1).ok_or(E_TRUNC)? != 0;
        let kind = bits.take(2).ok_or(E_TRUNC)?;
        match kind {
            0 => {
                bits.align();
                let len = bits.take(16).ok_or(E_TRUNC)? as usize;
                let nlen = bits.take(16).ok_or(E_TRUNC)? as usize;
                if (len ^ 0xffff) != nlen {
                    return Err(E_DATA);
                }
                for _ in 0..len {
                    let b = bits.take(8).ok_or(E_TRUNC)? as u8;
                    out.put(b)?;
                }
            }
            1 => {
                let mut lit_l = [0u8; 288];
                for (i, l) in lit_l.iter_mut().enumerate() {
                    *l = match i {
                        0..=143 => 8,
                        144..=255 => 9,
                        256..=279 => 7,
                        _ => 8,
                    };
                }
                let dist_l = [5u8; 32];
                let lit = Huff::build(&lit_l)?;
                let dist = Huff::build(&dist_l)?;
                inflate_block(bits, &lit, &dist, out)?;
            }
            2 => {
                let hlit = bits.take(5).ok_or(E_TRUNC)? as usize + 257;
                let hdist = bits.take(5).ok_or(E_TRUNC)? as usize + 1;
                let hclen = bits.take(4).ok_or(E_TRUNC)? as usize + 4;
                if hlit > 286 || hdist > 30 {
                    return Err(E_HUFF);
                }
                let mut cl = [0u8; 19];
                for i in 0..hclen {
                    cl[CL_ORDER[i]] = bits.take(3).ok_or(E_TRUNC)? as u8;
                }
                let clh = Huff::build(&cl)?;
                let mut lengths = [0u8; 320];
                let mut i = 0usize;
                let total = hlit + hdist;
                while i < total {
                    let sym = clh.decode(bits).ok_or(E_HUFF)?;
                    match sym {
                        0..=15 => {
                            lengths[i] = sym as u8;
                            i += 1;
                        }
                        16 => {
                            if i == 0 {
                                return Err(E_HUFF);
                            }
                            let prev = lengths[i - 1];
                            let rep = 3 + bits.take(2).ok_or(E_TRUNC)? as usize;
                            if i + rep > total {
                                return Err(E_HUFF);
                            }
                            for _ in 0..rep {
                                lengths[i] = prev;
                                i += 1;
                            }
                        }
                        17 => {
                            let rep = 3 + bits.take(3).ok_or(E_TRUNC)? as usize;
                            if i + rep > total {
                                return Err(E_HUFF);
                            }
                            i += rep;
                        }
                        18 => {
                            let rep = 11 + bits.take(7).ok_or(E_TRUNC)? as usize;
                            if i + rep > total {
                                return Err(E_HUFF);
                            }
                            i += rep;
                        }
                        _ => return Err(E_HUFF),
                    }
                }
                if lengths[256] == 0 {
                    return Err(E_HUFF); // no end-of-block code
                }
                let lit = Huff::build(&lengths[..hlit])?;
                let dist = Huff::build(&lengths[hlit..total])?;
                inflate_block(bits, &lit, &dist, out)?;
            }
            _ => return Err(E_DATA),
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Gzip,
    Zlib,
    RawDeflate,
}

/// Decode `input` into a fresh scratch buffer and return the plaintext.
///
/// The returned slice is valid until the next call; the HTTP layer copies it
/// into the caller's page buffer immediately.  Returns a stable error token
/// on malformed, truncated or oversized input.
pub fn decompress(kind: Kind, input: &[u8]) -> Result<&'static [u8], &'static str> {
    let out = scratch().ok_or(E_SIZE)?;
    let (start, end) = match kind {
        Kind::Gzip => gzip_payload(input)?,
        Kind::Zlib => zlib_payload(input)?,
        Kind::RawDeflate => (0, input.len()),
    };
    if start >= end {
        return Err(E_TRUNC);
    }
    let mut bits = Bits::new(&input[start..end]);
    let mut o = Out { buf: out, n: 0 };
    inflate_stream(&mut bits, &mut o)?;
    let n = o.n;
    Ok(unsafe { core::slice::from_raw_parts(SCRATCH as *const u8, n) })
}

fn gzip_payload(d: &[u8]) -> Result<(usize, usize), &'static str> {
    if d.len() < 18 || d[0] != 0x1f || d[1] != 0x8b {
        return Err(E_FORMAT);
    }
    if d[2] != 8 {
        return Err(E_FORMAT); // only DEFLATE
    }
    let flg = d[3];
    if flg & 0xe0 != 0 {
        return Err(E_FORMAT);
    }
    let mut p = 10usize;
    if flg & 0x04 != 0 {
        // FEXTRA
        if p + 2 > d.len() {
            return Err(E_TRUNC);
        }
        let xlen = d[p] as usize | (d[p + 1] as usize) << 8;
        p = p.checked_add(2 + xlen).ok_or(E_TRUNC)?;
        if p > d.len() {
            return Err(E_TRUNC);
        }
    }
    for mask in [0x08u8, 0x10u8] {
        if flg & mask != 0 {
            // FNAME / FCOMMENT: zero-terminated
            while p < d.len() && d[p] != 0 {
                p += 1;
            }
            p += 1;
            if p > d.len() {
                return Err(E_TRUNC);
            }
        }
    }
    if flg & 0x02 != 0 {
        p += 2; // FHCRC
    }
    if p + 8 > d.len() {
        return Err(E_TRUNC);
    }
    Ok((p, d.len() - 8)) // trailer is CRC32 + ISIZE
}

fn zlib_payload(d: &[u8]) -> Result<(usize, usize), &'static str> {
    if d.len() < 6 {
        return Err(E_TRUNC);
    }
    let cmf = d[0];
    let flg = d[1];
    if cmf & 0x0f != 8 || cmf >> 4 > 7 {
        return Err(E_FORMAT);
    }
    if ((cmf as u32) << 8 | flg as u32) % 31 != 0 {
        return Err(E_FORMAT);
    }
    if flg & 0x20 != 0 {
        return Err(E_FORMAT); // preset dictionary
    }
    Ok((2, d.len() - 4)) // trailer is Adler-32
}

/// Decode a `deflate` body: zlib framing first, then raw DEFLATE.  Both are
/// accepted by real servers, and the failure of the first attempt is not
/// visible to the caller.
pub fn decompress_deflate(input: &[u8]) -> Result<&'static [u8], &'static str> {
    match decompress(Kind::Zlib, input) {
        Ok(v) => Ok(v),
        Err(_) => decompress(Kind::RawDeflate, input),
    }
}

/// Content codings understood by `decode_body`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Coding {
    Gzip,
    Deflate,
}

/// Classify a `Content-Encoding` value.  Returns `None` for identity or an
/// unknown coding so the caller keeps the body as received.
pub fn coding_from_token(v: &[u8]) -> Option<Coding> {
    let v = crate::util::trim(v);
    let v = match v.iter().position(|&b| b == b';' || b == b',') {
        Some(i) => crate::util::trim(&v[..i]),
        None => v,
    };
    if crate::util::eq_ci(v, b"gzip") || crate::util::eq_ci(v, b"x-gzip") {
        return Some(Coding::Gzip);
    }
    if crate::util::eq_ci(v, b"deflate") {
        return Some(Coding::Deflate);
    }
    None
}

/// Decode one content coding into the scratch arena.
pub fn decode_body(coding: Coding, input: &[u8]) -> Result<&'static [u8], &'static str> {
    match coding {
        Coding::Gzip => decompress(Kind::Gzip, input),
        Coding::Deflate => decompress_deflate(input),
    }
}
