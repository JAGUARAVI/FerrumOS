//! Host test harness for FerrumFS.
//!
//! The filesystem core is the kernel's own source, included verbatim:
//!
//! ```text
//! mod ffs { include!("../../kernel/src/ferrumfs.rs"); }
//! ```
//!
//! `ferrumfs.rs` uses only `core` and the `BlockDevice` trait, so the exact
//! same code runs here under std with RAM and real-file block devices.

#![allow(dead_code, unused_imports, unused_mut)]

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[allow(dead_code)]
mod ffs {
    include!("../../kernel/src/ferrumfs.rs");
}

use ffs::{
    format, BlockDevice, BlockError, DirEntry, Fs, FsError, Superblock, BLOCK_SIZE, MODE_DIR,
    MODE_FILE, ROOT_INO,
};

// ---------------------------------------------------------------------------
// Test block devices
// ---------------------------------------------------------------------------

/// A growable in-memory image.  Clones share the same bytes, which makes it
/// possible to "remove" a filesystem and mount it again.
#[derive(Clone)]
struct RamDisk {
    data: Arc<Mutex<Vec<u8>>>,
}

impl RamDisk {
    fn new(blocks: usize) -> Self {
        RamDisk {
            data: Arc::new(Mutex::new(vec![0u8; blocks * BLOCK_SIZE])),
        }
    }

    fn byte(&self, offset: usize) -> u8 {
        self.data.lock().unwrap()[offset]
    }

    fn set_byte(&self, offset: usize, value: u8) {
        self.data.lock().unwrap()[offset] = value;
    }

    fn len(&self) -> usize {
        self.data.lock().unwrap().len()
    }

    fn snapshot(&self) -> Vec<u8> {
        self.data.lock().unwrap().clone()
    }

    fn from_bytes(bytes: &[u8]) -> Self {
        RamDisk {
            data: Arc::new(Mutex::new(bytes.to_vec())),
        }
    }
}

impl BlockDevice for RamDisk {
    fn block_count(&mut self) -> u64 {
        (self.len() / BLOCK_SIZE) as u64
    }

    fn read_block(&mut self, lba: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), BlockError> {
        let data = self.data.lock().unwrap();
        let off = (lba as usize)
            .checked_mul(BLOCK_SIZE)
            .ok_or(BlockError::OutOfRange)?;
        if off + BLOCK_SIZE > data.len() {
            return Err(BlockError::OutOfRange);
        }
        buf.copy_from_slice(&data[off..off + BLOCK_SIZE]);
        Ok(())
    }

    fn write_block(&mut self, lba: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), BlockError> {
        let mut data = self.data.lock().unwrap();
        let off = (lba as usize)
            .checked_mul(BLOCK_SIZE)
            .ok_or(BlockError::OutOfRange)?;
        if off + BLOCK_SIZE > data.len() {
            return Err(BlockError::OutOfRange);
        }
        data[off..off + BLOCK_SIZE].copy_from_slice(buf);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        Ok(())
    }
}

/// A real file-backed device, proving the core works outside memory too.
struct FileDisk {
    file: File,
    blocks: u64,
}

impl FileDisk {
    fn create(path: &Path, blocks: u64) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        file.set_len(blocks * BLOCK_SIZE as u64)?;
        Ok(FileDisk { file, blocks })
    }

    fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let len = file.metadata()?.len();
        if len == 0 || len % BLOCK_SIZE as u64 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "image size is not a multiple of 4096",
            ));
        }
        Ok(FileDisk {
            file,
            blocks: len / BLOCK_SIZE as u64,
        })
    }
}

impl BlockDevice for FileDisk {
    fn block_count(&mut self) -> u64 {
        self.blocks
    }

    fn read_block(&mut self, lba: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), BlockError> {
        if lba >= self.blocks {
            return Err(BlockError::OutOfRange);
        }
        self.file
            .read_exact_at(buf, lba * BLOCK_SIZE as u64)
            .map_err(|_| BlockError::Io)
    }

    fn write_block(&mut self, lba: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), BlockError> {
        if lba >= self.blocks {
            return Err(BlockError::OutOfRange);
        }
        self.file
            .write_all_at(buf, lba * BLOCK_SIZE as u64)
            .map_err(|_| BlockError::Io)
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        self.file.sync_data().map_err(|_| BlockError::Io)
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_path(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "hostfs-{}-{}-{}.img",
        std::process::id(),
        tag,
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    p
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    let mut v = Vec::with_capacity(len);
    for i in 0..len {
        v.push((i.wrapping_mul(31).wrapping_add(seed as usize) % 251) as u8);
    }
    v
}

fn format_ram(blocks: usize) -> (RamDisk, Fs<RamDisk>) {
    let mut disk = RamDisk::new(blocks);
    format(&mut disk).expect("format");
    let fs = Fs::mount(disk.clone()).expect("mount after format");
    (disk, fs)
}

fn create_path<D: BlockDevice>(fs: &mut Fs<D>, path: &str, dir: bool) -> u32 {
    let (parent, name) = fs.parent_of(path).unwrap();
    fs.create(parent, name, dir).unwrap()
}

fn write_path<D: BlockDevice>(fs: &mut Fs<D>, path: &str, data: &[u8]) -> u32 {
    let ino = create_path(fs, path, false);
    fs.write_file(ino, data).unwrap();
    ino
}

fn read_all<D: BlockDevice>(fs: &mut Fs<D>, ino: u32) -> Vec<u8> {
    let stat = fs.stat(ino).unwrap();
    let mut out = vec![0u8; stat.size as usize];
    let n = fs.read_at(ino, 0, &mut out).unwrap();
    out.truncate(n);
    out
}

fn dir_entries<D: BlockDevice>(fs: &mut Fs<D>, ino: u32) -> Vec<(String, u32, u8)> {
    let mut out = Vec::new();
    fs.list(ino, |e: DirEntry<'_>| {
        out.push((
            String::from_utf8_lossy(e.name).into_owned(),
            e.ino,
            e.file_type,
        ));
    })
    .unwrap();
    out
}

fn dir_map<D: BlockDevice>(fs: &mut Fs<D>, ino: u32) -> BTreeMap<String, u32> {
    let mut m = BTreeMap::new();
    fs.list(ino, |e: DirEntry<'_>| {
        if e.name != b"." && e.name != b".." {
            m.insert(String::from_utf8_lossy(e.name).into_owned(), e.ino);
        }
    })
    .unwrap();
    m
}

fn python_available() -> bool {
    Command::new("python3")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Tests: format, mount, layout, root
// ---------------------------------------------------------------------------

#[test]
fn format_layout_and_root_directory() {
    let (_disk, mut fs) = format_ram(4096);
    let sb = *fs.superblock();
    assert_eq!(sb.total_blocks, 4096);
    assert_eq!(sb.inode_count, 512);
    assert_eq!(sb.block_bitmap, 1);
    assert_eq!(sb.block_bitmap_blocks, 1);
    assert_eq!(sb.inode_bitmap, 2);
    assert_eq!(sb.inode_table, 3);
    assert_eq!(sb.inode_table_blocks, 16);
    assert_eq!(sb.data_start, 19);
    assert_eq!(sb.root_inode, ROOT_INO);
    assert_eq!(sb.free_blocks, 4096 - 19 - 1);
    assert_eq!(sb.free_inodes, 511);

    assert_eq!(fs.lookup("/").unwrap(), ROOT_INO);
    assert_eq!(fs.lookup("").unwrap(), ROOT_INO);
    assert_eq!(fs.lookup("/.").unwrap(), ROOT_INO);
    assert_eq!(fs.lookup("/..").unwrap(), ROOT_INO);

    let st = fs.stat(ROOT_INO).unwrap();
    assert_eq!(st.mode, MODE_DIR);
    assert_eq!(st.links, 2);
    assert_eq!(st.size, BLOCK_SIZE as u32);
    assert_eq!(st.blocks, 1);
    assert_eq!(st.ino, ROOT_INO);

    let entries = dir_entries(&mut fs, ROOT_INO);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].0, ".");
    assert_eq!(entries[0].1, ROOT_INO);
    assert_eq!(entries[1].0, "..");
    assert_eq!(entries[1].1, ROOT_INO);
    assert!(entries.iter().all(|e| e.2 == ffs::FT_DIR));

    // A non-existing path and a file used as a directory are distinguished.
    assert_eq!(fs.lookup("/nope"), Err(FsError::NotFound));
    let f = create_path(&mut fs, "/plain", false);
    assert_eq!(fs.lookup("/plain/nope"), Err(FsError::NotDirectory));
    assert_eq!(f, 2);
    assert_eq!(fs.free_inodes(), 510);
}

#[test]
fn format_is_deterministic() {
    let mut a = RamDisk::new(1024);
    let mut b = RamDisk::new(1024);
    format(&mut a).unwrap();
    format(&mut b).unwrap();
    assert_eq!(a.snapshot(), b.snapshot());
}

#[test]
fn corrupt_magic_and_checksum_are_rejected() {
    let disk = RamDisk::new(256);
    let mut d = disk.clone();
    format(&mut d).unwrap();

    let good = disk.snapshot();

    let mut bad = RamDisk::from_bytes(&good);
    bad.set_byte(0, b'X');
    assert_eq!(Fs::mount(bad).err(), Some(FsError::BadMagic));

    let mut bad = RamDisk::from_bytes(&good);
    let crc = bad.byte(0x40);
    bad.set_byte(0x40, crc ^ 0xff);
    assert_eq!(Fs::mount(bad).err(), Some(FsError::InvalidSuperblock));

    // Corrupt the root "." record's rec_len: mount must fail cleanly.
    let mut bad = RamDisk::from_bytes(&good);
    let root_data = 5 * BLOCK_SIZE; // 256-block image: inode table = 2 blocks
    bad.set_byte(root_data + 4, 0);
    bad.set_byte(root_data + 5, 0);
    assert_eq!(Fs::mount(bad).err(), Some(FsError::Corrupt));
}

#[test]
fn truncated_device_is_rejected() {
    let mut disk = RamDisk::new(1024);
    format(&mut disk).unwrap();
    let mut small = RamDisk::new(128);
    let image = disk.snapshot();
    small
        .data
        .lock()
        .unwrap()
        .copy_from_slice(&image[..128 * BLOCK_SIZE]);
    assert_eq!(Fs::mount(small).err(), Some(FsError::InvalidSuperblock));
}

// ---------------------------------------------------------------------------
// Tests: create / write / read / stat / append
// ---------------------------------------------------------------------------

#[test]
fn mkdir_create_write_read_stat() {
    let (_disk, mut fs) = format_ram(512);
    let etc = fs.mkdir(ROOT_INO, "etc").unwrap();
    assert_eq!(fs.lookup("/etc").unwrap(), etc);
    assert_eq!(fs.stat(ROOT_INO).unwrap().links, 3); // root + ".." in etc

    let motd = create_path(&mut fs, "/etc/motd", false);
    let payload = b"Welcome to FerrumOS, a monolithic Rust kernel.\n";
    fs.write_file(motd, payload).unwrap();
    let st = fs.stat(motd).unwrap();
    assert_eq!(st.mode, MODE_FILE);
    assert_eq!(st.links, 1);
    assert_eq!(st.size, payload.len() as u32);
    assert_eq!(st.blocks, 1);

    let mut all = vec![0u8; payload.len()];
    assert_eq!(fs.read_at(motd, 0, &mut all).unwrap(), payload.len());
    assert_eq!(&all, payload);

    let mut part = [0u8; 7];
    assert_eq!(fs.read_at(motd, 11, &mut part).unwrap(), 7);
    assert_eq!(&part, &payload[11..18]);

    let mut past = [0u8; 8];
    assert_eq!(fs.read_at(motd, payload.len() as u32, &mut past).unwrap(), 0);
    assert_eq!(fs.read_at(motd, 1000, &mut past).unwrap(), 0);

    assert_eq!(fs.stat(etc).unwrap().links, 2);
    assert_eq!(fs.read_at(etc, 0, &mut part), Err(FsError::IsDirectory));
    assert!(matches!(
        fs.write_file(etc, b"x"),
        Err(FsError::IsDirectory)
    ));

    assert_eq!(
        fs.create(etc, "motd", false),
        Err(FsError::Exists)
    );
    assert_eq!(fs.lookup("/etc/motd").unwrap(), motd);
    let names = dir_map(&mut fs, etc);
    assert_eq!(names.get("motd"), Some(&motd));

    let invalid = fs.create(ROOT_INO, "a/b", false);
    assert_eq!(invalid, Err(FsError::InvalidName));
    let invalid = fs.create(ROOT_INO, ".", true);
    assert_eq!(invalid, Err(FsError::InvalidName));
    let invalid = fs.create(ROOT_INO, "..", true);
    assert_eq!(invalid, Err(FsError::InvalidName));
    assert_eq!(fs.lookup("/etc/motd/x"), Err(FsError::NotDirectory));
}

#[test]
fn empty_file_and_overwrite() {
    let (_disk, mut fs) = format_ram(256);
    let f = create_path(&mut fs, "/empty", false);
    fs.write_file(f, b"").unwrap();
    assert_eq!(fs.stat(f).unwrap().size, 0);
    assert_eq!(fs.stat(f).unwrap().blocks, 0);
    let mut buf = [0u8; 4];
    assert_eq!(fs.read_at(f, 0, &mut buf).unwrap(), 0);

    fs.append(f, b"hello").unwrap();
    fs.write_file(f, b"bye").unwrap();
    assert_eq!(read_all(&mut fs, f), b"bye");
    assert_eq!(fs.stat(f).unwrap().blocks, 1);
}

#[test]
fn write_at_append_and_holes() {
    let (_disk, mut fs) = format_ram(512);
    let f = create_path(&mut fs, "/log", false);
    let first = pattern(5000, 3);
    fs.write_file(f, &first).unwrap();
    let tail = pattern(5000, 9);
    assert_eq!(fs.append(f, &tail).unwrap(), tail.len());
    let mut expect = first.clone();
    expect.extend_from_slice(&tail);
    assert_eq!(read_all(&mut fs, f), expect);
    assert_eq!(fs.stat(f).unwrap().size, 10000);

    // Cross a block boundary with an overwrite at a non-aligned offset.
    let patch = pattern(200, 77);
    assert_eq!(fs.write_at(f, 4090, &patch).unwrap(), patch.len());
    expect[4090..4290].copy_from_slice(&patch);
    assert_eq!(read_all(&mut fs, f), expect);
    assert_eq!(fs.append(f, b"").unwrap(), 0);

    // A hole in the middle: write two bytes far beyond EOF.
    let g = create_path(&mut fs, "/holes", false);
    fs.write_at(g, 10_000, b"XY").unwrap();
    assert_eq!(fs.stat(g).unwrap().size, 10_002);
    let mut buf = vec![0u8; 10_002];
    assert_eq!(fs.read_at(g, 0, &mut buf).unwrap(), 10_002);
    assert!(buf[..10_000].iter().all(|&b| b == 0));
    assert_eq!(&buf[10_000..], b"XY");
}

// ---------------------------------------------------------------------------
// Tests: indirect blocks, large files, truncate
// ---------------------------------------------------------------------------

#[test]
fn large_indirect_file() {
    let (_disk, mut fs) = format_ram(1024);
    let f = create_path(&mut fs, "/big", false);
    let data = pattern(300_000, 5);
    fs.write_file(f, &data).unwrap();
    let st = fs.stat(f).unwrap();
    assert_eq!(st.size, data.len() as u32);
    assert!(st.blocks > 12, "expected indirect blocks, got {}", st.blocks);
    assert_eq!(
        st.blocks as usize,
        (data.len() + BLOCK_SIZE - 1) / BLOCK_SIZE
    );
    assert_eq!(read_all(&mut fs, f), data);

    // Reads that cross the direct/indirect boundary.
    let mut cross = vec![0u8; 500];
    fs.read_at(f, (12 * BLOCK_SIZE - 250) as u32, &mut cross)
        .unwrap();
    assert_eq!(&cross, &data[12 * BLOCK_SIZE - 250..12 * BLOCK_SIZE + 250]);

    let mut tail = vec![0u8; 1234];
    let off = data.len() - 1234;
    fs.read_at(f, off as u32, &mut tail).unwrap();
    assert_eq!(&tail, &data[off..]);

    // Replacing with a short file frees the indirect tree and old blocks.
    let free_before = fs.free_blocks();
    fs.write_file(f, b"short").unwrap();
    assert_eq!(fs.stat(f).unwrap().blocks, 1);
    assert_eq!(read_all(&mut fs, f), b"short");
    let freed = fs.free_blocks();
    assert!(
        freed > free_before,
        "free blocks did not grow: {free_before} -> {freed}"
    );

    // Re-grow it to exercise re-allocation after freeing.
    let again = pattern(150_000, 42);
    fs.write_file(f, &again).unwrap();
    assert_eq!(read_all(&mut fs, f), again);

    // Too-large offsets are rejected without changing the file.
    assert_eq!(
        fs.write_at(f, ffs::MAX_FILE_SIZE, b"x"),
        Err(FsError::TooLarge)
    );
    assert_eq!(read_all(&mut fs, f), again);
}

#[test]
fn legacy_inode_with_mtime_and_zero_reserved_mounts() {
    // Before double-indirect support, inode bytes 0x48..0x80 were reserved
    // and zero, while 0x3c held a real mtime.  Simulate such an image: the
    // file must stay readable, the timestamp must survive, and the reserved
    // word must decode as "no double-indirect tree".
    let disk = RamDisk::new(512);
    let mut fs = {
        let mut d = disk.clone();
        format(&mut d).unwrap();
        Fs::mount(d).unwrap()
    };
    let f = write_path(&mut fs, "/legacy", b"pre-double-indirect image");
    let inode_table = fs.superblock().inode_table as usize;
    fs.sync().unwrap();
    drop(fs);

    let slot = f as usize - 1;
    let off = (inode_table + slot / 32) * BLOCK_SIZE + (slot % 32) * ffs::INODE_SIZE;
    let mut bytes = disk.snapshot();
    assert_eq!(&bytes[off + 0x48..off + 0x4c], &[0, 0, 0, 0]);
    let legacy_mtime = 0x1122_3344_5566_7788u64;
    bytes[off + 0x3c..off + 0x44].copy_from_slice(&legacy_mtime.to_le_bytes());

    let mut fs = Fs::mount(RamDisk::from_bytes(&bytes)).unwrap();
    assert_eq!(read_all(&mut fs, f), b"pre-double-indirect image");
    let inode = fs.read_inode(f).unwrap();
    assert_eq!(inode.double_indirect, 0);
    assert_eq!(inode.mtime, legacy_mtime);
    assert_eq!(fs.stat(f).unwrap().mtime, legacy_mtime);
}

#[test]
fn double_indirect_file_8mib() {
    let (_disk, mut fs) = format_ram(4096); // 16 MiB, enough for 8 MiB + metadata
    let free_before = fs.free_blocks();
    let f = create_path(&mut fs, "/dind", false);
    let data = pattern(8 * 1024 * 1024 + 123, 7);
    fs.write_file(f, &data).unwrap();

    let st = fs.stat(f).unwrap();
    assert_eq!(st.size, data.len() as u32);
    assert_eq!(
        st.blocks as usize,
        (data.len() + BLOCK_SIZE - 1) / BLOCK_SIZE
    );
    let inode = fs.read_inode(f).unwrap();
    assert_ne!(inode.indirect, 0, "expected a single-indirect block");
    assert_ne!(
        inode.double_indirect, 0,
        "expected a double-indirect block for an 8 MiB file"
    );

    // Reads straddling the direct -> indirect and indirect -> double-indirect
    // boundaries, plus the tail.
    for off in [
        12 * BLOCK_SIZE - 64,
        12 * BLOCK_SIZE,
        (12 + 1024) * BLOCK_SIZE - 64,
        (12 + 1024) * BLOCK_SIZE,
        data.len() - 100,
    ] {
        let want = 200.min(data.len() - off);
        let mut buf = [0u8; 200];
        let n = fs.read_at(f, off as u32, &mut buf).unwrap();
        assert_eq!(n, want, "short read at {off}");
        assert_eq!(&buf[..n], &data[off..off + want], "mismatch at {off}");
    }

    // A remount must walk the two-level tree from the inode again.
    fs.sync().unwrap();
    let disk = fs.into_inner();
    let mut fs = Fs::mount(disk).unwrap();
    assert_eq!(fs.read_inode(f).unwrap().double_indirect, inode.double_indirect);
    assert_eq!(read_all(&mut fs, f), data);

    // Truncation releases direct + indirect + double-indirect metadata.
    fs.truncate(f).unwrap();
    assert_eq!(fs.stat(f).unwrap().blocks, 0);
    assert_eq!(fs.read_inode(f).unwrap().double_indirect, 0);
    assert_eq!(fs.free_blocks(), free_before);
}

#[test]
fn max_size_boundaries() {
    // A small disk is enough: writes beyond MAX_FILE_SIZE are rejected before
    // allocation, and an exactly-at-the-limit write only needs a sparse tail.
    let (_disk, mut fs) = format_ram(256);
    let f = create_path(&mut fs, "/max", false);
    assert_eq!(
        fs.write_at(f, ffs::MAX_FILE_SIZE, b"x"),
        Err(FsError::TooLarge)
    );
    assert_eq!(
        fs.write_at(f, ffs::MAX_FILE_SIZE - 1, b"xy"),
        Err(FsError::TooLarge)
    );
    assert_eq!(fs.stat(f).unwrap().size, 0);

    fs.write_at(f, ffs::MAX_FILE_SIZE - 1, b"Z").unwrap();
    assert_eq!(fs.stat(f).unwrap().size, ffs::MAX_FILE_SIZE);
    let mut last = [0u8; 1];
    assert_eq!(fs.read_at(f, ffs::MAX_FILE_SIZE - 1, &mut last).unwrap(), 1);
    assert_eq!(last[0], b'Z');
    let inode = fs.read_inode(f).unwrap();
    assert_eq!(inode.size, ffs::MAX_FILE_SIZE);
    assert_ne!(inode.double_indirect, 0);

    fs.sync().unwrap();
    let disk = fs.into_inner();
    let mut fs = Fs::mount(disk).unwrap();
    assert_eq!(fs.stat(f).unwrap().size, ffs::MAX_FILE_SIZE);
    assert_eq!(fs.read_at(f, ffs::MAX_FILE_SIZE - 1, &mut last).unwrap(), 1);
    assert_eq!(last[0], b'Z');
}

#[test]
fn randomized_write_at_matches_model() {
    let (_disk, mut fs) = format_ram(1024);
    let f = create_path(&mut fs, "/fuzz", false);
    let mut model: Vec<u8> = Vec::new();
    let mut state: u64 = 0x1234_5678_9ABC_DEF0;

    for step in 0..300u32 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let mut off = ((state >> 33) as usize) % 220_000;
        let len = ((state >> 17) as usize) % 7000;
        if step % 17 == 0 {
            // Force writes just past EOF to exercise holes and extension.
            off = model.len() + ((state as usize) % 5000);
        }
        let data = pattern(len, step as u8);
        fs.write_at(f, off as u32, &data).unwrap();
        if model.len() < off + len {
            model.resize(off + len, 0);
        }
        model[off..off + len].copy_from_slice(&data);

        if step % 31 == 0 {
            assert_eq!(read_all(&mut fs, f), model, "mismatch at step {step}");
        }
        if step == 150 {
            fs.sync().unwrap();
            let disk = fs.into_inner();
            fs = Fs::mount(disk).unwrap();
            assert_eq!(read_all(&mut fs, f), model, "mismatch after remount");
        }
    }
    assert_eq!(read_all(&mut fs, f), model);

    // Shrink with write_file, then grow again; the model follows both.
    fs.write_file(f, b"reset").unwrap();
    model = b"reset".to_vec();
    assert_eq!(read_all(&mut fs, f), model);
    fs.append(f, &pattern(9000, 99)).unwrap();
    model.extend_from_slice(&pattern(9000, 99));
    assert_eq!(read_all(&mut fs, f), model);
}

#[test]
fn inode_exhaustion() {
    let (_disk, mut fs) = format_ram(512); // 64 inodes, 63 free
    for i in 0..62 {
        fs.create(ROOT_INO, &format!("f{i:02}"), false).unwrap();
    }
    // 62 files + root = 63 used, one free.
    assert_eq!(fs.free_inodes(), 1);
    fs.create(ROOT_INO, "last", false).unwrap();
    assert_eq!(fs.free_inodes(), 0);
    assert_eq!(
        fs.create(ROOT_INO, "nope", false),
        Err(FsError::NoSpace)
    );
    fs.unlink(ROOT_INO, "f00").unwrap();
    assert_eq!(fs.free_inodes(), 1);
    fs.create(ROOT_INO, "reuse", false).unwrap();
    assert_eq!(fs.lookup("/reuse").unwrap(), 2); // inode 2 was freed
}

#[test]
fn truncate_and_unlink() {
    let (_disk, mut fs) = format_ram(512);
    let f = write_path(&mut fs, "/scratch", &pattern(20_000, 1));
    let before = fs.free_blocks();
    fs.truncate(f).unwrap();
    assert_eq!(fs.stat(f).unwrap().size, 0);
    assert_eq!(fs.stat(f).unwrap().blocks, 0);
    assert!(fs.free_blocks() > before);

    let a = fs.mkdir(ROOT_INO, "a").unwrap();
    let b = fs.mkdir(a, "b").unwrap();
    let inner = write_path(&mut fs, "/a/b/f", b"data");
    assert_eq!(fs.unlink(a, "b"), Err(FsError::DirectoryNotEmpty));
    assert_eq!(fs.unlink(ROOT_INO, "missing"), Err(FsError::NotFound));
    assert_eq!(fs.unlink(a, "."), Err(FsError::InvalidName));
    assert_eq!(fs.unlink(a, ".."), Err(FsError::InvalidName));
    assert_eq!(fs.unlink(ROOT_INO, "a"), Err(FsError::DirectoryNotEmpty));

    fs.unlink(b, "f").unwrap();
    assert_eq!(fs.lookup("/a/b/f"), Err(FsError::NotFound));
    assert_eq!(fs.lookup("/a/b").unwrap(), b);
    fs.unlink(a, "b").unwrap();
    assert_eq!(fs.lookup("/a/b"), Err(FsError::NotFound));
    fs.unlink(ROOT_INO, "a").unwrap();
    assert_eq!(fs.lookup("/a"), Err(FsError::NotFound));
    assert_eq!(fs.stat(ROOT_INO).unwrap().links, 2);

    // Freed inode/blocks can be reused.
    let reuse = write_path(&mut fs, "/reuse", b"again");
    assert_eq!(fs.lookup("/reuse").unwrap(), reuse);
    assert_eq!(read_all(&mut fs, reuse), b"again");
    assert!(inner > 1);
}

// ---------------------------------------------------------------------------
// Tests: rename, list ordering, persistence
// ---------------------------------------------------------------------------

#[test]
fn rename_files_and_directories() {
    let (_disk, mut fs) = format_ram(512);
    let a = fs.mkdir(ROOT_INO, "a").unwrap();
    let b = fs.mkdir(ROOT_INO, "b").unwrap();
    let f = write_path(&mut fs, "/a/one", b"payload");

    fs.rename(a, "one", a, "two").unwrap();
    assert_eq!(fs.lookup("/a/one"), Err(FsError::NotFound));
    assert_eq!(fs.lookup("/a/two").unwrap(), f);
    assert_eq!(read_all(&mut fs, f), b"payload");

    fs.rename(a, "two", b, "moved").unwrap();
    assert_eq!(fs.lookup("/a/two"), Err(FsError::NotFound));
    assert_eq!(fs.lookup("/b/moved").unwrap(), f);

    // Replacing an existing name is refused.
    write_path(&mut fs, "/b/other", b"x");
    assert_eq!(fs.rename(b, "moved", b, "other"), Err(FsError::Exists));
    assert_eq!(read_all(&mut fs, f), b"payload");

    // Same name is a no-op.
    fs.rename(b, "moved", b, "moved").unwrap();

    // Move a directory and verify ".." follows it.
    let d = fs.mkdir(a, "d").unwrap();
    let sub = fs.mkdir(d, "sub").unwrap();
    fs.rename(a, "d", b, "d").unwrap();
    assert_eq!(fs.lookup("/b/d").unwrap(), d);
    assert_eq!(fs.lookup("/b/d/sub").unwrap(), sub);
    assert_eq!(fs.lookup("/b/d/..").unwrap(), b);
    assert_eq!(fs.lookup("/b/d/sub/..").unwrap(), d);
    assert_eq!(fs.lookup("/a/d"), Err(FsError::NotFound));
    assert_eq!(fs.stat(a).unwrap().links, 2);
    assert_eq!(fs.stat(b).unwrap().links, 3); // "." + itself in root + d

    // Moving a directory into its own subtree is rejected.
    assert_eq!(fs.rename(b, "d", d, "brandnew"), Err(FsError::InvalidName));
    assert_eq!(fs.rename(b, "d", d, "sub"), Err(FsError::Exists));
    assert_eq!(fs.lookup("/b/d").unwrap(), d);
}

#[test]
fn list_reports_all_entries() {
    let (_disk, mut fs) = format_ram(8192);
    let dir = fs.mkdir(ROOT_INO, "list").unwrap();
    let mut expected = BTreeMap::new();
    for i in 0..20 {
        let name = format!("file{i:02}");
        let ino = write_path(&mut fs, &format!("/list/{name}"), name.as_bytes());
        expected.insert(name, ino);
    }
    let sub = fs.mkdir(dir, "sub").unwrap();
    expected.insert("sub".to_string(), sub);
    let got = dir_map(&mut fs, dir);
    assert_eq!(got, expected);

    // Many entries force directory growth beyond one block.
    let big = fs.mkdir(ROOT_INO, "many").unwrap();
    let mut count = 0;
    for i in 0..500 {
        let name = format!("n{i:04}");
        fs.create(big, &name, false).unwrap();
        count += 1;
    }
    let got = dir_map(&mut fs, big);
    assert_eq!(got.len(), count);
    assert_eq!(fs.stat(big).unwrap().size as usize, 2 * BLOCK_SIZE);
    let mut seen = 0;
    fs.list(big, |_e| seen += 1).unwrap();
    assert_eq!(seen, count + 2);
}

#[test]
fn remount_ram_and_file_persistence() {
    // RAM disk: clones share storage, so dropping Fs and mounting again is a
    // genuine remount.
    let disk = RamDisk::new(512);
    let mut fs = {
        let mut d = disk.clone();
        format(&mut d).unwrap();
        Fs::mount(d).unwrap()
    };
    fs.mkdir_p("/var/lib/ferrum").unwrap();
    let f = write_path(&mut fs, "/var/lib/ferrum/state", &pattern(9000, 8));
    let expected = read_all(&mut fs, f);
    fs.sync().unwrap();
    drop(fs);

    let mut fs = Fs::mount(disk).unwrap();
    assert_eq!(fs.lookup("/var/lib/ferrum/state").unwrap(), f);
    assert_eq!(read_all(&mut fs, f), expected);
    fs.append(f, b"-more").unwrap();
    let mut expected2 = expected;
    expected2.extend_from_slice(b"-more");
    assert_eq!(read_all(&mut fs, f), expected2);
    fs.sync().unwrap();
    let disk = fs.into_inner();

    let mut fs = Fs::mount(disk).unwrap();
    assert_eq!(read_all(&mut fs, f), expected2);

    // File-backed device in a real temporary file.
    let path = temp_path("persist");
    {
        let mut disk = FileDisk::create(&path, 1024).unwrap();
        format(&mut disk).unwrap();
        let mut fs = Fs::mount(disk).unwrap();
        fs.mkdir(ROOT_INO, "dir").unwrap();
        let f = create_path(&mut fs, "/dir/file", false);
        fs.write_file(f, b"file-backed persistence").unwrap();
        fs.sync().unwrap();
    }
    {
        let mut fs = Fs::mount(FileDisk::open(&path).unwrap()).unwrap();
        let f = fs.lookup("/dir/file").unwrap();
        assert_eq!(read_all(&mut fs, f), b"file-backed persistence");
        let st = fs.stat(f).unwrap();
        assert_eq!(st.size, 23);
    }
    std::fs::remove_file(&path).ok();
}

// ---------------------------------------------------------------------------
// Tests: full disk, robustness
// ---------------------------------------------------------------------------

#[test]
fn full_disk_leaves_old_contents_intact() {
    let (_disk, mut fs) = format_ram(32);
    assert_eq!(fs.free_blocks(), 32 - 5 - 1); // layout for 32 blocks
    let f = write_path(&mut fs, "/safe", b"original contents");
    let free_before = fs.free_blocks();

    // Far more than the 26 free blocks: write_file must roll back.
    let huge = pattern(200_000, 2);
    assert_eq!(fs.write_file(f, &huge), Err(FsError::NoSpace));
    assert_eq!(fs.stat(f).unwrap().size, 17);
    assert_eq!(read_all(&mut fs, f), b"original contents");
    assert_eq!(fs.free_blocks(), free_before);

    // Fill the disk with appends.  The prefix must remain readable, the last
    // append must fail cleanly, and a remount must still work.
    let mut expected = b"original contents".to_vec();
    let mut appended = 0;
    loop {
        let chunk = pattern(4096, (appended & 0xff) as u8);
        match fs.append(f, &chunk) {
            Ok(n) => {
                assert_eq!(n, chunk.len());
                expected.extend_from_slice(&chunk);
                appended += 1;
            }
            Err(FsError::NoSpace) => break,
            Err(e) => panic!("unexpected append error: {e:?}"),
        }
        if appended > 100 {
            panic!("disk never filled");
        }
    }
    assert!(appended > 0);
    assert_eq!(fs.free_blocks(), 0);
    assert_eq!(read_all(&mut fs, f), expected);
    fs.sync().unwrap();
    let disk = fs.into_inner();

    let mut fs = Fs::mount(disk).unwrap();
    assert_eq!(fs.free_blocks(), 0);
    assert_eq!(read_all(&mut fs, f), expected);
    assert_eq!(fs.create(ROOT_INO, "nospace", false).is_err(), false);
    let g = fs.lookup("/nospace").unwrap();
    assert_eq!(fs.write_file(g, b"x"), Err(FsError::NoSpace));
    // Removing the big file releases blocks again.
    fs.unlink(ROOT_INO, "safe").unwrap();
    assert!(fs.free_blocks() > 0);
    let g = fs.lookup("/nospace").unwrap();
    fs.write_file(g, b"now it fits").unwrap();
    assert_eq!(read_all(&mut fs, g), b"now it fits");
}

#[test]
fn errors_are_stable_after_failed_operations() {
    let (_disk, mut fs) = format_ram(32);
    // 24 data blocks plus the indirect block fill all but one free block.
    let a = create_path(&mut fs, "/a", false);
    let fill = pattern(24 * BLOCK_SIZE, 4);
    fs.write_file(a, &fill).unwrap();
    assert_eq!(fs.free_blocks(), 1);
    let b = create_path(&mut fs, "/b", false);
    assert_eq!(fs.write_file(b, &pattern(2 * BLOCK_SIZE, 5)), Err(FsError::NoSpace));
    assert_eq!(fs.stat(b).unwrap().size, 0);
    // One block fits exactly.
    let one = pattern(BLOCK_SIZE, 6);
    fs.write_file(b, &one).unwrap();
    assert_eq!(fs.free_blocks(), 0);
    assert_eq!(read_all(&mut fs, b), one);
    assert_eq!(read_all(&mut fs, a), fill);
    // Creating a file only needs an inode; writing data needs a block.
    let c = fs.create(ROOT_INO, "c", false).unwrap();
    assert_eq!(fs.write_file(c, b"x"), Err(FsError::NoSpace));
}

// ---------------------------------------------------------------------------
// Tests: interoperability with tools/mkfs.py
// ---------------------------------------------------------------------------

#[test]
fn mounts_python_mkfs_image_and_rust_format_is_validated() {
    if !python_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mkfs = repo.join("tools/mkfs.py");
    assert!(mkfs.exists(), "missing {}", mkfs.display());

    let path = temp_path("mkfs");
    let status = Command::new("python3")
        .arg(&mkfs)
        .arg(&path)
        .arg("--size-mb")
        .arg("16")
        .status()
        .expect("run mkfs.py");
    assert!(status.success());

    {
        let mut fs = Fs::mount(FileDisk::open(&path).unwrap()).unwrap();
        let sb = *fs.superblock();
        assert_eq!(sb.total_blocks, 4096);
        assert_eq!(sb.inode_count, 512);
        assert_eq!(sb.data_start, 19);
        assert_eq!(sb.free_blocks, 4076);
        assert_eq!(fs.lookup("/").unwrap(), ROOT_INO);
        let names = dir_map(&mut fs, ROOT_INO);
        assert!(names.is_empty());
        fs.mkdir(ROOT_INO, "from-rust").unwrap();
        let f = create_path(&mut fs, "/from-rust/file", false);
        fs.write_file(f, b"written by the kernel-side code").unwrap();
        fs.sync().unwrap();
    }
    {
        let mut fs = Fs::mount(FileDisk::open(&path).unwrap()).unwrap();
        let f = fs.lookup("/from-rust/file").unwrap();
        assert_eq!(read_all(&mut fs, f), b"written by the kernel-side code");
    }

    // The other direction: an image formatted by the Rust code must pass the
    // independent Python validator.
    let rust_path = temp_path("rustfmt");
    {
        let mut disk = FileDisk::create(&rust_path, 1024).unwrap();
        format(&mut disk).unwrap();
        disk.flush().unwrap();
    }
    let script = format!(
        "import sys; sys.path.insert(0, {tools:?}); import mkfs; \
         i = mkfs.validate_image(sys.argv[1]); \
         assert i['superblock']['total_blocks'] == 1024; \
         assert i['root']['ino'] == 1; print('validated')",
        tools = repo.join("tools").to_string_lossy()
    );
    let out = Command::new("python3")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .arg("-c")
        .arg(script)
        .arg(&rust_path)
        .output()
        .expect("run python validator");
    assert!(
        out.status.success(),
        "python validator failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("validated"));

    std::fs::remove_file(&path).ok();
    std::fs::remove_file(&rust_path).ok();
}

// ---------------------------------------------------------------------------
// --image inspection mode (used manually against mkfs.py output)
// ---------------------------------------------------------------------------

fn dump_dir(fs: &mut Fs<FileDisk>, ino: u32, prefix: &str, depth: usize) {
    if depth > 8 {
        return;
    }
    let mut entries = Vec::new();
    fs.list(ino, |e| {
        if e.name != b"." && e.name != b".." {
            entries.push((
                String::from_utf8_lossy(e.name).into_owned(),
                e.ino,
                e.file_type,
            ));
        }
    })
    .unwrap();
    entries.sort();
    for (name, child, ty) in entries {
        let path = format!("{prefix}/{name}");
        if ty == ffs::FT_DIR {
            println!("d {path}/ (inode {child})");
            dump_dir(fs, child, &path, depth + 1);
        } else {
            let st = fs.stat(child).unwrap();
            println!("f {path} (inode {child}, {} bytes)", st.size);
        }
    }
}

// ---------------------------------------------------------------------------
// Consistency checker (host-side fsck.ferrumfs)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CheckStats {
    files: u32,
    dirs: u32,
    data_blocks: u64,
}

fn check_image(path: &str) -> i32 {
    let disk = match FileDisk::open(Path::new(path)) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("hostfs: {path}: {e}");
            return 1;
        }
    };
    let mut fs = match Fs::mount(disk) {
        Ok(f) => f,
        Err(e) => {
            println!(
                "FerrumFS check: {path}\n  ERROR mount/validation failed: {e:?}\n  RESULT: FAIL (1 errors, 0 warnings)"
            );
            return 1;
        }
    };
    let sb = *fs.superblock();
    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut inode_bits = vec![0u8; sb.inode_count as usize + 1];
    let mut block_bits = vec![0u8; sb.total_blocks as usize];
    if let Err(e) = read_bitmap(&mut fs, sb.inode_bitmap, sb.inode_bitmap_blocks, &mut inode_bits) {
        errors.push(format!("inode bitmap: {e}"));
    }
    if let Err(e) = read_bitmap(&mut fs, sb.block_bitmap, sb.block_bitmap_blocks, &mut block_bits) {
        errors.push(format!("block bitmap: {e}"));
    }

    let mut seen = vec![false; sb.inode_count as usize + 1];
    let mut refs = vec![0u16; sb.total_blocks as usize];
    // Superblock, bitmaps, inode table and any pre-data padding are live
    // metadata: mark them referenced so a bitmap that forgets one is caught.
    for b in 0..sb.data_start.min(sb.total_blocks) as usize {
        refs[b] = 1;
    }
    let mut stats = CheckStats::default();
    check_inode(
        &mut fs,
        sb.root_inode,
        &sb,
        &mut seen,
        &mut refs,
        &mut errors,
        &mut warnings,
        &mut stats,
        "/",
    );

    for ino in 1..=sb.inode_count as usize {
        let allocated = inode_bits[ino] != 0;
        match (allocated, seen[ino]) {
            (false, true) => errors.push(format!("inode {ino}: referenced by a directory but not allocated")),
            (true, false) => errors.push(format!("inode {ino}: allocated but unreachable")),
            _ => {}
        }
    }
    let mut allocated_blocks = 0u64;
    for b in 0..sb.total_blocks as usize {
        let allocated = block_bits[b] != 0;
        if allocated {
            allocated_blocks += 1;
        }
        let r = refs[b];
        if r > 1 {
            errors.push(format!("block {b}: referenced {r} times"));
        }
        if r > 0 && !allocated {
            errors.push(format!("block {b}: referenced but not allocated"));
        }
        if allocated && r == 0 {
            errors.push(format!("block {b}: allocated but unreferenced"));
        }
    }

    println!(
        "FerrumFS check: {path}\n  {} blocks ({} MiB), data_start {}, {} inodes; {} files, {} dirs, {} data blocks",
        sb.total_blocks,
        sb.total_blocks as u64 * BLOCK_SIZE as u64 / 1024 / 1024,
        sb.data_start,
        sb.inode_count,
        stats.files,
        stats.dirs,
        stats.data_blocks
    );
    println!(
        "  bitmaps: {} blocks allocated, {} inodes allocated; superblock free: {} blocks / {} inodes",
        allocated_blocks,
        inode_bits.iter().skip(1).filter(|&&b| b != 0).count(),
        sb.free_blocks,
        sb.free_inodes
    );
    let mut shown = 0usize;
    for e in &errors {
        if shown >= 25 {
            println!("  ... {} more errors", errors.len() - shown);
            break;
        }
        println!("  ERROR {e}");
        shown += 1;
    }
    for w in warnings.iter().take(10) {
        println!("  WARN {w}");
    }
    if errors.is_empty() {
        println!("  PASS clean");
        0
    } else {
        println!("  RESULT: FAIL ({} errors, {} warnings)", errors.len(), warnings.len());
        1
    }
}

fn read_bitmap(
    fs: &mut Fs<FileDisk>,
    start: u32,
    blocks: u32,
    out: &mut [u8],
) -> Result<(), String> {
    let mut buf = [0u8; BLOCK_SIZE];
    let mut cached = u32::MAX;
    for bit in 0..out.len() {
        let byte = bit / 8;
        let blk = (byte / BLOCK_SIZE) as u32;
        if blk >= blocks {
            return Err(format!("bit {bit} outside {blocks} bitmap blocks"));
        }
        if blk != cached {
            fs.device_mut()
                .read_block(start as u64 + blk as u64, &mut buf)
                .map_err(|_| format!("read block {}", start as u64 + blk as u64))?;
            cached = blk;
        }
        out[bit] = (buf[byte % BLOCK_SIZE] >> (bit % 8)) & 1;
    }
    Ok(())
}

fn ref_block(
    b: u32,
    sb: &Superblock,
    refs: &mut [u16],
    errors: &mut Vec<String>,
    what: &str,
) {
    if b < sb.data_start || b >= sb.total_blocks {
        errors.push(format!("{what}: block {b} outside data area"));
        return;
    }
    refs[b as usize] = refs[b as usize].saturating_add(1);
}

#[allow(clippy::too_many_arguments)]
fn check_inode(
    fs: &mut Fs<FileDisk>,
    ino: u32,
    sb: &Superblock,
    seen: &mut [bool],
    refs: &mut [u16],
    errors: &mut Vec<String>,
    warnings: &mut Vec<String>,
    stats: &mut CheckStats,
    path: &str,
) {
    if ino == 0 || ino as usize >= seen.len() {
        errors.push(format!("{path}: inode {ino} outside 1..{}", sb.inode_count));
        return;
    }
    if seen[ino as usize] {
        errors.push(format!("{path}: inode {ino} referenced more than once"));
        return;
    }
    seen[ino as usize] = true;
    let inode = match fs.read_inode(ino) {
        Ok(i) => i,
        Err(e) => {
            errors.push(format!("{path}: read inode {ino}: {e:?}"));
            return;
        }
    };
    let is_dir = inode.is_dir();
    if is_dir {
        stats.dirs += 1;
        if inode.size as usize % BLOCK_SIZE != 0 {
            errors.push(format!("{path}: directory size {} not block aligned", inode.size));
        }
    } else if inode.is_file() {
        stats.files += 1;
    } else {
        errors.push(format!("{path}: inode {ino} has unsupported mode {:#x}", inode.mode));
        return;
    }
    if inode.size as usize > 256 * 1024 * 1024 {
        errors.push(format!("{path}: size {} exceeds the 256 MiB cap", inode.size));
    }
    let blocks = if is_dir {
        inode.size as usize / BLOCK_SIZE
    } else {
        (inode.size as usize + BLOCK_SIZE - 1) / BLOCK_SIZE
    };
    if blocks > 12 + 1024 + 1024 * 1024 {
        errors.push(format!("{path}: logical block count {blocks} exceeds the block map"));
        return;
    }

    for lb in 0..blocks.min(12) {
        let b = inode.direct[lb];
        if b == 0 {
            if is_dir {
                errors.push(format!("{path}: directory hole at logical block {lb}"));
            } else {
                warnings.push(format!("{path}: file hole at logical block {lb}"));
            }
        } else {
            ref_block(b, sb, refs, errors, &format!("{path}: direct[{lb}]"));
            stats.data_blocks += 1;
        }
    }

    if blocks > 12 {
        let need = blocks.min(12 + 1024);
        if inode.indirect == 0 {
            if is_dir {
                errors.push(format!("{path}: missing indirect block for logical {need}"));
            } else {
                warnings.push(format!("{path}: file hole for indirect range"));
            }
        } else {
            ref_block(inode.indirect, sb, refs, errors, &format!("{path}: indirect"));
            let mut buf = [0u8; BLOCK_SIZE];
            if fs.device_mut().read_block(inode.indirect as u64, &mut buf).is_err() {
                errors.push(format!("{path}: unreadable indirect block {}", inode.indirect));
            } else {
                for lb in 12..need {
                    let b = u32::from_le_bytes([
                        buf[(lb - 12) * 4],
                        buf[(lb - 12) * 4 + 1],
                        buf[(lb - 12) * 4 + 2],
                        buf[(lb - 12) * 4 + 3],
                    ]);
                    if b == 0 {
                        if is_dir {
                            errors.push(format!("{path}: directory hole at logical block {lb}"));
                        } else {
                            warnings.push(format!("{path}: file hole at logical block {lb}"));
                        }
                    } else {
                        ref_block(b, sb, refs, errors, &format!("{path}: indirect[{lb}]"));
                        stats.data_blocks += 1;
                    }
                }
            }
        }
    }

    if blocks > 12 + 1024 {
        let need = blocks.min(12 + 1024 + 1024 * 1024);
        if inode.double_indirect == 0 {
            if is_dir {
                errors.push(format!("{path}: missing double-indirect block"));
            } else {
                warnings.push(format!("{path}: file hole for double-indirect range"));
            }
        } else {
            ref_block(inode.double_indirect, sb, refs, errors, &format!("{path}: double-indirect"));
            let mut top = [0u8; BLOCK_SIZE];
            if fs
                .device_mut()
                .read_block(inode.double_indirect as u64, &mut top)
                .is_err()
            {
                errors.push(format!(
                    "{path}: unreadable double-indirect block {}",
                    inode.double_indirect
                ));
            } else {
                for lb in (12 + 1024)..need {
                    let idx = lb - 12 - 1024;
                    let group = idx / 1024;
                    let slot = idx % 1024;
                    let l2 = u32::from_le_bytes([
                        top[group * 4],
                        top[group * 4 + 1],
                        top[group * 4 + 2],
                        top[group * 4 + 3],
                    ]);
                    if l2 == 0 {
                        if is_dir {
                            errors.push(format!("{path}: directory hole at logical block {lb}"));
                        } else {
                            warnings.push(format!("{path}: file hole at logical block {lb}"));
                        }
                        continue;
                    }
                    ref_block(l2, sb, refs, errors, &format!("{path}: double[{group}]"));
                    let mut sec = [0u8; BLOCK_SIZE];
                    if fs.device_mut().read_block(l2 as u64, &mut sec).is_err() {
                        errors.push(format!("{path}: unreadable level-2 block {l2}"));
                        continue;
                    }
                    let b = u32::from_le_bytes([
                        sec[slot * 4],
                        sec[slot * 4 + 1],
                        sec[slot * 4 + 2],
                        sec[slot * 4 + 3],
                    ]);
                    if b == 0 {
                        if is_dir {
                            errors.push(format!("{path}: directory hole at logical block {lb}"));
                        } else {
                            warnings.push(format!("{path}: file hole at logical block {lb}"));
                        }
                    } else {
                        ref_block(b, sb, refs, errors, &format!("{path}: double[{lb}]"));
                        stats.data_blocks += 1;
                    }
                }
            }
        }
    }

    if inode.indirect != 0 && blocks <= 12 {
        warnings.push(format!("{path}: unused indirect block {}", inode.indirect));
    }
    if inode.double_indirect != 0 && blocks <= 12 + 1024 {
        warnings.push(format!(
            "{path}: unused double-indirect block {}",
            inode.double_indirect
        ));
    }

    if is_dir {
        let mut entries: Vec<(u32, Vec<u8>)> = Vec::new();
        if let Err(e) = fs.list(ino, |e| entries.push((e.ino, e.name.to_vec()))) {
            errors.push(format!("{path}: list directory: {e:?}"));
        }
        let mut dir_names = std::collections::BTreeSet::new();
        for (child, name) in entries {
            if name == b"." || name == b".." {
                continue;
            }
            if name.is_empty() || name.len() > 255 || name.contains(&b'/') {
                errors.push(format!("{path}: invalid directory name"));
                continue;
            }
            if !dir_names.insert(name.clone()) {
                errors.push(format!(
                    "{path}: duplicate directory name {}",
                    String::from_utf8_lossy(&name)
                ));
                continue;
            }
            if child == 0 || child as usize >= seen.len() {
                errors.push(format!(
                    "{path}/{}: child inode {child} outside range",
                    String::from_utf8_lossy(&name)
                ));
                continue;
            }
            let child_path = format!(
                "{}/{}",
                path.trim_end_matches('/'),
                String::from_utf8_lossy(&name)
            );
            match fs.read_inode(child) {
                Ok(_) => {}
                Err(e) => {
                    errors.push(format!("{child_path}: read inode {child}: {e:?}"));
                    continue;
                }
            }
            check_inode(
                fs,
                child,
                sb,
                seen,
                refs,
                errors,
                warnings,
                stats,
                &child_path,
            );
        }
    }
}

fn inspect_image(path: &str) -> i32 {
    let disk = match FileDisk::open(Path::new(path)) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("hostfs: {path}: {e}");
            return 1;
        }
    };
    let mut fs = match Fs::mount(disk) {
        Ok(f) => f,
        Err(e) => {
            println!(
                "FerrumFS check: {path}\n  ERROR mount/validation failed: {e:?}\n  RESULT: FAIL (1 errors, 0 warnings)"
            );
            return 1;
        }
    };
    let sb = *fs.superblock();
    println!(
        "FerrumFS v{}: {} blocks ({} MiB), {} inodes, data_start={}, free={} blocks / {} inodes",
        sb.version,
        sb.total_blocks,
        sb.total_blocks as u64 * BLOCK_SIZE as u64 / 1024 / 1024,
        sb.inode_count,
        sb.data_start,
        sb.free_blocks,
        sb.free_inodes
    );
    let root = match fs.lookup("/") {
        Ok(i) => i,
        Err(e) => {
            eprintln!("hostfs: lookup /: {e:?}");
            return 1;
        }
    };
    let st = fs.stat(root).unwrap();
    println!("root inode {}: mode={:#06x} links={} size={}", st.ino, st.mode, st.links, st.size);
    dump_dir(&mut fs, root, "", 0);
    0
}

fn put_image(image: &str, host_path: &str, guest_path: &str) -> i32 {
    let disk = match FileDisk::open(Path::new(image)) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("hostfs: {image}: {e}");
            return 1;
        }
    };
    let mut fs = match Fs::mount(disk) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("hostfs: {image}: mount failed: {e:?}");
            return 1;
        }
    };
    let data = match std::fs::read(host_path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("hostfs: {host_path}: {e}");
            return 1;
        }
    };
    let guest = guest_path.trim_start_matches('/');
    if guest.is_empty() {
        eprintln!("hostfs: empty guest path");
        return 1;
    }
    let (parent_path, name) = match guest.rsplit_once('/') {
        Some((p, n)) => (p, n),
        None => ("", guest),
    };
    let parent = if parent_path.is_empty() {
        match fs.lookup("/") {
            Ok(i) => i,
            Err(e) => {
                eprintln!("hostfs: lookup /: {e:?}");
                return 1;
            }
        }
    } else {
        match fs.mkdir_p(&format!("/{parent_path}")) {
            Ok(i) => i,
            Err(e) => {
                eprintln!("hostfs: mkdir /{parent_path}: {e:?}");
                return 1;
            }
        }
    };
    let full = format!("/{guest}");
    let ino = match fs.lookup(&full) {
        Ok(i) => i,
        Err(_) => match fs.create_file(parent, name) {
            Ok(i) => i,
            Err(e) => {
                eprintln!("hostfs: create {full}: {e:?}");
                return 1;
            }
        },
    };
    if let Err(e) = fs.write_file(ino, &data) {
        eprintln!("hostfs: write {full}: {e:?}");
        return 1;
    }
    // Preserve the executable/permission bits of the host file.  The VFS uses
    // them for Linux `execve`, so a 0644 image would be non-executable.
    let mode = std::fs::metadata(host_path)
        .map(|m| (m.permissions().mode() & 0o777) as u16)
        .unwrap_or(0o644);
    if let Err(e) = fs.set_meta(ino, mode, 0, 0) {
        eprintln!("hostfs: chmod {full}: {e:?}");
        return 1;
    }
    if let Err(e) = fs.sync() {
        eprintln!("hostfs: sync: {e:?}");
        return 1;
    }
    println!("put: {full} ({} bytes, inode {ino})", data.len());
    0
}

fn get_image(image: &str, guest_path: &str, host_path: &str) -> i32 {
    let disk = match FileDisk::open(Path::new(image)) {
        Ok(d) => d,
        Err(e) => { eprintln!("hostfs: {image}: {e}"); return 1; }
    };
    let mut fs = match Fs::mount(disk) {
        Ok(f) => f,
        Err(e) => { eprintln!("hostfs: {image}: mount failed: {e:?}"); return 1; }
    };
    let ino = match fs.lookup(guest_path) {
        Ok(i) => i,
        Err(e) => { eprintln!("hostfs: lookup {guest_path}: {e:?}"); return 1; }
    };
    let size = match fs.stat(ino) {
        Ok(s) => s.size as usize,
        Err(e) => { eprintln!("hostfs: stat {guest_path}: {e:?}"); return 1; }
    };
    let mut data = vec![0u8; size];
    let mut off = 0usize;
    while off < size {
        match fs.read_at(ino, off as u32, &mut data[off..]) {
            Ok(0) => break,
            Ok(n) => off += n,
            Err(e) => { eprintln!("hostfs: read {guest_path}: {e:?}"); return 1; }
        }
    }
    data.truncate(off);
    if let Err(e) = std::fs::write(host_path, &data) {
        eprintln!("hostfs: write {host_path}: {e}");
        return 1;
    }
    println!("get: {guest_path} -> {host_path} ({off} bytes)");
    0
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut image = None;
    let mut check = false;
    let mut put: Option<(String, String)> = None;
    let mut get: Option<(String, String)> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--image" if i + 1 < args.len() => {
                image = Some(args[i + 1].clone());
                i += 2;
            }
            "--check" => {
                check = true;
                i += 1;
            }
            "--put" if i + 2 < args.len() => {
                put = Some((args[i + 1].clone(), args[i + 2].clone()));
                i += 3;
            }
            "--get" if i + 2 < args.len() => {
                get = Some((args[i + 1].clone(), args[i + 2].clone()));
                i += 3;
            }
            "-h" | "--help" => {
                println!("usage: hostfs [--image FILE] [--check] [--put HOSTFILE GUESTPATH] [--get GUESTPATH HOSTFILE]");
                println!("  --image FILE   mount a FerrumFS image and dump its tree");
                println!("  --check        validate inode/block bitmaps and every reference");
                println!("  --put H F      copy host file H into the image at guest path F");
                println!("  --get F H      copy guest path F out of the image to host file H");
                return;
            }
            other => {
                eprintln!("hostfs: unknown argument {other}");
                std::process::exit(2);
            }
        }
    }
    if let Some(path) = image {
        if check {
            std::process::exit(check_image(&path));
        }
        if let Some((host, guest)) = put {
            std::process::exit(put_image(&path, &host, &guest));
        }
        if let Some((guest, host)) = get {
            std::process::exit(get_image(&path, &guest, &host));
        }
        std::process::exit(inspect_image(&path));
    }
    println!("hostfs test binary. Run `cargo test` for the FerrumFS test suite,");
    println!("or `hostfs --image FILE` to inspect an image.");
}
