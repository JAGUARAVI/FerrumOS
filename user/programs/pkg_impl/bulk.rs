// Bulk package verification primitives.
//
// Shared by `user/programs/pkg.rs` (no_std native guest) and
// `tests/pkg/bulk_index_host.rs` (host unit test).  No syscalls and no
// allocator: the caller supplies entry and hash arrays, so the guest can use
// its mmap arena and the host test can use Vec storage.

pub const PATH_MAX: usize = 200;

#[derive(Clone, Copy)]
pub struct FileRec {
    pub path: [u8; PATH_MAX],
    pub path_len: u16,
    /// Index of the owning manifest in the caller's list, retained for the
    /// duplicate-ownership diagnostic.  The primitive itself treats it as
    /// opaque.
    pub pkg: u16,
    pub size: u64,
    pub crc: u32,
}

pub const FILE_EMPTY: FileRec = FileRec {
    path: [0; PATH_MAX],
    path_len: 0,
    pkg: 0,
    size: 0,
    crc: 0,
};

impl FileRec {
    pub fn path(&self) -> &[u8] {
        &self.path[..self.path_len as usize]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InsertError {
    /// The same relative path is owned by two manifests.
    Duplicate(usize),
    /// The caller's entry or hash table is full.
    Full,
    /// The path is empty or exceeds `PATH_MAX`.
    BadPath,
    /// The hash table length must be a power of two.
    BadHash,
}

/// A flat manifest index with open-addressed duplicate detection.
/// `hash[i]` stores `entry_index + 1`; zero means empty.
pub struct Index<'a> {
    entries: &'a mut [FileRec],
    hash: &'a mut [u32],
    count: usize,
}

impl<'a> Index<'a> {
    pub fn new(entries: &'a mut [FileRec], hash: &'a mut [u32]) -> Self {
        if hash.len().is_power_of_two() {
            for slot in hash.iter_mut() {
                *slot = 0;
            }
        }
        Self {
            entries,
            hash,
            count: 0,
        }
    }

    pub fn count(&self) -> usize {
        self.count
    }

    pub fn get(&self, i: usize) -> Option<&FileRec> {
        if i < self.count {
            Some(&self.entries[i])
        } else {
            None
        }
    }

    pub fn insert(
        &mut self,
        path: &[u8],
        size: u64,
        crc: u32,
        pkg: u16,
    ) -> Result<usize, InsertError> {
        if path.is_empty() || path.len() > PATH_MAX || !self.hash.len().is_power_of_two() {
            return Err(if !self.hash.len().is_power_of_two() {
                InsertError::BadHash
            } else {
                InsertError::BadPath
            });
        }
        let mask = self.hash.len() - 1;
        let mut slot = (fnv1a(path) as usize) & mask;
        for _ in 0..self.hash.len() {
            let stored = self.hash[slot];
            if stored == 0 {
                if self.count >= self.entries.len() {
                    return Err(InsertError::Full);
                }
                let idx = self.count;
                let mut rec = FILE_EMPTY;
                rec.path[..path.len()].copy_from_slice(path);
                rec.path_len = path.len() as u16;
                rec.pkg = pkg;
                rec.size = size;
                rec.crc = crc;
                self.entries[idx] = rec;
                self.hash[slot] = idx as u32 + 1;
                self.count += 1;
                return Ok(idx);
            }
            let idx = stored as usize - 1;
            if idx < self.count && self.entries[idx].path() == path {
                return Err(InsertError::Duplicate(idx));
            }
            slot = (slot + 1) & mask;
        }
        Err(InsertError::Full)
    }
}

fn fnv1a(data: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

// ---------------------------------------------------------------------------
// CRC-32C (Castagnoli), table-driven and streaming
// ---------------------------------------------------------------------------

const CRC32C_POLY: u32 = 0x82F6_3B78;

/// Eight 256-entry reflected tables for slicing-by-8.  The kernel and host
/// tools use the same polynomial; the tables are generated at compile time so
/// userland stays dependency-free.  A whole-tree audit hashes ~1 GiB and the
/// old bit-at-a-time loop dominated that path under TCG.
const fn crc32c_tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ CRC32C_POLY
            } else {
                c >> 1
            };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut s = 1usize;
    while s < 8 {
        let mut i = 0usize;
        while i < 256 {
            let prev = t[s - 1][i];
            t[s][i] = (prev >> 8) ^ t[0][(prev & 0xff) as usize];
            i += 1;
        }
        s += 1;
    }
    t
}

static CRC32C_TABLES: [[u32; 256]; 8] = crc32c_tables();

pub struct Crc32c {
    state: u32,
}

impl Crc32c {
    pub fn new() -> Self {
        Crc32c { state: 0xffff_ffff }
    }

    pub fn update(&mut self, data: &[u8]) {
        let t = &CRC32C_TABLES;
        let mut c = self.state;
        let mut chunks = data.chunks_exact(8);
        for b in &mut chunks {
            let one = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) ^ c;
            let two = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
            c = t[7][(one & 0xff) as usize]
                ^ t[6][((one >> 8) & 0xff) as usize]
                ^ t[5][((one >> 16) & 0xff) as usize]
                ^ t[4][((one >> 24) & 0xff) as usize]
                ^ t[3][(two & 0xff) as usize]
                ^ t[2][((two >> 8) & 0xff) as usize]
                ^ t[1][((two >> 16) & 0xff) as usize]
                ^ t[0][((two >> 24) & 0xff) as usize];
        }
        for &b in chunks.remainder() {
            c = t[0][((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
        }
        self.state = c;
    }

    pub fn finish(&self) -> u32 {
        !self.state
    }
}

pub fn crc32c(data: &[u8]) -> u32 {
    let mut c = Crc32c::new();
    c.update(data);
    c.finish()
}

// ---------------------------------------------------------------------------
// Streaming verification
// ---------------------------------------------------------------------------

pub trait ChunkReader {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, ()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyError {
    Read,
    Size,
    Crc,
}

/// Read the whole stream, enforcing the manifest's exact size and CRC-32C.
/// The caller controls the chunk size; the installed-tree path uses 1 MiB so a
/// 955 MiB tree needs under a thousand reads instead of a quarter million
/// page-cache misses.
pub fn verify_stream<R: ChunkReader>(
    reader: &mut R,
    expected_size: u64,
    expected_crc: u32,
    buf: &mut [u8],
) -> Result<u64, VerifyError> {
    if buf.is_empty() {
        return Err(VerifyError::Read);
    }
    let mut crc = Crc32c::new();
    let mut total = 0u64;
    loop {
        let n = reader.read(buf).map_err(|_| VerifyError::Read)?;
        if n > buf.len() {
            return Err(VerifyError::Read);
        }
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > expected_size {
            return Err(VerifyError::Size);
        }
        crc.update(&buf[..n]);
    }
    if total != expected_size {
        return Err(VerifyError::Size);
    }
    if crc.finish() != expected_crc {
        return Err(VerifyError::Crc);
    }
    Ok(total)
}
