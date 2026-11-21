//! Embedded initrd container: optional LZ4 decompression + CRC-32C.
//!
//! `build/initrd.img` is normally a v2 container (see docs/INITRD_FORMAT.md):
//!
//! ```text
//! u64 magic = "FINITRD2"    u32 version = 2    u32 flags = 0 (LZ4)
//! u64 raw_size              u64 enc_size       u32 crc32c     u32 reserved
//! u8  lz4_block[enc_size]
//! ```
//!
//! The decompressed bytes are a v1 archive parsed by `vfs::init`.  A plain
//! v1 archive ("FERRINIT" at offset 0) is still accepted and used in place,
//! so an old uncompressed image boots without recompression.
//!
//! The decompressed image is allocated once from the PMM as a physically
//! contiguous run and deliberately retained for the kernel lifetime: VFS
//! file nodes point directly into it.  It is never handed back to the PMM.

use crate::pmm;

const ARCHIVE_MAGIC: u64 = 0x5449_4E49_5252_4546; // "FERRINIT"
const CONTAINER_MAGIC: u64 = 0x3244_5254_494E_4946; // "FINITRD2"
const HEADER_LEN: usize = 40;
const CONTAINER_VERSION: u32 = 2;
const FLAG_LZ4: u32 = 0;
/// Must match `MAX_RAW` in tools/mkinitrd.py and `alloc_contig`'s 4096-page
/// limit.  The current archive is ~1.38 MiB, so this leaves plenty of room.
const MAX_RAW: usize = 16 * 1024 * 1024;
/// LZ4 worst case is n + n/255 + 16.
const MAX_ENCODED: usize = MAX_RAW + MAX_RAW / 255 + 64;

static EMBEDDED: &[u8] =
    include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../build/initrd.img"));

#[derive(Clone, Copy)]
pub struct Stats {
    pub compressed: bool,
    pub stored_len: usize,
    pub raw_len: usize,
    pub crc32c: u32,
}

static mut CACHED: Option<(&'static [u8], Stats)> = None;

pub fn stats() -> Option<Stats> {
    unsafe { CACHED.map(|(_, stats)| stats) }
}

fn read_u32(data: &[u8], off: usize) -> Option<u32> {
    if off.checked_add(4)? > data.len() {
        return None;
    }
    Some(u32::from_le_bytes(data[off..off + 4].try_into().ok()?))
}

fn read_u64(data: &[u8], off: usize) -> Option<u64> {
    if off.checked_add(8)? > data.len() {
        return None;
    }
    Some(u64::from_le_bytes(data[off..off + 8].try_into().ok()?))
}

/// Return the initrd archive, decompressing the embedded container at most
/// once.  The returned slice lives for the kernel lifetime.
pub fn image() -> Result<&'static [u8], &'static str> {
    if let Some((image, _)) = unsafe { CACHED } {
        return Ok(image);
    }
    if EMBEDDED.len() < 8 {
        return Err("initrd too small");
    }
    let magic = read_u64(EMBEDDED, 0).ok_or("initrd truncated")?;
    if magic == ARCHIVE_MAGIC {
        let stats = Stats {
            compressed: false,
            stored_len: EMBEDDED.len(),
            raw_len: EMBEDDED.len(),
            crc32c: 0,
        };
        unsafe {
            CACHED = Some((EMBEDDED, stats));
        }
        return Ok(EMBEDDED);
    }
    if magic != CONTAINER_MAGIC {
        return Err("bad initrd magic");
    }
    if EMBEDDED.len() < HEADER_LEN {
        return Err("initrd container truncated");
    }
    let version = read_u32(EMBEDDED, 8).ok_or("initrd header truncated")?;
    let flags = read_u32(EMBEDDED, 12).ok_or("initrd header truncated")?;
    let raw_size = read_u64(EMBEDDED, 16).ok_or("initrd header truncated")?;
    let enc_size = read_u64(EMBEDDED, 24).ok_or("initrd header truncated")?;
    let crc = read_u32(EMBEDDED, 32).ok_or("initrd header truncated")?;
    let reserved = read_u32(EMBEDDED, 36).ok_or("initrd header truncated")?;
    if version != CONTAINER_VERSION {
        return Err("bad initrd container version");
    }
    if flags != FLAG_LZ4 {
        return Err("bad initrd container flags");
    }
    if reserved != 0 {
        return Err("bad initrd container reserved field");
    }
    if raw_size == 0 || raw_size > MAX_RAW as u64 {
        return Err("initrd raw size out of range");
    }
    if enc_size > MAX_ENCODED as u64 {
        return Err("initrd encoded size out of range");
    }
    let available = (EMBEDDED.len() - HEADER_LEN) as u64;
    if enc_size != available {
        return Err("initrd container length mismatch");
    }
    let raw_len = raw_size as usize;
    let enc_len = enc_size as usize;
    let pages = (raw_len + pmm::PAGE as usize - 1) / pmm::PAGE as usize;
    let pa = pmm::alloc_contig(pages).ok_or("initrd: out of contiguous memory")?;

    // The PMM identity map means the physical run is directly addressable.
    let dst = unsafe { core::slice::from_raw_parts_mut(pa as *mut u8, raw_len) };
    let payload = &EMBEDDED[HEADER_LEN..HEADER_LEN + enc_len];
    if let Err(e) = lz4_decompress(payload, dst) {
        pmm::free_pages(pa, pages);
        return Err(e);
    }
    let actual_crc = crc32c(dst);
    if actual_crc != crc {
        pmm::free_pages(pa, pages);
        return Err("initrd crc32c mismatch");
    }
    let stats = Stats {
        compressed: true,
        stored_len: EMBEDDED.len(),
        raw_len,
        crc32c: actual_crc,
    };
    let image = unsafe { core::slice::from_raw_parts(pa as *const u8, raw_len) };
    unsafe {
        CACHED = Some((image, stats));
    }
    Ok(image)
}

/// Decode one raw LZ4 block into `dst`.  Every read and write is bounded;
/// malformed input returns an error string rather than panicking.
fn lz4_decompress(src: &[u8], dst: &mut [u8]) -> Result<(), &'static str> {
    let mut ip = 0usize;
    let mut op = 0usize;
    loop {
        if ip >= src.len() {
            return Err("initrd lz4: truncated token");
        }
        let token = src[ip];
        ip += 1;

        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            loop {
                if ip >= src.len() {
                    return Err("initrd lz4: truncated literal length");
                }
                let byte = src[ip];
                ip += 1;
                lit_len += byte as usize;
                if lit_len > dst.len() {
                    return Err("initrd lz4: literal length overflow");
                }
                if byte != 255 {
                    break;
                }
            }
        }
        if lit_len > dst.len() - op {
            return Err("initrd lz4: literals exceed output");
        }
        if lit_len > src.len() - ip {
            return Err("initrd lz4: literals past input end");
        }
        dst[op..op + lit_len].copy_from_slice(&src[ip..ip + lit_len]);
        op += lit_len;
        ip += lit_len;

        if ip == src.len() {
            break; // the last LZ4 sequence carries only literals
        }
        if src.len() - ip < 2 {
            return Err("initrd lz4: truncated match offset");
        }
        let off = u16::from_le_bytes(src[ip..ip + 2].try_into().unwrap()) as usize;
        ip += 2;
        if off == 0 || off > op {
            return Err("initrd lz4: bad match offset");
        }
        let mut match_len = (token & 0x0F) as usize;
        if match_len == 15 {
            loop {
                if ip >= src.len() {
                    return Err("initrd lz4: truncated match length");
                }
                let byte = src[ip];
                ip += 1;
                match_len += byte as usize;
                if match_len > dst.len() {
                    return Err("initrd lz4: match length overflow");
                }
                if byte != 255 {
                    break;
                }
            }
        }
        match_len += 4;
        if match_len > dst.len() - op {
            return Err("initrd lz4: match exceeds output");
        }
        // Overlapping copies must repeat byte-by-byte (off may be < match_len).
        for _ in 0..match_len {
            dst[op] = dst[op - off];
            op += 1;
        }
    }
    if op != dst.len() {
        return Err("initrd lz4: output size mismatch");
    }
    Ok(())
}

/// CRC-32C (Castagnoli), reflected polynomial 0x82F63B78.  Bitwise to keep
/// the no_std decompressor small; ~1.4 MiB costs a few million shifts at boot.
fn crc32c(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0x82F6_3B78
            } else {
                crc >> 1
            };
        }
    }
    !crc
}
