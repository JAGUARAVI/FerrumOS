//! Clean-room BLAKE2b (RFC 7693), unkeyed, 1..=64 byte digests.
//!
//! Written for FerrumOS from the RFC 7693 specification.  No GPL, OpenSSL or
//! third-party crate code is used.  The only caller in this tree is Argon2id,
//! which needs BLAKE2b-512 and the variable-length `H'` construction.
//!
//! This is a straightforward portable implementation.  It does not use SIMD
//! and makes no timing guarantees beyond avoiding data-dependent branches on
//! secret tag bytes (the Argon2 tag comparison lives in `ct`).  BLAKE2b itself
//! has no secret-dependent table lookups here.

/// BLAKE2b initialisation vector (same constants as SHA-512).
const IV: [u64; 8] = [
    0x6a09_e667_f3bc_c908,
    0xbb67_ae85_84ca_a73b,
    0x3c6e_f372_fe94_f82b,
    0xa54f_f53a_5f1d_36f1,
    0x510e_527f_ade6_82d1,
    0x9b05_688c_2b3e_6c1f,
    0x1f83_d9ab_fb41_bd6b,
    0x5be0_cd19_137e_2179,
];

/// RFC 7693 message schedule (10 rows; rounds 10 and 11 reuse rows 0 and 1).
const SIGMA: [[usize; 16]; 10] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];

/// Minimum digest length accepted by this API.
pub const MIN_OUT: usize = 1;
/// Maximum BLAKE2b digest length.
pub const MAX_OUT: usize = 64;
/// BLAKE2b block size.
pub const BLOCK_LEN: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Digest length must be 1..=64 bytes.
    OutputLength,
}

/// Streaming BLAKE2b state for one unkeyed digest.
#[derive(Clone)]
pub struct Blake2b {
    h: [u64; 8],
    t0: u64,
    t1: u64,
    buf: [u8; BLOCK_LEN],
    buflen: usize,
    outlen: usize,
}

impl Blake2b {
    /// Create a new unkeyed BLAKE2b state.
    pub fn new(outlen: usize) -> Result<Self, Error> {
        if !(MIN_OUT..=MAX_OUT).contains(&outlen) {
            return Err(Error::OutputLength);
        }
        let mut h = IV;
        // Parameter block for sequential, unkeyed hashing: digest_length,
        // key_length=0, fanout=1, depth=1, leaf_length=0, node_offset=0,
        // node_depth=0, inner_length=0.  Its first word is
        // 0x01010000 ^ (key_length << 8) ^ digest_length.
        h[0] ^= 0x0101_0000 ^ outlen as u64;
        Ok(Self {
            h,
            t0: 0,
            t1: 0,
            buf: [0u8; BLOCK_LEN],
            buflen: 0,
            outlen,
        })
    }

    /// Absorb input bytes.
    pub fn update(&mut self, mut input: &[u8]) {
        while !input.is_empty() {
            if self.buflen == BLOCK_LEN {
                // Only compress a full buffer when more input follows; the
                // final block must stay in `buf` for the last-block flag.
                self.increment(BLOCK_LEN as u64);
                self.compress(false);
                self.buflen = 0;
            }
            let take = (BLOCK_LEN - self.buflen).min(input.len());
            self.buf[self.buflen..self.buflen + take].copy_from_slice(&input[..take]);
            self.buflen += take;
            input = &input[take..];
        }
    }

    // The byte counter is charged exactly once per compressed block: 128 for
    // every non-final block and `buflen` for the final (possibly short) block.
    fn increment(&mut self, n: u64) {
        let (lo, carry) = self.t0.overflowing_add(n);
        self.t0 = lo;
        if carry {
            self.t1 = self.t1.wrapping_add(1);
        }
    }

    fn compress(&mut self, last: bool) {
        let mut m = [0u64; 16];
        for (i, word) in m.iter_mut().enumerate() {
            let mut b = [0u8; 8];
            b.copy_from_slice(&self.buf[i * 8..i * 8 + 8]);
            *word = u64::from_le_bytes(b);
        }
        let mut v = [0u64; 16];
        v[..8].copy_from_slice(&self.h);
        v[8..].copy_from_slice(&IV);
        v[12] ^= self.t0;
        v[13] ^= self.t1;
        if last {
            v[14] = !v[14];
        }
        for round in 0..12 {
            let s = &SIGMA[round % 10];
            g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
            g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
            g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
            g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
            g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
            g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
            g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
            g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
        }
        for i in 0..8 {
            self.h[i] ^= v[i] ^ v[i + 8];
        }
    }

    /// Finish the digest.  `out.len()` must equal the length given to `new`.
    pub fn finalize(mut self, out: &mut [u8]) -> Result<(), Error> {
        if out.len() != self.outlen {
            return Err(Error::OutputLength);
        }
        self.increment(self.buflen as u64);
        for b in self.buf[self.buflen..].iter_mut() {
            *b = 0;
        }
        self.compress(true);
        let mut full = [0u8; MAX_OUT];
        for (i, word) in self.h.iter().enumerate() {
            full[i * 8..i * 8 + 8].copy_from_slice(&word.to_le_bytes());
        }
        out.copy_from_slice(&full[..self.outlen]);
        crate::auth::ct::wipe_bytes(&mut full);
        crate::auth::ct::wipe_bytes(&mut self.buf);
        Ok(())
    }
}

#[inline(always)]
fn g(v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize, x: u64, y: u64) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(32);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(24);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(63);
}

/// One-shot unkeyed BLAKE2b.
pub fn hash(out: &mut [u8], input: &[u8]) -> Result<(), Error> {
    let mut st = Blake2b::new(out.len())?;
    st.update(input);
    st.finalize(out)
}
