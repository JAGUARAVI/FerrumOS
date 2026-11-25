//! Clean-room Argon2id v1.3 (RFC 9106) with caller-provided memory.
//!
//! The implementation follows RFC 9106 directly: BLAKE2b for H and H', the
//! 1024-byte block compression function G, slice-wise lane filling, the
//! data-independent addressing mode for the first half of pass 0 (Argon2id),
//! and the version 0x13 XOR rule for later passes.
//!
//! Deliberate limits:
//! * Only Argon2id is exposed.  Argon2d/Argon2i are not needed for shadow.
//! * No allocation: the caller supplies a `&mut [u64]` work area of
//!   `blocks(m,p) * 128` words.  A freestanding program obtains it with the
//!   native `mmap` syscall; host tests use a `Vec`.
//! * No threading.  Lanes are filled slice-by-slice in one thread, which is
//!   the same result as the reference single-threaded fill.
//! * No SIMD and no constant-time claim for Argon2's own memory indexing
//!   (Argon2 is memory-hard, not a side-channel-free primitive).
//!
//! Cost policy for FerrumOS shadow (recorded, not hidden):
//! * RFC 9106 second recommended profile: Argon2id m=64 MiB, t=3, p=1.
//! * Current native userland cannot allocate 64 MiB in one mapping: the
//!   anonymous mmap window is about 32 MiB.  The in-guest test profile is
//!   therefore m=31744 KiB (31 MiB), t=3, p=1, 16-byte salt, 32-byte tag.
//!   The PHC parser accepts larger m when a future kernel mapping permits it.
//! * BLAKE2b/Argon2 code was written from RFC 7693 / RFC 9106.

use crate::auth::blake2b;
use crate::auth::ct;

/// Argon2 version 1.3 (`0x13`), encoded in PHC as `v=19`.
pub const VERSION: u32 = 0x13;
/// Argon2 type number for Argon2id.
pub const TYPE_ID: u32 = 2;

pub const MIN_M_KIB: u32 = 8;
pub const MAX_M_KIB: u32 = 256 * 1024;
pub const MAX_T: u32 = 32;
pub const MAX_P: u32 = 8;
pub const MIN_OUT: usize = 4;
pub const MAX_OUT: usize = 64;
pub const MIN_SALT: usize = 8;
pub const MAX_SALT: usize = 64;

/// RFC 9106 second recommended profile (64 MiB, 3 passes, 1 lane).
pub const RECOMMENDED_M_KIB: u32 = 64 * 1024;
pub const RECOMMENDED_T: u32 = 3;
pub const RECOMMENDED_P: u32 = 1;

/// Test/guest profile: 31 MiB fits inside the current ~32 MiB native mmap
/// window (which starts one page below the 32 MiB mark and ends one page below
/// the vDSO reservation).  31 MiB is a multiple of 4*p for p=1.
pub const GUEST_M_KIB: u32 = 31 * 1024;
pub const GUEST_T: u32 = 3;
pub const GUEST_P: u32 = 1;

/// A 1024-byte Argon2 block.
pub type Block = [u64; 128];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// Requested memory in KiB.
    pub m_kib: u32,
    /// Number of passes.
    pub t: u32,
    /// Lanes (parallelism).
    pub p: u32,
}

impl Config {
    pub const fn new(m_kib: u32, t: u32, p: u32) -> Self {
        Self { m_kib, t, p }
    }

    /// Validate the RFC 9106 numeric constraints used by this implementation.
    pub fn validate(&self) -> Result<(), Error> {
        if self.p == 0 || self.p > MAX_P {
            return Err(Error::Parallelism);
        }
        if self.t == 0 || self.t > MAX_T {
            return Err(Error::Passes);
        }
        if self.m_kib < 8 * self.p || self.m_kib > MAX_M_KIB {
            return Err(Error::Memory);
        }
        Ok(())
    }

    /// Actual block count `m' = 4*p*floor(m/(4p))`.
    pub fn blocks(&self) -> Result<usize, Error> {
        self.validate()?;
        let quantum = 4 * self.p;
        let m = (self.m_kib / quantum) * quantum;
        if m == 0 {
            return Err(Error::Memory);
        }
        Ok(m as usize)
    }

    /// Work-area size in 64-bit words.
    pub fn work_words(&self) -> Result<usize, Error> {
        Ok(self.blocks()? * 128)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Memory,
    Passes,
    Parallelism,
    Output,
    Salt,
    InputTooLong,
    WorkTooSmall,
    Internal,
}

fn internal(_: blake2b::Error) -> Error {
    Error::Internal
}

/// BLAKE2b variable-length hash H' from RFC 9106 section 3.3.
fn long_hash(out: &mut [u8], input: &[u8]) -> Result<(), Error> {
    // H' is used for 1024-byte initial blocks and for the final tag.  Only the
    // 64-byte BLAKE2b state itself is limited; H' output is not.
    if out.is_empty() || out.len() > u32::MAX as usize {
        return Err(Error::Output);
    }
    let len = out.len();
    let len_le = (len as u32).to_le_bytes();
    if len <= 64 {
        let mut st = blake2b::Blake2b::new(len).map_err(internal)?;
        st.update(&len_le);
        st.update(input);
        return st.finalize(out).map_err(internal);
    }

    let mut v = [0u8; 64];
    let mut st = blake2b::Blake2b::new(64).map_err(internal)?;
    st.update(&len_le);
    st.update(input);
    st.finalize(&mut v).map_err(internal)?;
    out[..32].copy_from_slice(&v[..32]);
    let mut pos = 32usize;
    while len - pos > 64 {
        let mut next = [0u8; 64];
        blake2b::hash(&mut next, &v).map_err(internal)?;
        v = next;
        out[pos..pos + 32].copy_from_slice(&v[..32]);
        pos += 32;
    }
    let tail = len - pos;
    let mut last = [0u8; 64];
    blake2b::hash(&mut last[..tail], &v).map_err(internal)?;
    out[pos..].copy_from_slice(&last[..tail]);
    ct::wipe_bytes(&mut v);
    ct::wipe_bytes(&mut last);
    Ok(())
}

/// Compute the 64-byte pre-hashing digest H0 (RFC 9106 figure 1).
///
/// Public so host tests can pin the RFC's `Pre-hashing digest` line before
/// debugging a full tag.  It is not a password hash by itself.
pub fn initial_hash(
    password: &[u8],
    salt: &[u8],
    secret: &[u8],
    ad: &[u8],
    out_len: usize,
    cfg: Config,
    out: &mut [u8; 64],
) -> Result<(), Error> {
    cfg.validate()?;
    if out_len < MIN_OUT || out_len > MAX_OUT {
        return Err(Error::Output);
    }
    if salt.len() < MIN_SALT || salt.len() > MAX_SALT {
        return Err(Error::Salt);
    }
    if password.len() > u32::MAX as usize
        || salt.len() > u32::MAX as usize
        || secret.len() > u32::MAX as usize
        || ad.len() > u32::MAX as usize
    {
        return Err(Error::InputTooLong);
    }
    let mut st = blake2b::Blake2b::new(64).map_err(internal)?;
    st.update(&cfg.p.to_le_bytes());
    st.update(&(out_len as u32).to_le_bytes());
    st.update(&cfg.m_kib.to_le_bytes());
    st.update(&cfg.t.to_le_bytes());
    st.update(&VERSION.to_le_bytes());
    st.update(&TYPE_ID.to_le_bytes());
    st.update(&(password.len() as u32).to_le_bytes());
    st.update(password);
    st.update(&(salt.len() as u32).to_le_bytes());
    st.update(salt);
    st.update(&(secret.len() as u32).to_le_bytes());
    st.update(secret);
    st.update(&(ad.len() as u32).to_le_bytes());
    st.update(ad);
    st.finalize(out).map_err(internal)
}

/// Argon2id v1.3.
///
/// `out` is the tag (4..=64 bytes); `salt` must be 8..=64 bytes.  `secret` and
/// `ad` are optional RFC 9106 inputs (empty for password hashing).  `memory`
/// must hold at least `cfg.work_words()` u64 words.  The work area is left
/// dirty; callers that care should call [`wipe_work`] after verification.
pub fn argon2id(
    out: &mut [u8],
    password: &[u8],
    salt: &[u8],
    secret: &[u8],
    ad: &[u8],
    cfg: Config,
    memory: &mut [u64],
) -> Result<(), Error> {
    cfg.validate()?;
    if out.len() < MIN_OUT || out.len() > MAX_OUT {
        return Err(Error::Output);
    }
    if salt.len() < MIN_SALT || salt.len() > MAX_SALT {
        return Err(Error::Salt);
    }
    let blocks = cfg.blocks()?;
    let words = blocks * 128;
    if memory.len() < words {
        return Err(Error::WorkTooSmall);
    }
    let memory = &mut memory[..words];
    let lanes = cfg.p as usize;
    let lane_len = blocks / lanes;
    let seg_len = lane_len / 4;

    let mut h0 = [0u8; 64];
    initial_hash(password, salt, secret, ad, out.len(), cfg, &mut h0)?;

    // B[i][0] and B[i][1] for every lane.
    let mut seed = [0u8; 72];
    seed[..64].copy_from_slice(&h0);
    let mut block_bytes = [0u8; 1024];
    for lane in 0..lanes {
        for idx in 0..2u32 {
            seed[64..68].copy_from_slice(&idx.to_le_bytes());
            seed[68..72].copy_from_slice(&(lane as u32).to_le_bytes());
            long_hash(&mut block_bytes, &seed)?;
            load_block(memory, lane * lane_len + idx as usize, &block_bytes);
        }
    }
    ct::wipe_bytes(&mut seed);
    ct::wipe_bytes(&mut block_bytes);

    for pass in 0..cfg.t as usize {
        for slice in 0..4usize {
            for lane in 0..lanes {
                // Argon2id: data-independent for pass 0, slices 0 and 1.
                let independent = pass == 0 && slice < 2;
                let mut addr = Address::new(
                    pass as u64,
                    lane,
                    slice,
                    blocks as u32,
                    cfg.t,
                    TYPE_ID,
                );
                let start = if pass == 0 && slice == 0 { 2 } else { 0 };
                if independent && start == 2 {
                    // The reference generates the first address block before
                    // entering the loop because index 2 is not a multiple of
                    // 128.  Without this, indices 2..127 would be undefined.
                    addr.next();
                }
                for index in start..seg_len {
                    let curr = lane * lane_len + slice * seg_len + index;
                    let prev = if curr % lane_len == 0 {
                        curr + lane_len - 1
                    } else {
                        curr - 1
                    };
                    let pseudo = if independent {
                        if index % 128 == 0 {
                            addr.next();
                        }
                        addr.block[index % 128]
                    } else {
                        memory[prev * 128]
                    };
                    let j1 = pseudo as u32;
                    let ref_lane = if pass == 0 && slice == 0 {
                        lane
                    } else {
                        ((pseudo >> 32) as u32 % cfg.p) as usize
                    };
                    let ref_index =
                        index_alpha(pass, slice, index, seg_len, lane_len, j1, ref_lane == lane);
                    let ref_block = ref_lane * lane_len + ref_index;
                    fill_mem(
                        memory,
                        prev * 128,
                        ref_block * 128,
                        curr * 128,
                        pass != 0,
                    );
                }
            }
        }
    }

    // C = B[0][q-1] XOR ... XOR B[p-1][q-1].
    let mut final_block = [0u64; 128];
    let first_last = (lane_len - 1) * 128;
    final_block.copy_from_slice(&memory[first_last..first_last + 128]);
    for lane in 1..lanes {
        let off = lane * lane_len + lane_len - 1;
        for i in 0..128 {
            final_block[i] ^= memory[off * 128 + i];
        }
    }
    let mut final_bytes = [0u8; 1024];
    store_block(&final_block, &mut final_bytes);
    long_hash(out, &final_bytes)?;
    ct::wipe_words(&mut final_block);
    ct::wipe_bytes(&mut final_bytes);
    ct::wipe_bytes(&mut h0);
    Ok(())
}

/// Best-effort wipe of the Argon2 work area after a verify/hash.
pub fn wipe_work(memory: &mut [u64]) {
    ct::wipe_words(memory);
}

fn load_block(memory: &mut [u64], block_index: usize, bytes: &[u8; 1024]) {
    let base = block_index * 128;
    for i in 0..128 {
        let mut b = [0u8; 8];
        b.copy_from_slice(&bytes[i * 8..i * 8 + 8]);
        memory[base + i] = u64::from_le_bytes(b);
    }
}

fn store_block(block: &[u64; 128], bytes: &mut [u8; 1024]) {
    for i in 0..128 {
        bytes[i * 8..i * 8 + 8].copy_from_slice(&block[i].to_le_bytes());
    }
}

#[inline(always)]
fn fbla(x: u64, y: u64) -> u64 {
    let m = 0xffff_ffffu64;
    x.wrapping_add(y)
        .wrapping_add((x & m).wrapping_mul(y & m).wrapping_mul(2))
}

#[inline(always)]
fn gb(v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize) {
    v[a] = fbla(v[a], v[b]);
    v[d] = (v[d] ^ v[a]).rotate_right(32);
    v[c] = fbla(v[c], v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(24);
    v[a] = fbla(v[a], v[b]);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = fbla(v[c], v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(63);
}

/// BLAKE2b round without message words, as used by Argon2's P.
#[inline(always)]
fn round(v: &mut [u64; 16]) {
    gb(v, 0, 4, 8, 12);
    gb(v, 1, 5, 9, 13);
    gb(v, 2, 6, 10, 14);
    gb(v, 3, 7, 11, 15);
    gb(v, 0, 5, 10, 15);
    gb(v, 1, 6, 11, 12);
    gb(v, 2, 7, 8, 13);
    gb(v, 3, 4, 9, 14);
}

fn permute(block: &mut [u64; 128]) {
    let mut v = [0u64; 16];
    // Rows of 16 words.
    for row in 0..8 {
        let off = row * 16;
        v.copy_from_slice(&block[off..off + 16]);
        round(&mut v);
        block[off..off + 16].copy_from_slice(&v);
    }
    // Columns: words (2*i, 2*i+1, 2*i+16, 2*i+17, ...).
    for col in 0..8 {
        for pair in 0..8 {
            v[pair * 2] = block[col * 2 + pair * 16];
            v[pair * 2 + 1] = block[col * 2 + pair * 16 + 1];
        }
        round(&mut v);
        for pair in 0..8 {
            block[col * 2 + pair * 16] = v[pair * 2];
            block[col * 2 + pair * 16 + 1] = v[pair * 2 + 1];
        }
    }
}

/// G(X, Y): compress two blocks, optionally XORing the old destination
/// (version 1.3, passes 1+).
fn fill_mem(memory: &mut [u64], prev: usize, reference: usize, curr: usize, with_xor: bool) {
    let mut r = [0u64; 128];
    let mut tmp = [0u64; 128];
    for i in 0..128 {
        r[i] = memory[prev + i] ^ memory[reference + i];
    }
    if with_xor {
        for i in 0..128 {
            tmp[i] = r[i] ^ memory[curr + i];
        }
    } else {
        tmp.copy_from_slice(&r);
    }
    permute(&mut r);
    for i in 0..128 {
        memory[curr + i] = tmp[i] ^ r[i];
    }
}

/// Block-to-block G used by the Argon2i address generator.
fn fill_blocks(prev: &Block, reference: &Block, next: &mut Block, with_xor: bool) {
    let mut r = [0u64; 128];
    let mut tmp = [0u64; 128];
    for i in 0..128 {
        r[i] = prev[i] ^ reference[i];
    }
    if with_xor {
        for i in 0..128 {
            tmp[i] = r[i] ^ next[i];
        }
    } else {
        tmp.copy_from_slice(&r);
    }
    permute(&mut r);
    for i in 0..128 {
        next[i] = tmp[i] ^ r[i];
    }
}

struct Address {
    input: Block,
    block: Block,
}

impl Address {
    fn new(pass: u64, lane: usize, slice: usize, blocks: u32, passes: u32, ty: u32) -> Self {
        let mut input = [0u64; 128];
        input[0] = pass;
        input[1] = lane as u64;
        input[2] = slice as u64;
        input[3] = blocks as u64;
        input[4] = passes as u64;
        input[5] = ty as u64;
        Self {
            input,
            block: [0u64; 128],
        }
    }

    fn next(&mut self) {
        self.input[6] = self.input[6].wrapping_add(1);
        let zero = [0u64; 128];
        fill_blocks(&zero, &self.input, &mut self.block, false);
        let first = self.block;
        fill_blocks(&zero, &first, &mut self.block, false);
    }
}

/// Reference block index mapping (RFC 9106 section 3.4.2, reference
/// `index_alpha`).
fn index_alpha(
    pass: usize,
    slice: usize,
    index: usize,
    seg_len: usize,
    lane_len: usize,
    pseudo_rand: u32,
    same_lane: bool,
) -> usize {
    let area: i64 = if pass == 0 {
        if slice == 0 {
            index as i64 - 1
        } else if same_lane {
            (slice * seg_len + index - 1) as i64
        } else {
            (slice * seg_len) as i64 + if index == 0 { -1 } else { 0 }
        }
    } else if same_lane {
        (lane_len - seg_len + index - 1) as i64
    } else {
        (lane_len - seg_len) as i64 + if index == 0 { -1 } else { 0 }
    };
    // The caller never invokes this with an empty reference set, but fail
    // closed instead of underflowing if a future caller violates that.
    if area <= 0 {
        return 0;
    }
    let area = area as u64;
    let mut rel = pseudo_rand as u64;
    rel = (rel * rel) >> 32;
    let z = area - 1 - ((area * rel) >> 32);
    let start = if pass == 0 {
        0
    } else if slice == 3 {
        0
    } else {
        (slice + 1) * seg_len
    };
    ((start as u64 + z) % lane_len as u64) as usize
}
