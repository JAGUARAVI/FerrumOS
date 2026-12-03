// Host unit test for the shared bulk package verifier.
//
// `tests/pkg/pkg_host_test.py` compiles and runs this file as part of
// `make test-pkg-host`.

include!("../../user/programs/pkg_impl/bulk.rs");

use std::vec;
use std::vec::Vec;

struct MemoryReader<'a> {
    data: &'a [u8],
    pos: usize,
    chunk: usize,
    fail: bool,
}

impl<'a> ChunkReader for MemoryReader<'a> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
        if self.fail {
            return Err(());
        }
        let left = self.data.len().saturating_sub(self.pos);
        let n = left.min(buf.len()).min(self.chunk);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

fn main() {
    let mut checks = 0usize;
    macro_rules! check {
        ($cond:expr, $label:expr) => {{
            checks += 1;
            if !$cond {
                eprintln!("BULK-INDEX HOST FAIL: {}", $label);
                std::process::exit(1);
            }
        }};
    }

    check!(crc32c(b"123456789") == 0xE306_9283, "CRC-32C known vector");

    // The real split set has 5,296 files over 26 manifests.  Insert a
    // synthetic set of that shape into a table sized like the guest arena.
    let mut entries = vec![FILE_EMPTY; 8192];
    let mut hash = vec![0u32; 16384];
    let mut index = Index::new(&mut entries, &mut hash);
    for i in 0..5296usize {
        let path = format!("tc/pkg{:02}/file{:05}", i % 26, i);
        let idx = index
            .insert(path.as_bytes(), (i as u64) * 37 + 1, 0x1000_0000 + i as u32, (i % 26) as u16)
            .unwrap_or_else(|e| panic!("insert {i}: {e:?}"));
        check!(idx == i, "insert returns the flat index");
    }
    check!(index.count() == 5296, "flat manifest count");
    check!(
        index.get(5295).map(|r| r.path()) == Some(b"tc/pkg17/file05295".as_slice()),
        "last path is retained"
    );
    check!(
        index.get(5295).map(|r| r.size) == Some(5295 * 37 + 1),
        "last size is retained"
    );
    check!(
        matches!(
            index.insert(b"tc/pkg00/file00000", 1, 2, 0),
            Err(InsertError::Duplicate(0))
        ),
        "duplicate ownership is rejected with the existing index"
    );
    check!(
        matches!(index.insert(b"", 0, 0, 0), Err(InsertError::BadPath)),
        "empty path is rejected"
    );
    check!(
        matches!(
            index.insert(&[b'x'; PATH_MAX + 1], 0, 0, 0),
            Err(InsertError::BadPath)
        ),
        "overlong path is rejected"
    );
    check!(
        index.count() == 5296,
        "failed inserts do not grow the index"
    );

    // A tiny open-addressed table forces probing and validates duplicate
    // detection when several paths collide.
    let mut small_entries = vec![FILE_EMPTY; 8];
    let mut small_hash = vec![0u32; 8];
    let mut small = Index::new(&mut small_entries, &mut small_hash);
    for i in 0..8usize {
        small.insert(format!("p{i}").as_bytes(), i as u64, i as u32, i as u16).unwrap();
    }
    check!(small.count() == 8, "small colliding table fills");
    check!(
        matches!(small.insert(b"p3", 9, 9, 0), Err(InsertError::Duplicate(3))),
        "colliding duplicate is detected"
    );
    check!(
        matches!(small.insert(b"p8", 8, 8, 0), Err(InsertError::Full)),
        "full table reports Full"
    );
    let mut bad_hash_entries = vec![FILE_EMPTY; 4];
    let mut bad_hash = vec![0u32; 3];
    let mut bad = Index::new(&mut bad_hash_entries, &mut bad_hash);
    check!(
        matches!(bad.insert(b"x", 0, 0, 0), Err(InsertError::BadHash)),
        "non-power-of-two hash is rejected"
    );

    // Streaming verification: a real 3 MiB buffer read in 1 MiB chunks, plus
    // exact size, truncation, corrupt CRC and reader-error failures.
    let data: Vec<u8> = (0..(3 * 1024 * 1024 + 123))
        .map(|i| (i as u32).wrapping_mul(2654435761) as u8)
        .collect();
    let expected = crc32c(&data);
    let mut buf = vec![0u8; 1024 * 1024];
    let mut reader = MemoryReader {
        data: &data,
        pos: 0,
        chunk: 1024 * 1024,
        fail: false,
    };
    let got = verify_stream(&mut reader, data.len() as u64, expected, &mut buf)
        .unwrap_or_else(|e| panic!("valid stream: {e:?}"));
    check!(got == data.len() as u64, "verify returns byte count");
    check!(reader.pos == data.len(), "reader consumed the whole chunked file");

    let mut short = MemoryReader {
        data: &data,
        pos: 0,
        chunk: 1024 * 1024,
        fail: false,
    };
    check!(
        verify_stream(&mut short, data.len() as u64 + 1, expected, &mut buf)
            == Err(VerifyError::Size),
        "short stream is a size error"
    );
    let mut bad_crc = MemoryReader {
        data: &data,
        pos: 0,
        chunk: 1024 * 1024,
        fail: false,
    };
    check!(
        verify_stream(&mut bad_crc, data.len() as u64, expected ^ 1, &mut buf)
            == Err(VerifyError::Crc),
        "wrong CRC is a CRC error"
    );
    let mut failing = MemoryReader {
        data: &data,
        pos: 0,
        chunk: 1024 * 1024,
        fail: true,
    };
    check!(
        verify_stream(&mut failing, data.len() as u64, expected, &mut buf)
            == Err(VerifyError::Read),
        "reader error is a read error"
    );
    check!(
        verify_stream(&mut failing, 0, 0, &mut []) == Err(VerifyError::Read),
        "empty chunk buffer is rejected"
    );

    println!("BULK-INDEX HOST OK checks={checks}");
}
