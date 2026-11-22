// Minimal PNG decoder for the in-tree browser.
//
// Supported subset (deliberately small and bounded):
//   * PNG signature, IHDR, PLTE, IDAT (concatenated) and IEND
//   * zlib/deflate: stored, fixed-Huffman and dynamic-Huffman blocks
//   * filters 0..4 (None/Sub/Up/Average/Paeth)
//   * bit depth 8, non-interlaced
//   * colour types 0 (grey), 2 (RGB), 3 (palette), 4 (grey+alpha), 6 (RGBA)
//
// Everything else is rejected with a stable error code (see `err_str`) before
// a decode buffer is touched.  The caller supplies the pixel buffer: the
// decoder inflates the filtered scanlines in place, defilters them in place and
// then expands them to RGBA8 back-to-front.  No allocation happens here.
//
// Not implemented: 16-bit samples, interlacing, tRNS, gamma/colour profiles,
// CRC/adler verification, APNG or animation.  CRC bytes are bounds-checked but
// not evaluated.

pub const MAX_COMPRESSED: usize = 4 * 1024 * 1024;
pub const MAX_DECODED: usize = 16 * 1024 * 1024;
pub const MAX_DIM: u32 = 4096;
const MAX_IDAT_CHUNKS: usize = 32;
const MAX_ROW: usize = MAX_DIM as usize * 4;

pub const E_SIG: u8 = 1;
pub const E_IHDR: u8 = 2;
pub const E_TRUNC: u8 = 3;
pub const E_DEPTH: u8 = 4;
pub const E_COLOR: u8 = 5;
pub const E_DIM: u8 = 6;
pub const E_INTERLACE: u8 = 7;
pub const E_FORMAT: u8 = 8;
pub const E_PALETTE: u8 = 9;
pub const E_CHUNK: u8 = 10;
pub const E_IDAT: u8 = 11;
pub const E_SIZE: u8 = 12;
pub const E_ZLIB: u8 = 13;
pub const E_FILTER: u8 = 14;
pub const E_HUFF: u8 = 15;
pub const E_DATA: u8 = 16;

pub fn err_str(e: u8) -> &'static str {
    match e {
        E_SIG => "signature",
        E_IHDR => "ihdr",
        E_TRUNC => "truncated",
        E_DEPTH => "bit-depth",
        E_COLOR => "color-type",
        E_DIM => "dimensions",
        E_INTERLACE => "interlaced",
        E_FORMAT => "format",
        E_PALETTE => "palette",
        E_CHUNK => "chunk",
        E_IDAT => "idat",
        E_SIZE => "size",
        E_ZLIB => "zlib",
        E_FILTER => "filter",
        E_HUFF => "huffman",
        _ => "data",
    }
}

#[derive(Clone, Copy)]
pub struct Info {
    pub width: u32,
    pub height: u32,
}

pub type Result<T> = core::result::Result<T, u8>;

#[derive(Clone, Copy)]
struct Meta {
    w: u32,
    h: u32,
    color: u8,
    channels: usize,
}

impl Meta {
    fn stride(&self) -> usize {
        self.w as usize * self.channels
    }
    fn raw_size(&self) -> usize {
        self.h as usize * (1 + self.stride())
    }
    fn rgba_size(&self) -> usize {
        self.w as usize * self.h as usize * 4
    }
}

fn be32(d: &[u8], off: usize) -> u32 {
    ((d[off] as u32) << 24)
        | ((d[off + 1] as u32) << 16)
        | ((d[off + 2] as u32) << 8)
        | d[off + 3] as u32
}

fn chunk_bounds(d: &[u8], pos: usize) -> Result<(usize, [u8; 4], usize)> {
    // 4-byte length, 4-byte type, payload, 4-byte CRC.
    if pos + 8 > d.len() {
        return Err(E_TRUNC);
    }
    let len = be32(d, pos) as usize;
    let mut typ = [0u8; 4];
    typ.copy_from_slice(&d[pos + 4..pos + 8]);
    let data = pos + 8;
    let next = data
        .checked_add(len)
        .and_then(|v| v.checked_add(4))
        .ok_or(E_TRUNC)?;
    if next > d.len() {
        return Err(E_TRUNC);
    }
    Ok((len, typ, data))
}

fn parse_meta(d: &[u8]) -> Result<Meta> {
    if d.len() < 8 || d[..8] != [137, 80, 78, 71, 13, 10, 26, 10] {
        return Err(E_SIG);
    }
    let (len, typ, at) = chunk_bounds(d, 8)?;
    if &typ != b"IHDR" || len != 13 {
        return Err(E_IHDR);
    }
    let w = be32(d, at);
    let h = be32(d, at + 4);
    if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
        return Err(E_DIM);
    }
    let depth = d[at + 8];
    let color = d[at + 9];
    let comp = d[at + 10];
    let filter = d[at + 11];
    let interlace = d[at + 12];
    if depth != 8 {
        return Err(E_DEPTH);
    }
    let channels = match color {
        0 => 1,
        2 => 3,
        3 => 1,
        4 => 2,
        6 => 4,
        _ => return Err(E_COLOR),
    };
    if comp != 0 || filter != 0 {
        return Err(E_FORMAT);
    }
    if interlace != 0 {
        return Err(E_INTERLACE);
    }
    let m = Meta {
        w,
        h,
        color,
        channels,
    };
    if m.raw_size() > MAX_DECODED || m.rgba_size() > MAX_DECODED {
        return Err(E_SIZE);
    }
    Ok(m)
}

fn valid_plte(len: usize) -> bool {
    len > 0 && len <= 768 && len % 3 == 0
}

/// Validate the header and the palette ordering without decoding pixels.
pub fn inspect(d: &[u8]) -> Result<Info> {
    let m = parse_meta(d)?;
    let mut pos = 8usize;
    let mut plte = false;
    loop {
        let (len, typ, _at) = chunk_bounds(d, pos)?;
        if &typ == b"PLTE" {
            if plte || !valid_plte(len) {
                return Err(E_PALETTE);
            }
            plte = true;
        } else if &typ == b"IDAT" {
            if m.color == 3 && !plte {
                return Err(E_PALETTE);
            }
            break;
        } else if &typ == b"IEND" {
            break;
        } else if &typ == b"IHDR" {
            if pos != 8 {
                return Err(E_IHDR);
            }
        } else if typ[0] & 0x20 == 0 {
            return Err(E_CHUNK);
        }
        pos += 8 + len + 4;
        if pos > d.len() {
            return Err(E_TRUNC);
        }
    }
    if m.color == 3 && !plte {
        return Err(E_PALETTE);
    }
    Ok(Info {
        width: m.w,
        height: m.h,
    })
}

/// Number of bytes `decode` needs in its output buffer.
pub fn required_buffer(d: &[u8]) -> Result<usize> {
    let m = parse_meta(d)?;
    Ok(m.rgba_size())
}

// ---------------------------------------------------------------------------
// zlib / deflate
// ---------------------------------------------------------------------------

struct Z<'a> {
    data: &'a [u8],
    segs: &'a [(usize, usize)],
    seg: usize,
    seg_pos: usize,
    bitbuf: u32,
    bitcnt: u32,
    out: &'a mut [u8],
    out_pos: usize,
    hist: usize,
    win_pos: usize,
    raw_size: usize,
    row: usize,
    row_pos: usize,
    filter: u8,
    stride: usize,
    bpp: usize,
    w: usize,
    h: usize,
    color: u8,
    palette: &'a [u8],
    plte_n: usize,
}

impl<'a> Z<'a> {
    fn new(
        data: &'a [u8],
        segs: &'a [(usize, usize)],
        out: &'a mut [u8],
        raw_size: usize,
        m: Meta,
        palette: &'a [u8],
        plte_n: usize,
    ) -> Self {
        Z {
            data,
            segs,
            seg: 0,
            seg_pos: 0,
            bitbuf: 0,
            bitcnt: 0,
            out,
            out_pos: 0,
            hist: 0,
            win_pos: 0,
            raw_size,
            row: 0,
            row_pos: 0,
            filter: 0,
            stride: m.stride(),
            bpp: m.channels,
            w: m.w as usize,
            h: m.h as usize,
            color: m.color,
            palette,
            plte_n,
        }
    }

    fn raw_byte(&mut self) -> Option<u8> {
        while self.seg < self.segs.len() {
            let (off, len) = self.segs[self.seg];
            if self.seg_pos < len {
                let b = self.data[off + self.seg_pos];
                self.seg_pos += 1;
                return Some(b);
            }
            self.seg += 1;
            self.seg_pos = 0;
        }
        None
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        if n == 0 {
            return Some(0);
        }
        while self.bitcnt < n {
            let b = self.raw_byte()?;
            self.bitbuf |= (b as u32) << self.bitcnt;
            self.bitcnt += 8;
        }
        let v = self.bitbuf & ((1u32 << n) - 1);
        self.bitbuf >>= n;
        self.bitcnt -= n;
        Some(v)
    }

    fn align(&mut self) {
        let drop = self.bitcnt % 8;
        self.bitbuf >>= drop;
        self.bitcnt -= drop;
    }

    fn finish_row(&mut self) -> core::result::Result<(), u8> {
        let cur = unsafe { &mut *core::ptr::addr_of_mut!(ROW_CUR) };
        let prev = unsafe { &mut *core::ptr::addr_of_mut!(ROW_PREV) };
        let stride = self.stride;
        let bpp = self.bpp;
        match self.filter {
            0 => {}
            1 => {
                let mut i = bpp;
                while i < stride {
                    cur[i] = cur[i].wrapping_add(cur[i - bpp]);
                    i += 1;
                }
            }
            2 => {
                let mut i = 0usize;
                while i < stride {
                    cur[i] = cur[i].wrapping_add(prev[i]);
                    i += 1;
                }
            }
            3 => {
                let mut i = 0usize;
                while i < stride {
                    let left = if i >= bpp { cur[i - bpp] as u32 } else { 0 };
                    let up = prev[i] as u32;
                    cur[i] = cur[i].wrapping_add(((left + up) / 2) as u8);
                    i += 1;
                }
            }
            4 => {
                let mut i = 0usize;
                while i < stride {
                    let left = if i >= bpp { cur[i - bpp] } else { 0 };
                    let up = prev[i];
                    let ul = if i >= bpp { prev[i - bpp] } else { 0 };
                    cur[i] = cur[i].wrapping_add(paeth(left, up, ul));
                    i += 1;
                }
            }
            _ => return Err(E_FILTER),
        }
        if self.row >= self.h {
            return Err(E_DATA);
        }
        let row_bytes = self.w * 4;
        let base = self.row * row_bytes;
        if base + row_bytes > self.out.len() {
            return Err(E_SIZE);
        }
        let mut x = 0usize;
        while x < self.w {
            let (r, g, b, a) = match self.color {
                0 => {
                    let v = cur[x];
                    (v, v, v, 255)
                }
                2 => {
                    let o = x * 3;
                    (cur[o], cur[o + 1], cur[o + 2], 255)
                }
                3 => {
                    let idx = cur[x] as usize;
                    if idx >= self.plte_n {
                        return Err(E_PALETTE);
                    }
                    let o = idx * 3;
                    (self.palette[o], self.palette[o + 1], self.palette[o + 2], 255)
                }
                4 => {
                    let o = x * 2;
                    (cur[o], cur[o], cur[o], cur[o + 1])
                }
                6 => {
                    let o = x * 4;
                    (cur[o], cur[o + 1], cur[o + 2], cur[o + 3])
                }
                _ => return Err(E_COLOR),
            };
            let o = base + x * 4;
            self.out[o] = r;
            self.out[o + 1] = g;
            self.out[o + 2] = b;
            self.out[o + 3] = a;
            x += 1;
        }
        prev[..stride].copy_from_slice(&cur[..stride]);
        self.row += 1;
        self.row_pos = 0;
        self.out_pos = base + row_bytes;
        Ok(())
    }

    fn put(&mut self, b: u8) -> core::result::Result<(), u8> {
        if self.hist >= self.raw_size {
            return Err(E_SIZE);
        }
        unsafe {
            let ring = &mut *core::ptr::addr_of_mut!(RING);
            ring[self.win_pos] = b;
        }
        self.win_pos += 1;
        if self.win_pos >= RING_LEN {
            self.win_pos = 0;
        }
        self.hist += 1;
        if self.row_pos == 0 {
            self.filter = b;
            self.row_pos = 1;
            return Ok(());
        }
        let idx = self.row_pos - 1;
        if idx >= self.stride {
            return Err(E_DATA);
        }
        unsafe {
            let cur = &mut *core::ptr::addr_of_mut!(ROW_CUR);
            cur[idx] = b;
        }
        self.row_pos += 1;
        if self.row_pos == self.stride + 1 {
            self.finish_row()?;
        }
        Ok(())
    }

    fn copy(&mut self, dist: usize, len: usize) -> core::result::Result<(), u8> {
        if dist == 0 || dist > self.hist {
            return Err(E_DATA);
        }
        let mut i = 0usize;
        while i < len {
            let at = (self.hist + RING_LEN - (dist % RING_LEN)) % RING_LEN;
            let b = unsafe { (*core::ptr::addr_of!(RING))[at] };
            self.put(b)?;
            i += 1;
        }
        Ok(())
    }
}

struct Huff {
    count: [u16; 16],
    symbol: [u16; 288],
}

impl Huff {
    fn build(lengths: &[u8]) -> Option<Huff> {
        let mut h = Huff {
            count: [0; 16],
            symbol: [0; 288],
        };
        for &l in lengths {
            if l > 15 {
                return None;
            }
            h.count[l as usize] += 1;
        }
        // Reject over-subscribed trees.  Incomplete trees are accepted: the
        // canonical decode below fails on a code that was never assigned.
        let mut left = 1i32;
        let mut len = 1usize;
        while len < 16 {
            left = (left << 1) - h.count[len] as i32;
            if left < 0 {
                return None;
            }
            len += 1;
        }
        let mut offs = [0u16; 16];
        let mut i = 2usize;
        while i < 16 {
            offs[i] = offs[i - 1] + h.count[i - 1];
            i += 1;
        }
        let mut sym = 0usize;
        for &l in lengths {
            if l != 0 {
                let slot = offs[l as usize] as usize;
                if slot >= h.symbol.len() {
                    return None;
                }
                h.symbol[slot] = sym as u16;
                offs[l as usize] += 1;
            }
            sym += 1;
        }
        Some(h)
    }

    fn decode(&self, z: &mut Z<'_>) -> Option<u16> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0i32;
        let mut len = 1usize;
        while len < 16 {
            code |= z.bits(1)? as i32;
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
            len += 1;
        }
        None
    }
}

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

fn fixed_trees() -> (Huff, Huff) {
    let mut lit = [0u8; 288];
    for i in 0..144 {
        lit[i] = 8;
    }
    for i in 144..256 {
        lit[i] = 9;
    }
    for i in 256..280 {
        lit[i] = 7;
    }
    for i in 280..288 {
        lit[i] = 8;
    }
    let dist = [5u8; 32];
    (
        Huff::build(&lit).unwrap_or(Huff {
            count: [0; 16],
            symbol: [0; 288],
        }),
        Huff::build(&dist).unwrap_or(Huff {
            count: [0; 16],
            symbol: [0; 288],
        }),
    )
}

fn dynamic_trees(z: &mut Z<'_>) -> Result<(Huff, Huff)> {
    let hlit = z.bits(5).ok_or(E_TRUNC)? as usize + 257;
    let hdist = z.bits(5).ok_or(E_TRUNC)? as usize + 1;
    let hclen = z.bits(4).ok_or(E_TRUNC)? as usize + 4;
    if hlit > 286 || hdist > 32 || hclen > 19 {
        return Err(E_HUFF);
    }
    let mut cl = [0u8; 19];
    for i in 0..hclen {
        cl[CL_ORDER[i]] = z.bits(3).ok_or(E_TRUNC)? as u8;
    }
    let clh = Huff::build(&cl).ok_or(E_HUFF)?;
    let mut lens = [0u8; 320];
    let total = hlit + hdist;
    let mut i = 0usize;
    while i < total {
        let sym = clh.decode(z).ok_or(E_HUFF)?;
        if sym <= 15 {
            lens[i] = sym as u8;
            i += 1;
            continue;
        }
        let (rep, value) = match sym {
            16 => {
                if i == 0 {
                    return Err(E_HUFF);
                }
                (3 + z.bits(2).ok_or(E_TRUNC)? as usize, lens[i - 1])
            }
            17 => (3 + z.bits(3).ok_or(E_TRUNC)? as usize, 0),
            18 => (11 + z.bits(7).ok_or(E_TRUNC)? as usize, 0),
            _ => return Err(E_HUFF),
        };
        if i + rep > total {
            return Err(E_HUFF);
        }
        for _ in 0..rep {
            lens[i] = value;
            i += 1;
        }
    }
    let lit = Huff::build(&lens[..hlit]).ok_or(E_HUFF)?;
    let dist = Huff::build(&lens[hlit..total]).ok_or(E_HUFF)?;
    Ok((lit, dist))
}

fn inflate_block(
    z: &mut Z<'_>,
    lit: &Huff,
    dist: &Huff,
) -> core::result::Result<(), u8> {
    loop {
        let sym = lit.decode(z).ok_or(E_HUFF)?;
        if sym < 256 {
            z.put(sym as u8)?;
            continue;
        }
        if sym == 256 {
            return Ok(());
        }
        if sym > 285 {
            return Err(E_HUFF);
        }
        let li = (sym - 257) as usize;
        let extra = LEN_EXTRA[li] as u32;
        let len = LEN_BASE[li] as usize + z.bits(extra).ok_or(E_TRUNC)? as usize;
        let ds = dist.decode(z).ok_or(E_HUFF)? as usize;
        if ds >= 30 {
            return Err(E_HUFF);
        }
        let dextra = DIST_EXTRA[ds] as u32;
        let distance = DIST_BASE[ds] as usize + z.bits(dextra).ok_or(E_TRUNC)? as usize;
        z.copy(distance, len)?;
    }
}

fn inflate_stream(z: &mut Z<'_>) -> core::result::Result<(), u8> {
    let cmf = z.raw_byte().ok_or(E_TRUNC)?;
    let flg = z.raw_byte().ok_or(E_TRUNC)?;
    if cmf & 0x0f != 8 || cmf >> 4 > 7 {
        return Err(E_ZLIB);
    }
    if ((cmf as u32) << 8 | flg as u32) % 31 != 0 {
        return Err(E_ZLIB);
    }
    if flg & 0x20 != 0 {
        return Err(E_ZLIB); // preset dictionary is not supported
    }
    let mut final_block = false;
    while !final_block {
        final_block = z.bits(1).ok_or(E_TRUNC)? != 0;
        let kind = z.bits(2).ok_or(E_TRUNC)?;
        match kind {
            0 => {
                z.align();
                let len = z.bits(16).ok_or(E_TRUNC)? as usize;
                let nlen = z.bits(16).ok_or(E_TRUNC)? as usize;
                if (len ^ 0xffff) != nlen {
                    return Err(E_ZLIB);
                }
                let mut i = 0usize;
                while i < len {
                    let b = z.raw_byte().ok_or(E_TRUNC)?;
                    z.put(b)?;
                    i += 1;
                }
            }
            1 => {
                let (lit, dist) = fixed_trees();
                inflate_block(z, &lit, &dist)?;
            }
            2 => {
                let (lit, dist) = dynamic_trees(z)?;
                inflate_block(z, &lit, &dist)?;
            }
            _ => return Err(E_ZLIB),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// filters and RGBA expansion
// ---------------------------------------------------------------------------

static mut ROW_CUR: [u8; MAX_ROW] = [0; MAX_ROW];
static mut ROW_PREV: [u8; MAX_ROW] = [0; MAX_ROW];
const RING_LEN: usize = 32768;
static mut RING: [u8; RING_LEN] = [0; RING_LEN];

#[inline]
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i32 + b as i32 - c as i32;
    let pa = (p - a as i32).abs();
    let pb = (p - b as i32).abs();
    let pc = (p - c as i32).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

// ---------------------------------------------------------------------------
// public decode
// ---------------------------------------------------------------------------

/// Decode a complete PNG into RGBA8.
///
/// `out` must be at least `width*height*4` long.  On success the first
/// `width*height*4` bytes hold RGBA8 pixels.
pub fn decode(d: &[u8], out: &mut [u8]) -> Result<Info> {
    let m = parse_meta(d)?;
    let need = m.rgba_size();
    if out.len() < need {
        return Err(E_SIZE);
    }
    let mut segs = [(0usize, 0usize); MAX_IDAT_CHUNKS];
    let mut nsegs = 0usize;
    let mut compressed = 0usize;
    let mut palette = [0u8; 768];
    let mut plte_n = 0usize;
    let mut saw_plte = false;
    let mut saw_idat = false;
    let mut idat_closed = false;
    let mut ended = false;
    let mut pos = 8usize;
    loop {
        if pos == d.len() {
            break;
        }
        let (len, typ, at) = chunk_bounds(d, pos)?;
        pos = at + len + 4;
        if &typ == b"IHDR" {
            if at != 16 || len != 13 {
                return Err(E_IHDR);
            }
        } else if &typ == b"PLTE" {
            if saw_plte || saw_idat || !valid_plte(len) {
                return Err(E_PALETTE);
            }
            saw_plte = true;
            palette[..len].copy_from_slice(&d[at..at + len]);
            plte_n = len / 3;
        } else if &typ == b"IDAT" {
            if idat_closed {
                return Err(E_IDAT);
            }
            if m.color == 3 && !saw_plte {
                return Err(E_PALETTE);
            }
            if len > 0 {
                if nsegs >= MAX_IDAT_CHUNKS {
                    return Err(E_IDAT);
                }
                compressed = compressed.checked_add(len).ok_or(E_SIZE)?;
                if compressed > MAX_COMPRESSED {
                    return Err(E_SIZE);
                }
                segs[nsegs] = (at, len);
                nsegs += 1;
            }
            saw_idat = true;
        } else if &typ == b"IEND" {
            ended = true;
            break;
        } else {
            if saw_idat {
                idat_closed = true;
            }
            if typ[0] & 0x20 == 0 {
                return Err(E_CHUNK);
            }
        }
    }
    if !ended {
        return Err(E_TRUNC);
    }
    if !saw_idat || nsegs == 0 {
        return Err(E_IDAT);
    }
    let raw = m.raw_size();
    let stride = m.stride();
    unsafe {
        let prev = &mut *core::ptr::addr_of_mut!(ROW_PREV);
        prev[..stride].fill(0);
    }
    let mut z = Z::new(d, &segs[..nsegs], out, raw, m, &palette, plte_n);
    inflate_stream(&mut z)?;
    if z.row != m.h as usize || z.row_pos != 0 {
        return Err(E_TRUNC);
    }
    if z.out_pos != m.rgba_size() {
        return Err(E_SIZE);
    }
    Ok(Info {
        width: m.w,
        height: m.h,
    })
}
