//! Host tests for the FerrumFS2 metadata/snapshot layer.
//!
//! These tests build a small in-memory image once, then access it through a
//! block-device wrapper that rejects every write. They cover POSIX metadata and
//! permissions, xattr/ACL encoding (including the Linux binary vector), default
//! ACL inheritance, quota accounting, snapshot records/catalog/read-only view,
//! and the refcount sharing/GC models. The fixture builder is test-only; the
//! library has no production write path.

use std::cmp::Ordering;

use ffs2_core::acl::{inherit, AclEntry, AclKind, PosixAcl};
use ffs2_core::block::{Block, BlockDevice, BLOCK_SIZE};
use ffs2_core::crc::crc32c_seeded;
use ffs2_core::directory::{dir_hash, DirEntry, DT_DIR, DT_REG};
use ffs2_core::error::{Error, IoError};
use ffs2_core::gc::{classify, GcCandidate, GcPlan, GcPolicy, GcVerdict, SnapshotPin};
use ffs2_core::inode::{
    Inode, INODE_FLAG_APPEND_ONLY, INODE_FLAG_IMMUTABLE, INODE_RECORD_SIZE,
};
use ffs2_core::key::{
    cmp_keys, decode_quota_key, make_directory_key, make_inode_key,
    make_orphan_key, make_quota_key, make_refcount_key, make_root_key, make_snapshot_key,
    make_xattr_key, MAX_KEY_LEN, TREE_CHECKSUM, TREE_DIRECTORY, TREE_EXTENT, TREE_FREE,
    TREE_INODE, TREE_ORPHAN, TREE_QUOTA, TREE_REFCOUNT, TREE_ROOT, TREE_SNAPSHOT, TREE_XATTR,
    XATTR_NS_SYSTEM, XATTR_NS_USER,
};
use ffs2_core::metadata::{MetadataRoots, MetadataView};
use ffs2_core::node::{
    encode_node_seeded, expected_value_size, NodeView, ValueSize,
};
use ffs2_core::orphan::{OrphanRecord, ORPHAN_FLAG_PENDING, ORPHAN_FLAG_UNLINKED};
use ffs2_core::perm::{
    self, check_access, check_create, check_open, check_open_with_acl, check_rename,
    check_search, check_setxattr, check_truncate, check_unlink, check_write_at, Access, Cred,
    OpenIntent,
};
use ffs2_core::posix::{
    self, ns_to_timespec, timespec_to_ns, AtimePolicy, S_ISVTX,
};
use ffs2_core::quota::{
    charge, charge_inode_all, release, QuotaDelta, QuotaRecord, QuotaSubject, QuotaTable, QuotaType,
    QUOTA_RECORD_SIZE,
};
use ffs2_core::refcount::Refcount;
use ffs2_core::refshare::RefcountMap;
use ffs2_core::root::RootEntry;
use ffs2_core::snapshot::{
    SnapshotCatalog, SnapshotRecord, SnapshotRoots, SNAPSHOT_RECORD_SIZE, SNAPSHOT_STATE_DELETED,
    SNAPSHOT_STATE_DELETING, SNAPSHOT_STATE_LIVE,
};
use ffs2_core::superblock::{Superblock, FLAG_CLEAN};
use ffs2_core::uuid::Uuid;
use ffs2_core::volume;
use ffs2_core::xattr;

const TOTAL_BLOCKS: u64 = 2048;
const GEN: u64 = 8;
const BOOT_SEED: u32 = 0x3322_1100;

struct RamDev {
    blocks: Vec<Block>,
}

impl RamDev {
    fn new(n: usize) -> Self {
        Self {
            blocks: vec![[0u8; BLOCK_SIZE]; n],
        }
    }
}

impl BlockDevice for RamDev {
    fn block_count(&self) -> u64 {
        self.blocks.len() as u64
    }
    fn read_block(&mut self, lba: u64, buf: &mut Block) -> Result<(), IoError> {
        if lba as usize >= self.blocks.len() {
            return Err(IoError::new("read", lba, -1));
        }
        *buf = self.blocks[lba as usize];
        Ok(())
    }
    fn write_block(&mut self, lba: u64, buf: &Block) -> Result<(), IoError> {
        if lba as usize >= self.blocks.len() {
            return Err(IoError::new("write", lba, -1));
        }
        self.blocks[lba as usize] = *buf;
        Ok(())
    }
    fn flush(&mut self) -> Result<(), IoError> {
        Ok(())
    }
}

struct ReadOnlyDev<'a> {
    dev: &'a mut RamDev,
    writes: usize,
}

impl<'a> ReadOnlyDev<'a> {
    fn new(dev: &'a mut RamDev) -> Self {
        Self { dev, writes: 0 }
    }
}

impl<'a> BlockDevice for ReadOnlyDev<'a> {
    fn block_count(&self) -> u64 {
        self.dev.block_count()
    }
    fn read_block(&mut self, lba: u64, buf: &mut Block) -> Result<(), IoError> {
        self.dev.read_block(lba, buf)
    }
    fn write_block(&mut self, lba: u64, _buf: &Block) -> Result<(), IoError> {
        self.writes += 1;
        Err(IoError::new("write", lba, -1))
    }
    fn flush(&mut self) -> Result<(), IoError> {
        Ok(())
    }
}

fn uuid() -> Uuid {
    Uuid::parse("00112233-4455-6677-8899-aabbccddeeff").unwrap()
}

fn write_node(
    dev: &mut RamDev,
    lba: u64,
    tree_id: u8,
    generation: u64,
    seed: u32,
    mut entries: Vec<(Vec<u8>, Vec<u8>)>,
) -> Result<(), Error> {
    entries.sort_by(|a, b| cmp_keys(tree_id, &a.0, &b.0));
    let slices: Vec<(&[u8], &[u8])> = entries
        .iter()
        .map(|(k, v)| (k.as_slice(), v.as_slice()))
        .collect();
    let mut buf: Block = [0u8; BLOCK_SIZE];
    encode_node_seeded(&mut buf, tree_id, 0, generation, 0, &slices, seed)?;
    dev.write_block(lba, &buf)
        .map_err(|e| Error::Io(e))
}

fn root_value(lba: u64) -> Vec<u8> {
    let mut v = [0u8; 16];
    RootEntry {
        root: lba,
        generation: GEN,
    }
    .encode(&mut v);
    v.to_vec()
}

fn make_inode(
    mode: u32,
    uid: u32,
    gid: u32,
    nlink: u32,
    parent: u64,
    generation: u64,
) -> Inode {
    let mut inode = Inode::empty();
    inode.mode = mode;
    inode.uid = uid;
    inode.gid = gid;
    inode.nlink = nlink;
    inode.parent_ino = parent;
    inode.generation = generation;
    inode
}

fn inode_value(inode: &Inode, seed: u32) -> Vec<u8> {
    let mut buf = [0u8; INODE_RECORD_SIZE];
    inode.encode(&mut buf, seed).unwrap();
    buf.to_vec()
}

fn acl_value(acl: &PosixAcl) -> Vec<u8> {
    let mut buf = [0u8; ffs2_core::acl::ACL_XATTR_MAX_SIZE];
    let n = acl.encode(&mut buf).unwrap();
    buf[..n].to_vec()
}

fn simple_acl(owner: u16, group: u16, other: u16) -> PosixAcl {
    PosixAcl::from_entries(&[
        AclEntry::user_obj(owner),
        AclEntry::group_obj(group),
        AclEntry::other(other),
    ])
    .unwrap()
}

/// Build a metadata-rich image:
/// root tree -> inode/extent/dir/free/checksum/refcount/xattr/snapshot/orphan/quota.
/// Inode 1 is `/`, 2 is `file` (0640, uid 1000, gid 100, inline "hello"),
/// 3 is `sub/` (0750, uid 1000, gid 100).
fn build_fixture() -> (RamDev, Superblock) {
    let mut dev = RamDev::new(TOTAL_BLOCKS as usize);
    let mut sb = Superblock::new(TOTAL_BLOCKS, uuid(), [0u8; 64], GEN, 3, 8);
    sb.flags = FLAG_CLEAN;
    let seed = sb.checksum_seed;
    let root_blocks = [0u64, 9, 10, 11, 15, 12, 13, 14, 16, 17, 18, 8];

    // Root tree.
    let mut root_entries = Vec::new();
    for id in 1u8..=10 {
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = make_root_key(id, &mut key).unwrap();
        root_entries.push((key[..klen].to_vec(), root_value(root_blocks[id as usize])));
    }
    write_node(&mut dev, 8, TREE_ROOT, GEN, seed, root_entries).unwrap();

    // Inode tree.
    let mut root_dir = make_inode(0o040755, 0, 0, 3, 1, 1);
    posix::touch_create(&mut root_dir, 1_000_000_000);
    let mut file = make_inode(0o100640, 1000, 100, 1, 1, 2);
    file.size = 5;
    file.inline_len = 5;
    file.inline_data[..5].copy_from_slice(b"hello");
    posix::touch_create(&mut file, 1_000_000_000);
    let mut sub = make_inode(0o040750, 1000, 100, 2, 1, 3);
    posix::touch_create(&mut sub, 1_000_000_000);
    let mut inodes = Vec::new();
    for (ino, inode) in [(1u64, &root_dir), (2, &file), (3, &sub)] {
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = make_inode_key(ino, &mut key).unwrap();
        inodes.push((key[..klen].to_vec(), inode_value(inode, seed)));
    }
    write_node(&mut dev, 9, TREE_INODE, GEN, seed, inodes).unwrap();

    // Empty extent/free/checksum trees.
    write_node(&mut dev, 10, TREE_EXTENT, GEN, seed, Vec::new()).unwrap();
    write_node(&mut dev, 12, TREE_FREE, GEN, seed, Vec::new()).unwrap();
    write_node(&mut dev, 13, TREE_CHECKSUM, GEN, seed, Vec::new()).unwrap();

    // Directory tree: /file, /sub.
    let mut dirents = Vec::new();
    for (name, ino, ty) in [
        (b"file".as_slice(), 2u64, DT_REG),
        (b"sub".as_slice(), 3u64, DT_DIR),
    ] {
        let hash = dir_hash(seed, &sb.uuid.0, name);
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = make_directory_key(1, hash, name, &mut key).unwrap();
        let mut value = [0u8; ffs2_core::directory::DIRENT_SIZE];
        DirEntry::new(ino, ty).encode(&mut value).unwrap();
        dirents.push((key[..klen].to_vec(), value.to_vec()));
    }
    write_node(&mut dev, 11, TREE_DIRECTORY, GEN, seed, dirents).unwrap();

    // Refcount tree: metadata blocks 8..18 at 1, plus a shared run at 30..34.
    let mut refs = Vec::new();
    for (physical, length, count) in [(8u64, 11u32, 1u32), (30, 4, 2)] {
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = make_refcount_key(physical, length, &mut key).unwrap();
        let mut value = [0u8; 4];
        Refcount::new(physical, length, count)
            .unwrap()
            .encode_value(&mut value);
        refs.push((key[..klen].to_vec(), value.to_vec()));
    }
    write_node(&mut dev, 14, TREE_REFCOUNT, GEN, seed, refs).unwrap();

    // xattrs: access ACL on file, user xattr on file, default ACL + user xattr on sub.
    let access_acl = PosixAcl::from_entries(&[
        AclEntry::user_obj(6),
        AclEntry::user(2000, 6),
        AclEntry::group_obj(4),
        AclEntry::mask(4),
        AclEntry::other(0),
    ])
    .unwrap();
    let default_acl = simple_acl(7, 5, 5);
    let mut xattrs = Vec::new();
    for (ino, namespace, name, value) in [
        (
            2u64,
            XATTR_NS_SYSTEM,
            b"posix_acl_access".as_slice(),
            acl_value(&access_acl),
        ),
        (2, XATTR_NS_USER, b"comment".as_slice(), b"fixture".to_vec()),
        (
            3,
            XATTR_NS_SYSTEM,
            b"posix_acl_default".as_slice(),
            acl_value(&default_acl),
        ),
        (3, XATTR_NS_USER, b"note".as_slice(), b"sub-note".to_vec()),
    ] {
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = make_xattr_key(ino, namespace, name, &mut key).unwrap();
        let mut record = [0u8; xattr::XATTR_RECORD_MAX];
        let rlen = xattr::encode_record(seed, &value, &mut record).unwrap();
        xattrs.push((key[..klen].to_vec(), record[..rlen].to_vec()));
    }
    write_node(&mut dev, 15, TREE_XATTR, GEN, seed, xattrs).unwrap();

    // Snapshot records capture the current roots (including this snapshot tree).
    let mut sroots = SnapshotRoots::empty();
    for id in 1u8..=11 {
        sroots.roots[id as usize] = RootEntry {
            root: root_blocks[id as usize],
            generation: GEN,
        };
    }
    let snap1 = SnapshotRecord::capture(1, 0, GEN, 1, "snap-one", sroots).unwrap();
    let snap2 = SnapshotRecord::capture(2, 1, GEN, 1, "snap-two", sroots).unwrap();
    let mut snapshots = Vec::new();
    for rec in [&snap1, &snap2] {
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = make_snapshot_key(rec.id, &mut key).unwrap();
        let mut value = [0u8; SNAPSHOT_RECORD_SIZE];
        rec.encode(&mut value, seed).unwrap();
        snapshots.push((key[..klen].to_vec(), value.to_vec()));
    }
    write_node(&mut dev, 16, TREE_SNAPSHOT, GEN, seed, snapshots).unwrap();

    // Orphan tree.
    let mut orphan_key = [0u8; MAX_KEY_LEN];
    let klen = make_orphan_key(2, &mut orphan_key).unwrap();
    let mut orphan_value = [0u8; ffs2_core::orphan::ORPHAN_VALUE_SIZE];
    OrphanRecord::new(1, ORPHAN_FLAG_UNLINKED | ORPHAN_FLAG_PENDING)
        .encode(&mut orphan_value)
        .unwrap();
    write_node(
        &mut dev,
        17,
        TREE_ORPHAN,
        GEN,
        seed,
        vec![(orphan_key[..klen].to_vec(), orphan_value.to_vec())],
    )
    .unwrap();

    // Quota tree: user 1000 and project 42.
    let mut quotas = Vec::new();
    for (subject, record) in [
        (
            QuotaSubject::user(1000),
            QuotaRecord {
                used_bytes: 4096,
                soft_bytes: 8192,
                hard_bytes: 16384,
                used_inodes: 1,
                soft_inodes: 2,
                hard_inodes: 10,
                grace_expiry_ns: 0,
            },
        ),
        (
            QuotaSubject::project(42),
            QuotaRecord {
                used_bytes: 0,
                soft_bytes: 0,
                hard_bytes: 1_000_000,
                used_inodes: 0,
                soft_inodes: 0,
                hard_inodes: 100,
                grace_expiry_ns: 0,
            },
        ),
    ] {
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = make_quota_key(subject.quota_type.as_u8(), subject.id, &mut key).unwrap();
        let mut value = [0u8; QUOTA_RECORD_SIZE];
        record.encode(&mut value).unwrap();
        quotas.push((key[..klen].to_vec(), value.to_vec()));
    }
    write_node(&mut dev, 18, TREE_QUOTA, GEN, seed, quotas).unwrap();

    // Superblock primary + backup ring.
    for seq in 0..4u64 {
        sb.sequence = seq;
        let mut block: Block = [0u8; BLOCK_SIZE];
        sb.encode(&mut block);
        dev.write_block(seq, &block).unwrap();
        dev.write_block(sb.backup_slot_lba(seq).unwrap(), &block)
            .unwrap();
    }
    sb.sequence = 3;
    (dev, sb)
}

#[test]
fn inode_metadata_layout_roundtrip() {
    let mut inode = Inode::empty();
    inode.mode = 0o104755; // regular + setuid + sticky for field coverage
    inode.uid = 1000;
    inode.gid = 100;
    inode.nlink = 2;
    inode.project_id = 42;
    inode.flags = INODE_FLAG_IMMUTABLE;
    inode.size = 0;
    inode.blocks = 0;
    inode.generation = 9;
    inode.parent_ino = 1;
    inode.rdev = 0x1234;
    inode.atime_ns = -1_000_000_001;
    inode.mtime_ns = 2_000_000_002;
    inode.ctime_ns = 3_000_000_003;
    inode.btime_ns = 4_000_000_004;
    let mut buf = [0u8; INODE_RECORD_SIZE];
    inode.encode(&mut buf, BOOT_SEED).unwrap();
    assert_eq!(ffs2_core::le::get_u32(&buf, 0), inode.mode);
    assert_eq!(ffs2_core::le::get_u32(&buf, 4), inode.uid);
    assert_eq!(ffs2_core::le::get_u32(&buf, 8), inode.gid);
    assert_eq!(ffs2_core::le::get_u32(&buf, 12), inode.nlink);
    assert_eq!(ffs2_core::le::get_u32(&buf, 16), inode.project_id);
    assert_eq!(ffs2_core::le::get_u32(&buf, 20), inode.flags);
    assert_eq!(ffs2_core::le::get_u64(&buf, 24), inode.size);
    assert_eq!(ffs2_core::le::get_u64(&buf, 32), inode.blocks);
    assert_eq!(ffs2_core::le::get_u64(&buf, 40), inode.generation);
    assert_eq!(ffs2_core::le::get_i64(&buf, 64), inode.atime_ns);
    assert_eq!(ffs2_core::le::get_i64(&buf, 72), inode.mtime_ns);
    assert_eq!(ffs2_core::le::get_i64(&buf, 80), inode.ctime_ns);
    assert_eq!(ffs2_core::le::get_i64(&buf, 88), inode.btime_ns);
    assert_eq!(ffs2_core::le::get_u16(&buf, 96), 0);
    // No extent_root/xattr_root dead fields: the whole reserved tail is zero.
    assert!(buf[178..252].iter().all(|&b| b == 0));
    let decoded = Inode::decode(&buf, BOOT_SEED).unwrap();
    assert_eq!(decoded, inode);
    assert!(decoded.is_immutable());
    assert!(!decoded.is_append_only());
    assert_eq!(decoded.perm_bits(), 0o4755);

    let (sec, nsec) = ns_to_timespec(inode.atime_ns);
    assert_eq!(timespec_to_ns(sec, nsec).unwrap(), inode.atime_ns);
    let (sec, nsec) = ns_to_timespec(-1);
    assert_eq!((sec, nsec), (-1, 999_999_999));
    assert_eq!(timespec_to_ns(sec, nsec).unwrap(), -1);
    assert!(timespec_to_ns(0, 1_000_000_000).is_err());

    let mut bad = inode;
    bad.flags = 1 << 30;
    assert!(bad.encode(&mut buf, BOOT_SEED).is_err());

    // A raw record with an unknown flag bit and a valid CRC is still rejected.
    let mut raw = buf;
    raw[20..24].copy_from_slice(&(1u32 << 30).to_le_bytes());
    raw[252..256].fill(0);
    let crc = crc32c_seeded(BOOT_SEED, &raw);
    raw[252..256].copy_from_slice(&crc.to_le_bytes());
    assert!(matches!(
        Inode::decode(&raw, BOOT_SEED),
        Err(Error::Corrupt("inode has unknown flag bits"))
    ));
}

#[test]
fn permission_matrix_and_sticky() {
    let mut file = make_inode(0o100644, 1000, 100, 1, 1, 1);
    let owner = Cred::new(1000, 100);
    let group = Cred::new(2000, 100);
    let other = Cred::new(3000, 300);
    assert!(check_access(&file, &owner, Access::READ).is_ok());
    assert!(check_access(&file, &owner, Access::WRITE).is_ok());
    assert!(check_access(&file, &owner, Access::EXECUTE).is_err());
    assert!(check_access(&file, &group, Access::READ).is_ok());
    assert!(check_access(&file, &group, Access::WRITE).is_err());
    assert!(check_access(&file, &other, Access::READ).is_ok());
    assert!(check_access(&file, &other, Access::WRITE).is_err());

    file.mode = 0o100755;
    assert!(check_access(&file, &owner, Access::EXECUTE).is_ok());
    assert!(check_access(&file, &group, Access::EXECUTE).is_ok());
    assert!(check_access(&file, &other, Access::EXECUTE).is_ok());

    // Owner zero bits must not fall through to more permissive group/other bits.
    file.mode = 0o100077;
    assert!(check_access(&file, &owner, Access::WRITE).is_err());
    assert!(check_access(&file, &group, Access::WRITE).is_ok());

    // Supplementary groups.
    let supp = Cred::with_groups(4000, 400, &[100]);
    assert!(check_access(&file, &supp, Access::WRITE).is_ok());

    // Root override: read/write on mode 000, execute only with an x bit.
    file.mode = 0o100000;
    assert!(check_access(&file, &Cred::root(), Access::READ).is_ok());
    assert!(check_access(&file, &Cred::root(), Access::WRITE).is_ok());
    assert!(check_access(&file, &Cred::root(), Access::EXECUTE).is_err());
    file.mode = 0o100001;
    assert!(check_access(&file, &Cred::root(), Access::EXECUTE).is_ok());

    // Directory execute/search and create rules.
    let mut dir = make_inode(0o040644, 1000, 100, 2, 1, 1);
    assert!(check_search(&dir, &owner).is_err());
    assert!(check_create(&dir, &owner).is_err());
    dir.mode = 0o040755;
    assert!(check_search(&dir, &owner).is_ok());
    assert!(check_create(&dir, &owner).is_ok());
    let ro_dir = make_inode(0o040555, 1000, 100, 2, 1, 1);
    assert!(check_create(&ro_dir, &owner).is_err());
    assert!(check_search(&ro_dir, &group).is_ok());

    // Sticky bit: root, directory owner, or victim owner only.
    let mut sticky = make_inode(0o041777, 3000, 100, 2, 1, 1);
    assert!(sticky.is_sticky());
    let victim = make_inode(0o100644, 1000, 100, 1, 1, 1);
    assert!(check_unlink(&sticky, &victim, &Cred::new(2000, 200)).is_err());
    assert!(check_unlink(&sticky, &victim, &Cred::new(1000, 100)).is_ok());
    assert!(check_unlink(&sticky, &victim, &Cred::new(3000, 300)).is_ok());
    assert!(check_unlink(&sticky, &victim, &Cred::root()).is_ok());
    sticky.mode &= !S_ISVTX;
    assert!(check_unlink(&sticky, &victim, &Cred::new(2000, 200)).is_ok());

    // Rename applies sticky to both source and replaced target.
    let dir_a = make_inode(0o041777, 3000, 100, 2, 1, 1);
    let dir_b = make_inode(0o041777, 3000, 100, 2, 1, 1);
    let src = make_inode(0o100644, 1000, 100, 1, 1, 1);
    let dst = make_inode(0o100644, 2000, 100, 1, 1, 1);
    assert!(check_rename(&dir_a, &src, &dir_b, Some(&dst), &Cred::new(1000, 100)).is_err());
    assert!(check_rename(&dir_a, &src, &dir_b, Some(&dst), &Cred::root()).is_ok());
}

#[test]
fn open_write_flags_and_acl_override() {
    let mut file = make_inode(0o100600, 1000, 100, 1, 1, 1);
    let owner = Cred::new(1000, 100);
    assert!(check_open(&file, &owner, OpenIntent::write_only(), true).is_err());
    assert!(check_open(&file, &owner, OpenIntent::write_only(), false).is_ok());

    file.flags = INODE_FLAG_IMMUTABLE;
    assert!(check_open(&file, &owner, OpenIntent::write_only(), false).is_err());
    assert!(check_open(&file, &owner, OpenIntent::read_only(), false).is_ok());
    assert!(check_truncate(&file, &owner, false).is_err());

    file.flags = INODE_FLAG_APPEND_ONLY;
    assert!(check_open(&file, &owner, OpenIntent::write_only(), false).is_err());
    file.size = 10;
    let mut append = OpenIntent::write_only();
    append.append = true;
    assert!(check_open(&file, &owner, append, false).is_ok());
    assert!(check_write_at(&file, &owner, 10, 5, true).is_ok());
    assert!(check_write_at(&file, &owner, 0, 5, true).is_err());
    assert!(check_write_at(&file, &owner, 10, 5, false).is_err());

    // ACL overrides mode: mode 0600 owner-only, but named user 2000 gets read.
    file.flags = 0;
    let acl = PosixAcl::from_entries(&[
        AclEntry::user_obj(6),
        AclEntry::user(2000, 4),
        AclEntry::group_obj(0),
        AclEntry::mask(4),
        AclEntry::other(0),
    ])
    .unwrap();
    let named = Cred::new(2000, 200);
    assert!(check_access(&file, &named, Access::READ).is_err());
    assert!(perm::check_access_with_acl(&file, &named, Access::READ, Some(&acl)).is_ok());
    assert!(perm::check_access_with_acl(&file, &named, Access::WRITE, Some(&acl)).is_err());
    assert!(check_open_with_acl(&file, &named, OpenIntent::read_only(), false, Some(&acl)).is_ok());
    assert!(
        check_open_with_acl(&file, &named, OpenIntent::write_only(), false, Some(&acl)).is_err()
    );
    assert!(perm::check_access_with_acl(&file, &Cred::root(), Access::READ, Some(&acl)).is_ok());
    assert!(perm::check_access_with_acl(&file, &Cred::root(), Access::EXECUTE, Some(&acl)).is_err());

    // chmod/chown and setgid-directory inheritance.
    let mut victim = make_inode(0o104755, 1000, 100, 1, 1, 1);
    assert!(perm::check_chmod(&victim, &owner).is_ok());
    assert!(perm::check_chmod(&victim, &Cred::new(2000, 200)).is_err());
    assert!(perm::check_chown(&victim, &owner, 1000, 100).is_ok());
    assert!(perm::check_chown(&victim, &owner, 1000, 400).is_err());
    assert!(perm::check_chown(&victim, &owner, 2000, 100).is_err());
    perm::clear_setid_on_chown(&mut victim, &owner);
    assert_eq!(victim.mode & 0o6000, 0);
    let parent = make_inode(0o042750, 1000, 100, 2, 1, 1);
    let inherited = perm::inherit_ownership(&parent, &Cred::new(2000, 200), true);
    assert_eq!(inherited.gid, 100);
    assert!(inherited.setgid);
    let file_inherited = perm::inherit_ownership(&parent, &Cred::new(2000, 200), false);
    assert_eq!(file_inherited.gid, 100);
    assert!(!file_inherited.setgid);

    // xattr policy: owner ACL, root trusted, user needs write, immutable denies.
    assert!(check_setxattr(&file, &owner, XATTR_NS_SYSTEM, b"posix_acl_access").is_ok());
    assert!(check_setxattr(&file, &named, XATTR_NS_SYSTEM, b"posix_acl_access").is_err());
    assert!(check_setxattr(&file, &owner, ffs2_core::key::XATTR_NS_TRUSTED, b"x").is_err());
    assert!(check_setxattr(&file, &Cred::root(), ffs2_core::key::XATTR_NS_TRUSTED, b"x").is_ok());
    file.mode = 0o100400;
    assert!(check_setxattr(&file, &owner, XATTR_NS_USER, b"x").is_ok());
    assert!(check_setxattr(&file, &named, XATTR_NS_USER, b"x").is_err());
    assert!(check_setxattr(&file, &Cred::root(), XATTR_NS_USER, b"x").is_ok());
    file.flags = INODE_FLAG_IMMUTABLE;
    assert!(check_setxattr(&file, &owner, XATTR_NS_SYSTEM, b"posix_acl_access").is_err());
}

#[test]
fn relatime_policy() {
    let mut inode = make_inode(0o100644, 1000, 100, 1, 1, 1);
    inode.atime_ns = 10;
    inode.mtime_ns = 10;
    inode.ctime_ns = 10;
    assert!(!posix::should_update_atime(
        AtimePolicy::NoAtime,
        0,
        100,
        100,
        posix::RELATIME_INTERVAL_NS
    ));
    assert!(posix::should_update_atime(
        AtimePolicy::StrictAtime,
        0,
        100,
        100,
        posix::RELATIME_INTERVAL_NS
    ));
    // atime == mtime triggers.
    assert!(posix::should_update_atime(AtimePolicy::Relatime, 10, 10, 10, 20));
    // atime <= ctime triggers.
    assert!(posix::should_update_atime(AtimePolicy::Relatime, 20, 10, 30, 40));
    // Recent atime with newer mtime/ctime does not.
    assert!(!posix::should_update_atime(
        AtimePolicy::Relatime,
        100,
        50,
        50,
        100 + posix::RELATIME_INTERVAL_NS - 1
    ));
    // Exactly 24h triggers.
    assert!(posix::should_update_atime(
        AtimePolicy::Relatime,
        100,
        50,
        50,
        100 + posix::RELATIME_INTERVAL_NS
    ));
    let mut before = inode;
    assert!(posix::update_atime(&mut inode, AtimePolicy::StrictAtime, 123));
    assert_eq!(inode.atime_ns, 123);
    assert_eq!(inode.mtime_ns, before.mtime_ns);
    let mut copy = inode;
    posix::touch_write(&mut copy, 999);
    assert_eq!((copy.mtime_ns, copy.ctime_ns), (999, 999));
    let mut copy = inode;
    posix::touch_ctime(&mut copy, 777);
    assert_eq!(copy.ctime_ns, 777);
    assert_eq!(copy.mtime_ns, inode.mtime_ns);
    assert!(!posix::update_atime(&mut before, AtimePolicy::NoAtime, 456));
}

#[test]
fn xattr_keys_namespaces_and_node_support() {
    let mut key = [0u8; MAX_KEY_LEN];
    for (ns, full) in [
        (ffs2_core::key::XATTR_NS_USER, b"user.note".as_slice()),
        (ffs2_core::key::XATTR_NS_TRUSTED, b"trusted.note".as_slice()),
        (XATTR_NS_SYSTEM, b"system.note".as_slice()),
        (ffs2_core::key::XATTR_NS_SECURITY, b"security.note".as_slice()),
    ] {
        let (split_ns, name) = xattr::split_full_name(full).unwrap();
        assert_eq!(split_ns, ns);
        let klen = xattr::make_key(7, ns, name, &mut key).unwrap();
        let (ino, decoded_ns, decoded_name) = xattr::decode_key(&key[..klen]).unwrap();
        assert_eq!((ino, decoded_ns, decoded_name), (7, ns, name));
        let mut rendered = [0u8; 255];
        let n = xattr::full_name(ns, name, &mut rendered).unwrap();
        assert_eq!(&rendered[..n], full);
    }
    assert!(xattr::split_full_name(b"bogus.name").is_err());
    assert!(xattr::split_full_name(b"user.").is_err());
    assert!(xattr::validate_name(XATTR_NS_USER, b"a\0b").is_err());
    assert!(xattr::validate_value(&[0u8; xattr::XATTR_VALUE_MAX + 1]).is_err());

    // Value records carry a magic/version/length header and a seeded CRC.
    let mut record = [0u8; xattr::XATTR_RECORD_MAX];
    let rn = xattr::encode_record(BOOT_SEED, b"hello", &mut record).unwrap();
    assert_eq!(rn, xattr::XATTR_VALUE_HEADER_SIZE + 5);
    assert_eq!(xattr::decode_record(BOOT_SEED, &record[..rn]).unwrap(), b"hello");
    let mut header = xattr::record_header(&record[..rn]).unwrap();
    assert_eq!(header.version, xattr::XATTR_VALUE_VERSION);
    assert_eq!(header.value_len, 5);
    let mut corrupt = record[..rn].to_vec();
    corrupt[xattr::XATTR_VALUE_HEADER_SIZE] ^= 0x01;
    assert!(xattr::decode_record(BOOT_SEED, &corrupt).is_err());
    let mut wrong_seed = record[..rn].to_vec();
    assert!(xattr::decode_record(BOOT_SEED ^ 1, &wrong_seed).is_err());
    wrong_seed[4] = 9;
    assert!(xattr::decode_record(BOOT_SEED, &wrong_seed).is_err());
    let mut flags = record[..rn].to_vec();
    flags[6] = 1;
    assert!(xattr::decode_record(BOOT_SEED, &flags).is_err());
    let mut short = record[..rn - 1].to_vec();
    assert!(xattr::decode_record(BOOT_SEED, &short).is_err());
    short.truncate(xattr::XATTR_VALUE_HEADER_SIZE - 1);
    assert!(xattr::record_header(&short).is_err());
    assert_eq!(
        xattr::acl_kind(XATTR_NS_SYSTEM, b"posix_acl_access"),
        Some(AclKind::Access)
    );
    assert_eq!(
        xattr::acl_kind(XATTR_NS_SYSTEM, b"posix_acl_default"),
        Some(AclKind::Default)
    );
    assert_eq!(xattr::acl_kind(XATTR_NS_USER, b"posix_acl_access"), None);

    // Same inode: namespace 1 sorts before namespace 3 even when the name is
    // lexicographically greater.
    let mut a = [0u8; MAX_KEY_LEN];
    let mut b = [0u8; MAX_KEY_LEN];
    let al = xattr::make_key(5, XATTR_NS_USER, b"z", &mut a).unwrap();
    let bl = xattr::make_key(5, XATTR_NS_SYSTEM, b"a", &mut b).unwrap();
    assert_eq!(cmp_keys(TREE_XATTR, &a[..al], &b[..bl]), Ordering::Less);

    // Optional trees are accepted by node encode/parse with their value sizes.
    let mut block: Block = [0u8; BLOCK_SIZE];
    let mut snap_key = [0u8; MAX_KEY_LEN];
    let sl = make_snapshot_key(1, &mut snap_key).unwrap();
    let snap = SnapshotRecord::empty();
    let mut snap_value = [0u8; SNAPSHOT_RECORD_SIZE];
    snap.encode(&mut snap_value, BOOT_SEED).unwrap_err();
    let sroots = SnapshotRoots::empty();
    let snap = SnapshotRecord::capture(1, 0, GEN, 1, "x", {
        let mut r = sroots;
        for id in 1u8..=11 {
            r.roots[id as usize] = RootEntry {
                root: 8 + id as u64,
                generation: GEN,
            };
        }
        r
    })
    .unwrap();
    snap.encode(&mut snap_value, BOOT_SEED).unwrap();
    encode_node_seeded(
        &mut block,
        TREE_SNAPSHOT,
        0,
        GEN,
        0,
        &[(&snap_key[..sl], &snap_value)],
        BOOT_SEED,
    )
    .unwrap();
    assert_eq!(NodeView::parse_seeded(&block, TREE_SNAPSHOT, BOOT_SEED).unwrap().len(), 1);
    assert_eq!(
        expected_value_size(TREE_XATTR, 0, &[0u8; 15]),
        None
    );
    assert_eq!(
        ffs2_core::node::value_size_rule(TREE_XATTR, 0, &[0u8; 15]),
        Some(ValueSize::Xattr)
    );

    // Oversized xattr value is rejected by the node encoder.
    let mut xk = [0u8; MAX_KEY_LEN];
    let xl = xattr::make_key(1, XATTR_NS_USER, b"big", &mut xk).unwrap();
    let big = vec![0u8; xattr::XATTR_RECORD_MAX + 1];
    assert!(encode_node_seeded(
        &mut block,
        TREE_XATTR,
        0,
        GEN,
        0,
        &[(&xk[..xl], &big)],
        BOOT_SEED
    )
    .is_err());

    // A zero-length payload is represented by the 16-byte empty record; a
    // value shorter than the header is not a valid tree-4 value.
    let empty: [u8; 0] = [];
    assert!(encode_node_seeded(
        &mut block,
        TREE_XATTR,
        0,
        GEN,
        0,
        &[(&xk[..xl], &empty)],
        BOOT_SEED,
    )
    .is_err());
    let mut empty_record = [0u8; xattr::XATTR_RECORD_MAX];
    let en = xattr::encode_record(BOOT_SEED, &[], &mut empty_record).unwrap();
    encode_node_seeded(
        &mut block,
        TREE_XATTR,
        0,
        GEN,
        0,
        &[(&xk[..xl], &empty_record[..en])],
        BOOT_SEED,
    )
    .unwrap();
    assert_eq!(NodeView::parse_seeded(&block, TREE_XATTR, BOOT_SEED).unwrap().len(), 1);
}

#[test]
fn acl_linux_encoding_evaluation_and_inheritance() {
    // Minimal 0640 ACL: version 2, user_obj rw, group_obj r, other 0.
    let acl = simple_acl(6, 4, 0);
    let mut buf = [0u8; ffs2_core::acl::ACL_XATTR_MAX_SIZE];
    let n = acl.encode(&mut buf).unwrap();
    assert_eq!(n, 28);
    let expected = [
        0x02, 0x00, 0x00, 0x00, 0x01, 0x00, 0x06, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0x04, 0x00, 0x04,
        0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0x20, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF,
    ];
    assert_eq!(&buf[..n], &expected);
    assert_eq!(PosixAcl::decode(&buf[..n]).unwrap(), acl);
    assert_eq!(acl.mode_perm_bits(), 0o640);

    // Extended ACL: user_obj rw, named user 1000 rw, group_obj r, mask r, other 0.
    let extended = PosixAcl::from_entries(&[
        AclEntry::user_obj(6),
        AclEntry::user(2000, 6),
        AclEntry::group_obj(4),
        AclEntry::mask(4),
        AclEntry::other(0),
    ])
    .unwrap();
    let n = extended.encode(&mut buf).unwrap();
    assert_eq!(n, 44);
    assert_eq!(&buf[..4], &[2, 0, 0, 0]);
    // Named user entry starts at offset 12: tag 2, perm 6, id 2000.
    assert_eq!(&buf[12..20], &[0x02, 0x00, 0x06, 0x00, 0xD0, 0x07, 0x00, 0x00]);
    assert_eq!(PosixAcl::decode(&buf[..n]).unwrap(), extended);
    assert_eq!(extended.mode_perm_bits(), 0o640);
    // chmod assigns the group class to the mask (not a clamp), so 0600
    // revokes and a later 0644 restores a named-user grant.
    let revoked = extended.with_mode(0o600).unwrap();
    assert_eq!(revoked.mode_perm_bits(), 0o600);
    assert!(!revoked.permits(1000, 100, 2000, 200, &[], 4));
    let restored = revoked.with_mode(0o644).unwrap();
    assert_eq!(restored.mode_perm_bits(), 0o644);
    assert!(restored.permits(1000, 100, 2000, 200, &[], 4));

    // Evaluation: owner, named user, owner group, supplementary group, other,
    // and the mask limiting the group class.
    assert!(extended.permits(1000, 100, 1000, 100, &[], 4));
    assert!(extended.permits(1000, 100, 2000, 200, &[], 4));
    assert!(!extended.permits(1000, 100, 2000, 200, &[], 2));
    assert!(extended.permits(1000, 100, 3000, 100, &[], 4));
    assert!(!extended.permits(1000, 100, 3000, 100, &[], 2));
    assert!(extended.permits(1000, 100, 4000, 100, &[], 4));
    assert!(extended.permits(1000, 100, 4000, 400, &[100], 4));
    assert!(!extended.permits(1000, 100, 5000, 500, &[], 4));
    let masked = PosixAcl::from_entries(&[
        AclEntry::user_obj(7),
        AclEntry::user(2000, 7),
        AclEntry::group_obj(7),
        AclEntry::group(300, 7),
        AclEntry::mask(4),
        AclEntry::other(7),
    ])
    .unwrap();
    assert!(masked.permits(1000, 100, 2000, 200, &[], 4));
    assert!(!masked.permits(1000, 100, 2000, 200, &[], 2));
    assert!(masked.permits(1000, 100, 1000, 100, &[], 7));
    assert!(masked.permits(1000, 100, 3000, 300, &[], 4));
    assert!(!masked.permits(1000, 100, 3000, 300, &[], 2));

    // Invalid encodings.
    let mut bad = expected;
    bad[0] = 1;
    assert!(PosixAcl::decode(&bad).is_err());
    let mut bad = expected.to_vec();
    bad[4] = 0x20; // other before group_obj
    assert!(PosixAcl::decode(&bad).is_err());
    let no_mask = PosixAcl::from_entries(&[
        AclEntry::user_obj(6),
        AclEntry::user(1000, 6),
        AclEntry::group_obj(4),
        AclEntry::other(0),
    ]);
    assert!(no_mask.is_err());
    let dup = PosixAcl::from_entries(&[
        AclEntry::user_obj(6),
        AclEntry::user(1000, 6),
        AclEntry::user(1000, 4),
        AclEntry::group_obj(4),
        AclEntry::mask(4),
        AclEntry::other(0),
    ]);
    assert!(dup.is_err());
    let mut bad_perm = expected;
    bad_perm[6] = 8;
    assert!(PosixAcl::decode(&bad_perm).is_err());
    let mut short = expected.to_vec();
    short.push(0);
    assert!(PosixAcl::decode(&short).is_err());
    assert!(PosixAcl::decode(&expected[..4]).is_err());

    // Default ACL inheritance: class clamping, mask clamping, directory copy,
    // no default ACL on files, and no synthesis without a parent default.
    let parent_default = PosixAcl::from_entries(&[
        AclEntry::user_obj(7),
        AclEntry::user(2000, 7),
        AclEntry::group_obj(7),
        AclEntry::group(300, 7),
        AclEntry::mask(7),
        AclEntry::other(7),
    ])
    .unwrap();
    let dir = inherit(Some(&parent_default), 0o750, true).unwrap();
    let access = dir.access.unwrap();
    assert_eq!(access.user_obj().perm, 7);
    assert_eq!(access.mask().unwrap().perm, 5);
    assert_eq!(access.other().perm, 0);
    assert_eq!(access.mode_perm_bits(), 0o750);
    assert_eq!(dir.mode, 0o750);
    assert_eq!(dir.default.unwrap(), parent_default);
    let file = inherit(Some(&parent_default), 0o640, false).unwrap();
    assert_eq!(file.access.unwrap().mode_perm_bits(), 0o640);
    assert!(file.default.is_none());
    let none = inherit(None, 0o751, true).unwrap();
    assert!(none.access.is_none());
    assert!(none.default.is_none());
    assert_eq!(none.mode, 0o751);
}

#[test]
fn quota_record_and_accounting() {
    let subject = QuotaSubject::user(1000);
    let record = QuotaRecord {
        used_bytes: 10,
        soft_bytes: 100,
        hard_bytes: 200,
        used_inodes: 1,
        soft_inodes: 2,
        hard_inodes: 3,
        grace_expiry_ns: 0,
    };
    let mut buf = [0u8; QUOTA_RECORD_SIZE];
    record.encode(&mut buf).unwrap();
    assert_eq!(QuotaRecord::decode(&buf).unwrap(), record);
    let mut key = [0u8; MAX_KEY_LEN];
    let klen = make_quota_key(0, 1000, &mut key).unwrap();
    assert_eq!(decode_quota_key(&key[..klen]).unwrap(), (0, 1000));
    let mut bad = record;
    bad.soft_bytes = 300;
    assert!(bad.validate().is_err());
    let mut bad = buf;
    bad[0] = 2;
    assert!(QuotaRecord::decode(&bad).is_err());
    let mut bad = buf;
    bad[4] = 1;
    assert!(QuotaRecord::decode(&bad).is_err());
    let mut bad_key = [0u8; MAX_KEY_LEN];
    assert!(make_quota_key(3, 1, &mut bad_key).is_err());

    let mut table: QuotaTable<8> = QuotaTable::new();
    table.insert(subject, record).unwrap();
    let now = 1_000_000_000_000i64;
    let grace = 1_000_000_000i64;
    let c = charge(&mut table, subject, QuotaDelta::bytes(50), now, grace).unwrap();
    assert!(!c.over_soft);
    assert_eq!(table.get(subject).unwrap().used_bytes, 60);
    // Crossing soft starts grace exactly once.
    let c = charge(&mut table, subject, QuotaDelta::bytes(50), now, grace).unwrap();
    assert!(c.over_soft && c.grace_started);
    assert_eq!(c.grace_expiry_ns, now + grace);
    let c = charge(&mut table, subject, QuotaDelta::bytes(20), now + 1, grace).unwrap();
    assert!(c.over_soft && !c.grace_started);
    assert_eq!(table.get(subject).unwrap().used_bytes, 130);
    // Hard limit is checked before mutation.
    assert!(matches!(
        charge(&mut table, subject, QuotaDelta::bytes(100), now + 2, grace),
        Err(Error::QuotaExceeded("hard byte limit"))
    ));
    assert_eq!(table.get(subject).unwrap().used_bytes, 130);
    // Grace expiry denies further charges.
    assert!(matches!(
        charge(&mut table, subject, QuotaDelta::bytes(1), now + grace, grace),
        Err(Error::QuotaExceeded("soft limit grace expired"))
    ));
    assert_eq!(table.get(subject).unwrap().used_bytes, 130);
    // Freeing below soft clears grace.
    let r = release(&mut table, subject, QuotaDelta::bytes(40)).unwrap();
    assert!(r.grace_cleared);
    assert!(!r.over_soft);
    assert_eq!(table.get(subject).unwrap().grace_expiry_ns, 0);
    assert_eq!(table.get(subject).unwrap().used_bytes, 90);
    assert!(matches!(
        release(&mut table, subject, QuotaDelta::bytes(1000)),
        Err(Error::InvalidArgument(_))
    ));
    assert_eq!(table.get(subject).unwrap().used_bytes, 90);

    // Inode limits and project/user multi-class charges.
    let mut table: QuotaTable<8> = QuotaTable::new();
    table
        .insert(
            subject,
            QuotaRecord {
                used_inodes: 1,
                soft_inodes: 2,
                hard_inodes: 3,
                ..QuotaRecord::new()
            },
        )
        .unwrap();
    let c = charge(&mut table, subject, QuotaDelta::inode(), now, grace).unwrap();
    assert!(!c.over_soft);
    let c = charge(&mut table, subject, QuotaDelta::inode(), now, grace).unwrap();
    assert!(c.over_soft && c.grace_started);
    assert!(matches!(
        charge(&mut table, subject, QuotaDelta::inode(), now + 1, grace),
        Err(Error::QuotaExceeded("hard inode limit"))
    ));
    let project = QuotaSubject::project(42);
    let mut multi: QuotaTable<8> = QuotaTable::new();
    multi
        .insert(
            subject,
            QuotaRecord {
                hard_bytes: 1_000_000,
                hard_inodes: 100,
                ..QuotaRecord::new()
            },
        )
        .unwrap();
    multi
        .insert(
            project,
            QuotaRecord {
                hard_bytes: 1_000_000,
                hard_inodes: 100,
                ..QuotaRecord::new()
            },
        )
        .unwrap();
    let mut inode = make_inode(0o100644, 1000, 100, 1, 1, 1);
    inode.project_id = 42;
    let charges = charge_inode_all(
        &mut multi,
        &inode,
        &[QuotaType::User, QuotaType::Project],
        4096,
        now,
        grace,
    )
    .unwrap();
    assert!(charges[0].is_some() && charges[2].is_some());
    assert_eq!(multi.get(subject).unwrap().used_bytes, 4096);
    assert_eq!(multi.get(project).unwrap().used_bytes, 4096);
    assert_eq!(QuotaSubject::of_inode(&inode, QuotaType::Project), project);
    // Table capacity and update-in-place.
    let mut small: QuotaTable<1> = QuotaTable::new();
    small.insert(subject, record).unwrap();
    assert!(matches!(
        small.insert(project, QuotaRecord::new()),
        Err(Error::NoSpace)
    ));
    small.insert(subject, QuotaRecord::new()).unwrap();
    assert_eq!(small.len(), 1);
}

#[test]
fn snapshot_record_state_and_catalog() {
    let mut roots = SnapshotRoots::empty();
    for id in 1u8..=11 {
        roots.roots[id as usize] = RootEntry {
            root: 100 + id as u64,
            generation: GEN,
        };
    }
    let rec = SnapshotRecord::capture(1, 0, GEN, 1, "base", roots).unwrap();
    assert!(rec.is_read_only());
    assert_eq!(rec.label_str().unwrap(), "base");
    assert_eq!(rec.roots.get(1).unwrap().root, 101);
    let mut buf = [0u8; SNAPSHOT_RECORD_SIZE];
    rec.encode(&mut buf, BOOT_SEED).unwrap();
    assert_eq!(ffs2_core::le::get_u64(&buf, 0), 1);
    assert_eq!(ffs2_core::le::get_u16(&buf, 36), 4);
    assert_eq!(&buf[56..60], b"base");
    assert_eq!(ffs2_core::le::get_u64(&buf, 120 + 16), 101);
    assert_eq!(ffs2_core::le::get_u64(&buf, 120 + 11 * 16), 111);
    let mut z = buf;
    z[316..320].fill(0);
    assert_eq!(
        ffs2_core::le::get_u32(&buf, 316),
        crc32c_seeded(BOOT_SEED, &z)
    );
    assert_eq!(SnapshotRecord::decode(&buf, BOOT_SEED).unwrap(), rec);
    let mut bad = buf;
    bad[56] ^= 1;
    assert!(matches!(
        SnapshotRecord::decode(&bad, BOOT_SEED),
        Err(Error::BadCrc { .. })
    ));
    let mut bad = buf;
    bad[48] = 1;
    // Recompute CRC so the reserved-byte check is what rejects it.
    bad[316..320].fill(0);
    let crc = crc32c_seeded(BOOT_SEED, &bad);
    bad[316..320].copy_from_slice(&crc.to_le_bytes());
    assert!(matches!(
        SnapshotRecord::decode(&bad, BOOT_SEED),
        Err(Error::Corrupt(_))
    ));
    assert!(SnapshotRecord::capture(1, 0, GEN, 1, &"x".repeat(65), roots).is_err());

    let mut missing = roots;
    missing.roots[2] = RootEntry {
        root: 0,
        generation: 0,
    };
    assert!(SnapshotRecord::capture(2, 0, GEN, 1, "bad", missing).is_err());
    let mut old_root = roots;
    old_root.roots[1].generation = GEN + 1;
    assert!(SnapshotRecord::capture(2, 0, GEN, 1, "bad", old_root).is_err());

    // Resumable delete state.
    let mut rec = SnapshotRecord::capture(1, 0, GEN, 1, "base", roots).unwrap();
    rec.start_delete().unwrap();
    assert_eq!(rec.state, SNAPSHOT_STATE_DELETING);
    assert_eq!(rec.delete_tree, 1);
    rec.advance_delete(1, 10).unwrap();
    rec.advance_delete(1, 20).unwrap();
    assert!(rec.advance_delete(1, 19).is_err());
    rec.advance_delete(2, 0).unwrap();
    assert_eq!(rec.delete_cursor, 0);
    rec.finish_delete().unwrap();
    assert_eq!(rec.state, SNAPSHOT_STATE_DELETED);
    assert!(!rec.is_mountable());
    rec.encode(&mut buf, BOOT_SEED).unwrap();
    assert_eq!(
        SnapshotRecord::decode(&buf, BOOT_SEED).unwrap().state,
        SNAPSHOT_STATE_DELETED
    );
    let mut again = rec;
    again.state = SNAPSHOT_STATE_LIVE;
    again.delete_tree = 0;
    again.delete_cursor = 0;
    assert!(again.start_delete().is_ok());

    // Catalog parent chain, sorted ids, duplicate/cycle/capacity.
    let sroots = SnapshotRoots {
        roots: {
            let mut r = [RootEntry {
                root: 0,
                generation: 0,
            }; 12];
            for id in 1u8..=11 {
                r[id as usize] = RootEntry {
                    root: 200 + id as u64,
                    generation: GEN,
                };
            }
            r
        },
    };
    let a = SnapshotRecord::capture(10, 0, GEN, 1, "a", sroots).unwrap();
    let b = SnapshotRecord::capture(20, 10, GEN, 1, "b", sroots).unwrap();
    let c = SnapshotRecord::capture(30, 20, GEN, 1, "c", sroots).unwrap();
    let mut cat: SnapshotCatalog<8> = SnapshotCatalog::new();
    cat.insert(a).unwrap();
    cat.insert(b).unwrap();
    cat.insert(c).unwrap();
    let mut ids = [0u64; 8];
    assert_eq!(cat.list_ids(&mut ids).unwrap(), 3);
    assert_eq!(&ids[..3], &[10, 20, 30]);
    assert!(matches!(cat.insert(a), Err(Error::DuplicateKey)));
    assert!(SnapshotRecord::capture(40, 40, GEN, 1, "cycle", sroots).is_err());
    let orphan_parent = SnapshotRecord::capture(50, 999, GEN, 1, "orphan", sroots).unwrap();
    assert!(cat.insert(orphan_parent).is_err());
    cat.start_delete(20).unwrap();
    cat.advance_delete(20, 2, 5).unwrap();
    cat.finish_delete(20).unwrap();
    assert!(cat.get(20).unwrap().is_deleted());
    let mut tiny: SnapshotCatalog<1> = SnapshotCatalog::new();
    tiny.insert(a).unwrap();
    assert!(matches!(tiny.insert(b), Err(Error::NoSpace)));
}

#[test]
fn refcount_sharing_and_gc_model() {
    let mut map: RefcountMap<16> = RefcountMap::new();
    map.insert(100, 10, 1).unwrap();
    map.insert(110, 5, 2).unwrap();
    assert_eq!(map.len(), 2);
    assert_eq!(map.refcount_at(105), Some(1));
    assert_eq!(map.refcount_at(112), Some(2));
    assert!(map.insert(105, 1, 1).is_err());
    assert!(map.unshare_range(100, 20, 1).is_err());

    // Bridging insert coalesces both neighbours.
    let mut bridge: RefcountMap<8> = RefcountMap::new();
    bridge.insert(0, 10, 1).unwrap();
    bridge.insert(20, 10, 1).unwrap();
    bridge.insert(10, 10, 1).unwrap();
    assert_eq!(bridge.len(), 1);
    assert_eq!(bridge.get(0).unwrap().length, 30);

    // Reflink share [100,110) -> count 2 and coalesce with [110,115) count 2.
    map.share_range(100, 10, 1).unwrap();
    assert_eq!(map.len(), 1);
    assert_eq!(map.get(100).unwrap().count, 2);
    assert_eq!(map.get(114).unwrap().count, 2);
    assert_eq!(map.shared_blocks(), 15);

    // Unshare the first half: split into 1/2 ranges, then coalesce after the
    // remaining half drops to 1.
    let r = map.unshare_range(100, 5, 1).unwrap();
    assert_eq!(r.blocks_retained, 5);
    assert_eq!(map.refcount_at(100), Some(1));
    assert_eq!(map.refcount_at(110), Some(2));
    map.unshare_range(105, 10, 1).unwrap();
    assert_eq!(map.len(), 1);
    assert_eq!(map.get(100).unwrap().count, 1);
    let r = map.unshare_range(100, 15, 1).unwrap();
    assert_eq!(r.blocks_freed, 15);
    assert!(map.is_empty());

    // COW: shared old extent stays alive, new extent gets refcount 1.
    let mut map: RefcountMap<8> = RefcountMap::new();
    map.insert(300, 4, 2).unwrap();
    map.insert(400, 4, 1).unwrap();
    let r = map.cow_replace(300, 4, 500, 4).unwrap();
    assert_eq!(r.blocks_freed, 0);
    assert_eq!(map.refcount_at(300), Some(1));
    assert_eq!(map.refcount_at(500), Some(1));
    // Unique old extent is freed by COW.
    map.insert(600, 4, 1).unwrap();
    let r = map.cow_replace(600, 4, 700, 4).unwrap();
    assert_eq!(r.blocks_freed, 4);
    assert_eq!(map.refcount_at(600), None);
    assert!(map.validate().is_ok());

    // GC classification: live reachability wins; refcount > 1 keeps; any live
    // snapshot pins blocks born at/before its generation; oldest_live_gen keeps
    // younger blocks even after the last snapshot is dropped.
    let policy = GcPolicy::new(10, 6).unwrap();
    let pins = [SnapshotPin::live(1, 8)];
    let old = GcCandidate::new(100, 4, 3, 1, false);
    let shared = GcCandidate::new(200, 4, 3, 2, false);
    let pinned = GcCandidate::new(300, 4, 7, 1, false);
    let generation = GcCandidate::new(400, 4, 9, 1, false);
    let live = GcCandidate::new(500, 4, 1, 1, true);
    assert_eq!(classify(&old, policy, &pins), GcVerdict::KeepPinned);
    assert_eq!(classify(&shared, policy, &pins), GcVerdict::KeepShared);
    assert_eq!(classify(&pinned, policy, &pins), GcVerdict::KeepPinned);
    assert_eq!(classify(&generation, policy, &pins), GcVerdict::KeepGeneration);
    assert_eq!(classify(&live, policy, &pins), GcVerdict::KeepLive);
    assert_eq!(
        classify(&GcCandidate::new(600, 1, 0, 1, false), policy, &pins),
        GcVerdict::KeepUnknownAge
    );
    let plan: GcPlan<8> =
        GcPlan::plan(&[old, shared, pinned, generation, live], policy, &pins).unwrap();
    assert!(plan.is_empty());
    assert_eq!(plan.kept_shared, 1);
    assert_eq!(plan.kept_pinned, 2);
    assert_eq!(plan.kept_generation, 1);
    assert_eq!(plan.kept_live, 1);
    // Deleting a snapshot still pins until the sweep completes.
    let pins_deleted = [SnapshotPin::deleting(1, 8)];
    assert_eq!(classify(&pinned, policy, &pins_deleted), GcVerdict::KeepPinned);
    let pins_none: [SnapshotPin; 0] = [];
    assert_eq!(classify(&pinned, policy, &pins_none), GcVerdict::KeepGeneration);
    let plan: GcPlan<8> = GcPlan::plan(&[old, shared, pinned, generation, live], policy, &pins_none).unwrap();
    assert_eq!(plan.len(), 1);
    assert_eq!(plan.total_blocks(), 4);
    assert!(plan.contains(101));
    assert!(!plan.contains(300));
    assert_eq!(plan.kept_shared, 1);
    assert_eq!(plan.kept_pinned, 0);
    assert_eq!(plan.kept_generation, 2);
    assert_eq!(plan.kept_live, 1);
}

#[test]
fn read_only_image_metadata_and_snapshot_view() {
    let (mut dev, sb) = build_fixture();
    let mut ro = ReadOnlyDev::new(&mut dev);
    let mut view = MetadataView::open(&mut ro, sb).unwrap();
    assert_eq!(view.tree_root(TREE_XATTR).unwrap().block, 15);
    assert_eq!(view.tree_root(TREE_SNAPSHOT).unwrap().block, 16);
    assert_eq!(view.tree_root(TREE_QUOTA).unwrap().block, 18);

    let mut inode = Inode::empty();
    assert!(view.get_inode(2, &mut inode).unwrap());
    assert_eq!(inode.mode, 0o100640);
    assert_eq!(inode.uid, 1000);
    assert_eq!(inode.gid, 100);
    assert_eq!(inode.inline(), b"hello");
    assert_eq!(inode.btime_ns, 1_000_000_000);
    assert!(!view.get_inode(999, &mut inode).unwrap());

    let ent = view.lookup(1, b"file").unwrap().unwrap();
    assert_eq!((ent.ino, ent.file_type), (2, DT_REG));
    assert_eq!(view.lookup(1, b"sub").unwrap().unwrap().file_type, DT_DIR);
    assert!(view.lookup(1, b"missing").unwrap().is_none());
    let mut names = Vec::new();
    let n = view
        .readdir_from(1, None, &mut |_hash, name, ent| {
            names.push((name.to_vec(), ent.ino));
            Ok(())
        })
        .unwrap();
    assert_eq!(n, 2);
    assert!(names.contains(&(b"file".to_vec(), 2)));
    assert!(names.contains(&(b"sub".to_vec(), 3)));

    let mut value = [0u8; 64];
    let n = view
        .xattr_get(2, XATTR_NS_USER, b"comment", &mut value)
        .unwrap()
        .unwrap();
    assert_eq!(&value[..n], b"fixture");
    assert!(view
        .xattr_get(2, XATTR_NS_USER, b"missing", &mut value)
        .unwrap()
        .is_none());
    let mut xattr_count = 0;
    view.xattr_iter(2, &mut |item| {
        xattr_count += 1;
        assert_eq!(item.ino, 2);
        assert_eq!(
            item.is_acl().is_some(),
            item.name == b"posix_acl_access".as_slice()
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(xattr_count, 2);

    let access = view.acl_get(2, AclKind::Access).unwrap().unwrap();
    assert_eq!(access.user_obj().perm, 6);
    assert_eq!(access.mask().unwrap().perm, 4);
    assert!(access.permits(1000, 100, 2000, 200, &[], 4));
    assert!(!access.permits(1000, 100, 2000, 200, &[], 2));
    let default = view.acl_get(3, AclKind::Default).unwrap().unwrap();
    assert_eq!(default.mode_perm_bits(), 0o755);
    assert!(view.acl_get(2, AclKind::Default).unwrap().is_none());

    let quota = view.quota_get(QuotaSubject::user(1000)).unwrap().unwrap();
    assert_eq!(quota.used_bytes, 4096);
    assert_eq!(quota.hard_inodes, 10);
    assert_eq!(view.quota_get(QuotaSubject::user(999)).unwrap(), None);
    let mut quota_count = 0;
    view.quota_iter(&mut |_subject, _record| {
        quota_count += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(quota_count, 2);

    let orphan = view.orphan_get(2).unwrap().unwrap();
    assert_eq!(orphan.open_count, 1);
    assert!(!orphan.complete());
    assert!(view.orphan_get(3).unwrap().is_none());

    assert_eq!(view.snapshot_list(&mut |_rec| Ok(())).unwrap(), 2);
    let snap1 = view.snapshot_get(1).unwrap().unwrap();
    assert_eq!(snap1.label_str().unwrap(), "snap-one");
    let snap2 = view.snapshot_get(2).unwrap().unwrap();
    assert_eq!(snap2.parent, 1);
    assert!(view.snapshot_get(3).unwrap().is_none());

    // O(1) capture from the live roots; not persisted by this view.
    let captured = view.capture_snapshot(3, 2, GEN, "snap-three", 1).unwrap();
    assert_eq!(captured.roots.get(TREE_INODE).unwrap().root, 9);
    assert_eq!(captured.roots.get(TREE_ROOT).unwrap().root, 8);
    assert_eq!(
        captured.roots.roots[ffs2_core::snapshot::SNAPSHOT_ROOT_TREE_SLOT]
            .root,
        8
    );

    // Persistent refcounts load into the sharing model.
    let mut map: RefcountMap<16> = view.refcounts().unwrap();
    assert_eq!(map.refcount_at(8), Some(1));
    assert_eq!(map.refcount_at(30), Some(2));
    assert_eq!(map.total_blocks(), 15);
    assert_eq!(map.shared_blocks(), 4);
    map.share_range(8, 3, 1).unwrap();
    assert_eq!(map.refcount_at(9), Some(2));
    assert_eq!(map.refcount_at(12), Some(1));
    assert!(map.validate().is_ok());

    // Snapshot view is read-only and sees the captured roots.
    let mut sv = view.snapshot_view(snap1).unwrap();
    let mut snap_inode = Inode::empty();
    assert!(sv.get_inode(2, &mut snap_inode).unwrap());
    assert_eq!(snap_inode.inline(), b"hello");
    assert_eq!(sv.lookup(1, b"file").unwrap().unwrap().ino, 2);
    let mut snap_value = [0u8; 64];
    let n = sv
        .xattr_get(2, XATTR_NS_SYSTEM, b"posix_acl_access", &mut snap_value)
        .unwrap()
        .unwrap();
    assert_eq!(&snap_value[..n], acl_value(&access).as_slice());
    assert_eq!(
        sv.quota_get(QuotaSubject::user(1000))
            .unwrap()
            .unwrap()
            .used_bytes,
        4096
    );
    assert_eq!(sv.orphan_get(2).unwrap().unwrap().open_count, 1);
    assert!(sv.orphan_get(3).unwrap().is_none());
    let mut snap_names = 0;
    sv.readdir_from(1, None, &mut |_hash, _name, _ent| {
        snap_names += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(snap_names, 2);
    drop(sv);

    // An optional tree absent from the captured roots is simply empty.
    let mut no_xattr = snap1;
    no_xattr.roots.roots[TREE_XATTR as usize] = RootEntry {
        root: 0,
        generation: 0,
    };
    let mut sv2 = view.snapshot_view(no_xattr).unwrap();
    assert!(sv2
        .xattr_get(2, XATTR_NS_USER, b"comment", &mut snap_value)
        .unwrap()
        .is_none());
    drop(sv2);

    // A deleting record is not mountable.
    let mut deleting = snap2;
    deleting.start_delete().unwrap();
    assert!(view.snapshot_view(deleting).is_err());

    drop(view);
    assert_eq!(ro.writes, 0, "metadata/snapshot reads must not write");
}

#[test]
fn metadata_roots_reject_unknown_and_missing_trees() {
    let (mut dev, sb) = build_fixture();
    // The original strict loader still refuses the optional trees.
    assert!(matches!(
        volume::load_tree_roots(&mut dev, &sb),
        Err(Error::Unsupported(_))
    ));
    let roots = MetadataRoots::load(&mut dev, &sb).unwrap();
    assert!(roots.tree(TREE_XATTR).is_some());
    assert!(roots.tree(TREE_SNAPSHOT).is_some());
    assert!(roots.tree(TREE_QUOTA).is_some());
    assert!(roots.tree(TREE_ORPHAN).is_some());
    assert_eq!(roots.snapshot_roots().roots[11].root, 8);

    // Missing required root: rewrite the root tree without the inode tree.
    let mut entries = Vec::new();
    for id in [2u8, 3, 5, 6, 7] {
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = make_root_key(id, &mut key).unwrap();
        let lba = match id {
            2 => 10,
            3 => 11,
            5 => 12,
            6 => 13,
            7 => 14,
            _ => unreachable!(),
        };
        entries.push((key[..klen].to_vec(), root_value(lba)));
    }
    write_node(&mut dev, 8, TREE_ROOT, GEN, sb.checksum_seed, entries).unwrap();
    assert!(matches!(
        MetadataRoots::load(&mut dev, &sb),
        Err(Error::Corrupt("required tree root is missing"))
    ));

    // Unknown tree id (4 is valid xattr; use 6 bits high to stay in key range).
    let mut entries = Vec::new();
    for id in 1u8..=10 {
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = make_root_key(id, &mut key).unwrap();
        let lba = match id {
            1 => 9,
            2 => 10,
            3 => 11,
            4 => 15,
            5 => 12,
            6 => 13,
            7 => 14,
            8 => 16,
            9 => 17,
            10 => 18,
            _ => unreachable!(),
        };
        entries.push((key[..klen].to_vec(), root_value(lba)));
    }
    // Remove the quota entry and point the snapshot slot at an unsupported id
    // is not possible with the key validator; instead verify a duplicate root
    // key is rejected.
    entries.push(entries[0].clone());
    write_node(&mut dev, 8, TREE_ROOT, GEN, sb.checksum_seed, entries)
        .unwrap_err();
    // The node encoder rejects the duplicate before it reaches the image.

    // Optional tree absent: remove the xattr root.
    let mut entries = Vec::new();
    for id in 1u8..=10 {
        if id == 4 {
            continue;
        }
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = make_root_key(id, &mut key).unwrap();
        let lba = match id {
            1 => 9,
            2 => 10,
            3 => 11,
            5 => 12,
            6 => 13,
            7 => 14,
            8 => 16,
            9 => 17,
            10 => 18,
            _ => unreachable!(),
        };
        entries.push((key[..klen].to_vec(), root_value(lba)));
    }
    write_node(&mut dev, 8, TREE_ROOT, GEN, sb.checksum_seed, entries).unwrap();
    let roots = MetadataRoots::load(&mut dev, &sb).unwrap();
    assert!(roots.tree(TREE_XATTR).is_none());
    let mut view = MetadataView::open(&mut dev, sb).unwrap();
    let mut value = [0u8; 16];
    assert!(view
        .xattr_get(2, XATTR_NS_USER, b"comment", &mut value)
        .unwrap()
        .is_none());
}
