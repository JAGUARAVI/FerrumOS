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
}
