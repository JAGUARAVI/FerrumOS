//! Kernel-side mount of the persistent FerrumFS partition (MBR type 0x99)
//! over the Rust ATA PIO driver.

use crate::ata::{Ata, PARTITION_TYPE_FERRUMFS};
use crate::ferrumfs::{BlockDevice, BlockError, DirEntry, Fs, FsError, Stat, BLOCK_SIZE};
use crate::sync::IrqSpinLock;
use core::sync::atomic::{AtomicBool, Ordering};

pub struct OwnedBlock {
    ata: Ata,
    start_lba: u32,
    blocks: u32,
}

impl OwnedBlock {
    fn new(ata: Ata, start_lba: u32, sectors: u32) -> Option<Self> {
        if sectors < 8 {
            return None;
        }
        let blocks = sectors / 8;
        Some(OwnedBlock {
            ata,
            start_lba,
            blocks,
        })
    }
}

impl BlockDevice for OwnedBlock {
    fn block_count(&mut self) -> u64 {
        self.blocks as u64
    }

    fn read_block(&mut self, lba: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), BlockError> {
        if lba >= self.blocks as u64 {
            return Err(BlockError::OutOfRange);
        }
        let start = self
            .start_lba
            .checked_add((lba as u32).checked_mul(8).ok_or(BlockError::OutOfRange)?)
            .ok_or(BlockError::OutOfRange)?;
        self.ata
            .read_sectors(start, 8, &mut buf[..])
            .map_err(|_| BlockError::Io)
    }

    fn write_block(&mut self, lba: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), BlockError> {
        if lba >= self.blocks as u64 {
            return Err(BlockError::OutOfRange);
        }
        let start = self
            .start_lba
            .checked_add((lba as u32).checked_mul(8).ok_or(BlockError::OutOfRange)?)
            .ok_or(BlockError::OutOfRange)?;
        self.ata
            .write_sectors(start, 8, &buf[..])
            .map_err(|_| BlockError::Io)
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        self.ata.flush().map_err(|_| BlockError::Io)
    }
}

static DISK_LOCK: IrqSpinLock = IrqSpinLock::new();
static MOUNTED: AtomicBool = AtomicBool::new(false);
static mut FS: Option<Fs<OwnedBlock>> = None;

pub fn init() -> bool {
    let Some(ata) = Ata::init() else {
        crate::kprintln!("  disk: no ATA drive; persistent filesystem disabled");
        return false;
    };
    let Some((start, sectors)) = ata.find_partition(PARTITION_TYPE_FERRUMFS) else {
        crate::kprintln!("  disk: ATA present, no FerrumFS partition (type 0x99)");
        return false;
    };
    let Some(dev) = OwnedBlock::new(ata, start, sectors) else {
        crate::kprintln!("  disk: invalid FerrumFS partition");
        return false;
    };
    let mut fs = match Fs::mount(dev) {
        Ok(fs) => fs,
        Err(e) => {
            crate::kprintln!("  disk: FerrumFS mount failed ({:?})", e);
            return false;
        }
    };
    fs.set_time(0);
    let free_blocks = fs.free_blocks();
    let free_inodes = fs.free_inodes();
    let _g = DISK_LOCK.lock();
    unsafe {
        FS = Some(fs);
    }
    MOUNTED.store(true, Ordering::SeqCst);
    crate::kprintln!(
        "  disk: FerrumFS mounted at /disk ({} MiB, {} blocks free, {} inodes free)",
        (sectors as u64 * 512) / 1024 / 1024,
        free_blocks,
        free_inodes
    );
    true
}

pub fn mounted() -> bool {
    MOUNTED.load(Ordering::SeqCst)
}

fn with_fs<R>(f: impl FnOnce(&mut Fs<OwnedBlock>) -> R) -> Option<R> {
    if !mounted() {
        return None;
    }
    let _g = DISK_LOCK.lock();
    unsafe {
        let fs = (*core::ptr::addr_of_mut!(FS)).as_mut()?;
        Some(f(fs))
    }
}

pub fn stat_ino(ino: u32) -> Option<Stat> {
    with_fs(|fs| fs.stat(ino).ok())?
}

pub fn read_ino(ino: u32, offset: u32, out: &mut [u8]) -> Result<usize, FsError> {
    with_fs(|fs| fs.read_at(ino, offset, out)).unwrap_or(Err(FsError::Io))
}

pub fn lookup(path: &str) -> Option<Stat> {
    with_fs(|fs| fs.lookup(path).ok().and_then(|ino| fs.stat(ino).ok()))?
}

pub fn read(path: &str, out: &mut [u8]) -> Result<usize, FsError> {
    with_fs(|fs| {
        let ino = fs.lookup(path)?;
        let st = fs.stat(ino)?;
        if st.mode & crate::ferrumfs::S_IFMT == crate::ferrumfs::S_IFDIR {
            return Err(FsError::NotDirectory);
        }
        let mut total = 0usize;
        while total < out.len() {
            let n = fs.read_at(ino, total as u32, &mut out[total..])?;
            if n == 0 {
                break;
            }
            total += n;
        }
        Ok(total)
    })
    .unwrap_or(Err(FsError::Io))
}

pub fn write(path: &str, data: &[u8]) -> Result<(), FsError> {
    with_fs(|fs| {
        let ino = match fs.lookup(path) {
            Ok(i) => i,
            Err(FsError::NotFound) => {
                let (parent, name) = fs.parent_of(path)?;
                fs.create_file(parent, name)?
            }
            Err(e) => return Err(e),
        };
        fs.write_file(ino, data)?;
        fs.sync()
    })
    .unwrap_or(Err(FsError::Io))
}

pub fn create_dir(path: &str) -> Result<(), FsError> {
    with_fs(|fs| fs.mkdir_p(path).map(|_| ())).unwrap_or(Err(FsError::Io))
}

pub fn unlink(path: &str) -> Result<(), FsError> {
    with_fs(|fs| {
        let (parent, name) = fs.parent_of(path)?;
        fs.unlink(parent, name)
    })
    .unwrap_or(Err(FsError::Io))
}

pub fn list<F: FnMut(&str, u32, bool)>(path: &str, mut callback: F) -> Result<(), FsError> {
    with_fs(|fs| {
        let dir = fs.lookup(path)?;
        fs.list(dir, |e: DirEntry<'_>| {
            if let Ok(name) = core::str::from_utf8(e.name) {
                callback(name, e.ino, e.file_type == crate::ferrumfs::FT_DIR);
            }
        })
    })
    .unwrap_or(Err(FsError::Io))
}

pub fn info() -> Option<(u32, u32, u32, u32)> {
    with_fs(|fs| {
        (
            fs.free_blocks(),
            fs.free_inodes(),
            fs.total_blocks(),
            fs.inode_count(),
        )
    })
}
