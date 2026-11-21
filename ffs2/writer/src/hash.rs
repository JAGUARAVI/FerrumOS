//! Deterministic file-data patterns and a small content hash.
//!
//! Timestamps are zero throughout the host writer so two runs with identical
//! commands produce identical images. Pattern data is generated from a seed and
//! the absolute byte offset, which lets the CLI write 64 MiB without embedding
//! it in the script.

/// FNV-1a 64 over a byte slice. Used only for model comparison, not on disk.
pub fn fnv1a(data: &[u8]) -> u64 {
    let mut h: u64 = 0xCBF2_9CE4_8422_2325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hash64(pub u64);

impl Hash64 {
    pub fn new() -> Self {
        Self(0xCBF2_9CE4_8422_2325)
    }

    pub fn write(&mut self, data: &[u8]) {
        for &b in data {
            self.0 ^= b as u64;
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01B3);
        }
    }

    pub fn finish(self) -> u64 {
        self.0
    }
}

impl Default for Hash64 {
    fn default() -> Self {
        Self::new()
    }
}

/// `byte[i] = (i * 31 + seed) & 0xff`, matching the mkfs fixture shape.
pub fn pattern_byte(index: u64, seed: u8) -> u8 {
    (index.wrapping_mul(31).wrapping_add(seed as u64) & 0xff) as u8
}

pub fn fill_pattern(buf: &mut [u8], offset: u64, seed: u8) {
    for (i, b) in buf.iter_mut().enumerate() {
        *b = pattern_byte(offset + i as u64, seed);
    }
}

pub fn pattern_vec(len: usize, offset: u64, seed: u8) -> Vec<u8> {
    let mut v = vec![0u8; len];
    fill_pattern(&mut v, offset, seed);
    v
}
