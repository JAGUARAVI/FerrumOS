//! CRC32C (Castagnoli), reflected polynomial 0x82F63B78.
//!
//! The superblock checksum uses the fixed initial register `0xFFFFFFFF`.
//! Every other checksummed object uses the volume's `checksum_seed` as the
//! initial register. Both use final XOR `0xFFFFFFFF`.

pub const CRC32C_POLY_REFLECTED: u32 = 0x82F6_3B78;
pub const CRC32C_SEED: u32 = 0xFFFF_FFFF;

/// Raw update with an explicit initial register (no final XOR).
///
/// A 256-entry reflected lookup table keeps the host 64 MiB workloads and fsck
/// from being dominated by the bit loop. It is a `const fn` table, so the core
/// remains `no_std` and dependency-free.
const fn make_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            let mask = 0u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (CRC32C_POLY_REFLECTED & mask);
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = make_table();

pub fn crc32c_update_raw(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc = (crc >> 8) ^ CRC_TABLE[((crc ^ byte as u32) & 0xff) as usize];
    }
    crc
}

/// Standard CRC32C (init 0xFFFFFFFF, xorout 0xFFFFFFFF).
pub fn crc32c(data: &[u8]) -> u32 {
    crc32c_update_raw(CRC32C_SEED, data) ^ CRC32C_SEED
}

/// Volume-seeded CRC32C. `crc32c_seeded(0xFFFFFFFF, data) == crc32c(data)`.
pub fn crc32c_seeded(seed: u32, data: &[u8]) -> u32 {
    crc32c_update_raw(seed, data) ^ CRC32C_SEED
}

/// CRC32C of `data` with `[zero_off, zero_off + zero_len)` treated as zero
/// bytes, without copying the whole block.
///
/// The B-tree node codec used to checksum `let mut tmp = *buf; tmp[off..].fill(0)`,
/// which costs a full 4 KiB stack copy in every `parse_seeded` frame.  CRC32C
/// is a streaming update, so feeding the three segments separately is
/// bit-identical and leaves the large stack buffer to the caller's block read
/// alone.  `zero_off + zero_len` must be inside `data`.
pub fn crc32c_zeroed(data: &[u8], zero_off: usize, zero_len: usize) -> u32 {
    crc32c_seeded_zeroed(CRC32C_SEED, data, zero_off, zero_len)
}

pub fn crc32c_seeded_zeroed(seed: u32, data: &[u8], zero_off: usize, zero_len: usize) -> u32 {
    debug_assert!(zero_off <= data.len());
    debug_assert!(zero_len <= data.len() - zero_off);
    let mut crc = crc32c_update_raw(seed, &data[..zero_off]);
    let zeros = [0u8; 4];
    let mut left = zero_len;
    while left > 0 {
        let n = left.min(zeros.len());
        crc = crc32c_update_raw(crc, &zeros[..n]);
        left -= n;
    }
    crc = crc32c_update_raw(crc, &data[zero_off + zero_len..]);
    crc ^ CRC32C_SEED
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_vector() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(b""), 0x0000_0000);
        assert_eq!(crc32c_seeded(0xFFFF_FFFF, b"123456789"), 0xE306_9283);
    }

    #[test]
    fn seed_changes_result() {
        let a = crc32c_seeded(0xFFFF_FFFF, b"ferrum");
        let b = crc32c_seeded(0, b"ferrum");
        assert_ne!(a, b);
    }

    #[test]
    fn zeroed_range_matches_copy() {
        let mut data = [0u8; 4096];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37).wrapping_add(9);
        }
        let mut copy = data;
        copy[32..36].fill(0);
        for seed in [0u32, 1, 0xFFFF_FFFF, 0x1234_5678] {
            assert_eq!(
                crc32c_seeded_zeroed(seed, &data, 32, 4),
                crc32c_seeded(seed, &copy)
            );
        }
        // A zero-length replacement is a normal CRC.
        assert_eq!(
            crc32c_seeded_zeroed(7, &data, 100, 0),
            crc32c_seeded(7, &data)
        );
    }
}
