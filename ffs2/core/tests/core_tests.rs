//! Host-side core tests: codecs, CRC, Superblock ring, B-tree splits/variable
//! keys and cycle rejection. These tests use a RAM block device; the library
//! itself remains no_std and allocation-free.

use std::cmp::Ordering;

use ffs2_core::block::{Block, BlockDevice, BLOCK_SIZE};
use ffs2_core::btree::{self, TreeRoot};
use ffs2_core::checksum::ChecksumItem;
use ffs2_core::crc::{crc32c, crc32c_seeded};
use ffs2_core::directory::{dir_hash, DirEntry, DT_REG};
use ffs2_core::error::{Error, IoError};
use ffs2_core::extent::Extent;
use ffs2_core::free_space::FreeExtent;
use ffs2_core::inode::{Inode, INODE_RECORD_SIZE};
use ffs2_core::key::{
    cmp_keys, decode_directory_key, make_checksum_key, make_directory_key, make_extent_key,
    make_inode_key, make_refcount_key, make_root_key, MAX_KEY_LEN, TREE_CHECKSUM, TREE_DIRECTORY,
    TREE_EXTENT, TREE_INODE, TREE_REFCOUNT, TREE_ROOT,
};
use ffs2_core::node::{encode_empty_node_seeded, encode_node, NodeView};
use ffs2_core::refcount::Refcount;
use ffs2_core::root::RootEntry;
use ffs2_core::superblock::{
    Superblock, FEATURE_INCOMPAT_REQUIRED, FLAG_CLEAN, MAGIC, MIN_TOTAL_BLOCKS, PRIMARY_SLOTS,
};
use ffs2_core::uuid::Uuid;
use ffs2_core::volume;

struct RamDev {
    blocks: Vec<Block>,
    reads: usize,
}

impl RamDev {
    fn new(n: usize) -> Self {
        Self {
            blocks: vec![[0u8; BLOCK_SIZE]; n],
            reads: 0,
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
        self.reads += 1;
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

fn uuid() -> Uuid {
    Uuid::parse("00112233-4455-6677-8899-aabbccddeeff").unwrap()
}

#[test]
fn crc_vectors() {
    assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    assert_eq!(crc32c_seeded(0xFFFF_FFFF, b"123456789"), 0xE306_9283);
    assert_ne!(
        crc32c_seeded(0x3322_1100, b"ferrum"),
        crc32c_seeded(0x3322_1101, b"ferrum")
    );
}

#[test]
fn superblock_roundtrip_and_rejection() {
    let mut label = [0u8; 64];
    label[..5].copy_from_slice(b"probe");
    let mut sb = Superblock::new(8192, uuid(), label, 4, 3, 8);
    sb.flags = FLAG_CLEAN;
    let mut block: Block = [0u8; BLOCK_SIZE];
    sb.encode(&mut block);
    assert_eq!(&block[..8], &MAGIC);
    let decoded = Superblock::decode(&block).unwrap();
    assert_eq!(decoded, sb);
    decoded.ensure_supported().unwrap();
    decoded.validate_geometry(8192).unwrap();

    let mut bad = block;
    bad[40] ^= 0x01;
    assert!(matches!(Superblock::decode(&bad), Err(Error::BadCrc { .. })));

    let mut bad_magic = block;
    bad_magic[0] = b'X';
    assert!(matches!(
        Superblock::decode(&bad_magic),
        Err(Error::BadMagic { .. })
    ));

    let mut unsupported = sb;
    unsupported.features_incompat = FEATURE_INCOMPAT_REQUIRED | (1 << 40);
    let mut block2: Block = [0u8; BLOCK_SIZE];
    unsupported.encode(&mut block2);
    let decoded = Superblock::decode(&block2).unwrap();
    assert_eq!(
        decoded.ensure_supported(),
        Err(Error::UnsupportedIncompat(1 << 40))
    );
}

#[test]
fn variable_keys_sort_numerically() {
    let mut a = [0u8; MAX_KEY_LEN];
    let mut b = [0u8; MAX_KEY_LEN];
    let al = make_extent_key(7, 1, &mut a).unwrap();
    let bl = make_extent_key(7, 0, &mut b).unwrap();
    assert_eq!(
        cmp_keys(TREE_EXTENT, &a[..al], &b[..bl]),
        Ordering::Greater
    );

    let mut h1 = [0u8; MAX_KEY_LEN];
    let mut h2 = [0u8; MAX_KEY_LEN];
    let n1 = make_directory_key(1, 42, b"b", &mut h1).unwrap();
    let n2 = make_directory_key(1, 42, b"a", &mut h2).unwrap();
    assert_eq!(
        cmp_keys(TREE_DIRECTORY, &h1[..n1], &h2[..n2]),
        Ordering::Greater
    );
    let (dir, hash, name) = decode_directory_key(&h1[..n1]).unwrap();
    assert_eq!((dir, hash, name), (1, 42, b"b".as_slice()));
}

#[test]
fn directory_hash_vector() {
    assert_eq!(
        dir_hash(0x3322_1100, &uuid().0, b"hello.txt"),
        0xf701_5b82_f7ba_56cd
    );
}

#[test]
fn inode_codec_roundtrip_and_crc() {
    let mut inode = Inode::empty();
    inode.mode = 0o100644;
    inode.nlink = 1;
    inode.size = 5;
    inode.parent_ino = 1;
    inode.generation = 1;
    inode.inline_len = 5;
    inode.inline_data[..5].copy_from_slice(b"hello");
    let mut buf = [0u8; INODE_RECORD_SIZE];
    inode.encode(&mut buf, 0x3322_1100).unwrap();
    let decoded = Inode::decode(&buf, 0x3322_1100).unwrap();
    assert_eq!(decoded, inode);
    decoded.validate_local().unwrap();
    let mut bad = buf;
    bad[24] ^= 1;
    assert!(matches!(
        Inode::decode(&bad, 0x3322_1100),
        Err(Error::BadCrc { .. })
    ));
}

#[test]
fn extent_directory_checksum_free_refcount_root_codecs() {
    let mut eb = [0u8; ffs2_core::extent::EXTENT_SIZE];
    Extent::new(15, 1, 0, 0xdead_beef).encode(&mut eb).unwrap();
    assert_eq!(Extent::decode(&eb).unwrap().checksum, 0xdead_beef);

    let mut db = [0u8; ffs2_core::directory::DIRENT_SIZE];
    DirEntry::new(3, DT_REG).encode(&mut db).unwrap();
    assert_eq!(DirEntry::decode(&db).unwrap().ino, 3);

    let mut bitmap = 0b1000_0000_0000_0001u16;
    let mut crcs = [0u32; 16];
    crcs[0] = 0x1111_1111;
    crcs[15] = 0x2222_2222;
    let item = ChecksumItem::new(100, bitmap, crcs).unwrap();
    let mut key = [0u8; MAX_KEY_LEN];
    let klen = item.key(&mut key).unwrap();
    let mut value = [0u8; 64];
    item.encode_value(&mut value).unwrap();
    let back = ChecksumItem::decode(&key[..klen], &value[..item.value_len()]).unwrap();
    assert_eq!(back, item);
    assert_eq!(back.crc_for(100), Some(0x1111_1111));
    assert_eq!(back.crc_for(115), Some(0x2222_2222));
    assert_eq!(back.crc_for(101), None);
    bitmap = 0;
    assert!(ChecksumItem::new(1, bitmap, crcs).is_err());

    let fe = FreeExtent::new(0, 100, 16, 0);
    let flen = fe.key(&mut key).unwrap();
    let mut fv = [0u8; 4];
    fe.encode_value(&mut fv);
    assert_eq!(FreeExtent::decode(&key[..flen], &fv).unwrap(), fe);

    let rc = Refcount::new(100, 4, 1).unwrap();
    let rlen = rc.key(&mut key).unwrap();
    let mut rv = [0u8; 4];
    rc.encode_value(&mut rv);
    assert_eq!(Refcount::decode(&key[..rlen], &rv).unwrap(), rc);

    let rl = make_root_key(2, &mut key).unwrap();
    let mut rv16 = [0u8; 16];
    RootEntry {
        root: 10,
        generation: 4,
    }
    .encode(&mut rv16);
    assert_eq!(RootEntry::decode(&rv16).unwrap().root, 10);
    assert_eq!(ffs2_core::key::decode_root_key(&key[..rl]).unwrap(), 2);
}

#[test]
fn node_codec_crc_and_duplicate_rejection() {
    let mut block: Block = [0u8; BLOCK_SIZE];
    let mut k1 = [0u8; MAX_KEY_LEN];
    let mut k2 = [0u8; MAX_KEY_LEN];
    let l1 = make_inode_key(1, &mut k1).unwrap();
    let l2 = make_inode_key(2, &mut k2).unwrap();
    let v = [0u8; INODE_RECORD_SIZE];
    encode_node(
        &mut block,
        TREE_INODE,
        0,
        4,
        0,
        &[(&k1[..l1], &v), (&k2[..l2], &v)],
    )
    .unwrap();
    let node = NodeView::parse(&block, TREE_INODE).unwrap();
    assert_eq!(node.len(), 2);
    assert_eq!(node.level(), 0);
    assert!(matches!(
        encode_node(
            &mut block,
            TREE_INODE,
            0,
            4,
            0,
            &[(&k1[..l1], &v), (&k1[..l1], &v)]
        ),
        Err(Error::DuplicateKey)
    ));

    encode_node(
        &mut block,
        TREE_INODE,
        0,
        4,
        0,
        &[(&k1[..l1], &v), (&k2[..l2], &v)],
    )
    .unwrap();
    let mut bad = block;
    // Corrupt an inode payload; the node CRC must reject it.
    bad[100] ^= 0xff;
    assert!(matches!(
        NodeView::parse(&bad, TREE_INODE),
        Err(Error::BadCrc { .. })
    ));
}

#[test]
fn btree_insert_get_iterate_and_splits() {
    let mut dev = RamDev::new(8192);
    let seed = 0x3322_1100;
    let mut root = btree::create_empty_tree(&mut dev, TREE_REFCOUNT, 8, 4, seed).unwrap();
    let mut next = 100u64;
    let mut alloc = || {
        let b = next;
        next += 1;
        Ok(b)
    };
    let order: Vec<u64> = (0..600u64)
        .map(|i| (i * 257) % 600)
        .collect();
    for i in &order {
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = make_refcount_key(1000 + *i, 1, &mut key).unwrap();
        let mut value = [0u8; 4];
        Refcount::new(1000 + *i, 1, 1)
            .unwrap()
            .encode_value(&mut value);
        btree::insert(&mut dev, TREE_REFCOUNT, &mut root, &key[..klen], &value, seed, &mut alloc).unwrap();
    }
    assert!(root.level > 0, "inserts must have split the root");

    for i in 0..600u64 {
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = make_refcount_key(1000 + i, 1, &mut key).unwrap();
        let mut out = [0u8; 4];
        let found = btree::get(&mut dev, TREE_REFCOUNT, &root, &key[..klen], &mut out, seed)
            .unwrap()
            .expect("inserted key must be found");
        assert_eq!(found, 4);
        assert_eq!(u32::from_le_bytes(out), 1);
    }

    let mut count = 0usize;
    let mut prev: Option<Vec<u8>> = None;
    btree::iterate(&mut dev, TREE_REFCOUNT, &root, seed, &mut |k, _v| {
        if let Some(p) = &prev {
            assert_eq!(cmp_keys(TREE_REFCOUNT, p, k), Ordering::Less);
        }
        prev = Some(k.to_vec());
        count += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(count, 600);

    let mut start_key = [0u8; MAX_KEY_LEN];
    let start_len = make_refcount_key(1300, 1, &mut start_key).unwrap();
    let mut from_count = 0usize;
    btree::iterate_from(
        &mut dev,
        TREE_REFCOUNT,
        &root,
        Some(&start_key[..start_len]),
        seed,
        &mut |_k, _v| {
            from_count += 1;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(from_count, 300, "iterate_from must skip keys below the cursor");

    let mut range_keys = Vec::new();
    let mut range_start = [0u8; MAX_KEY_LEN];
    let range_start_len = make_refcount_key(1300, 1, &mut range_start).unwrap();
    let mut range_end = [0u8; MAX_KEY_LEN];
    let range_end_len = make_refcount_key(1600, 1, &mut range_end).unwrap();
    btree::iterate_range(
        &mut dev,
        TREE_REFCOUNT,
        &root,
        Some(&range_start[..range_start_len]),
        Some(&range_end[..range_end_len]),
        seed,
        &mut |k, _v| {
            range_keys.push(u64::from_le_bytes(k[4..12].try_into().unwrap()));
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(range_keys.len(), 300, "iterate_range must be end-exclusive");
    assert_eq!(range_keys.first(), Some(&1300));
    assert_eq!(range_keys.last(), Some(&1599));

    let mut open_start = 0usize;
    btree::iterate_range(
        &mut dev,
        TREE_REFCOUNT,
        &root,
        None,
        Some(&range_end[..range_end_len]),
        seed,
        &mut |_k, _v| {
            open_start += 1;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(open_start, 600, "an open start must not drop keys");

    let mut empty = 0usize;
    btree::iterate_range(
        &mut dev,
        TREE_REFCOUNT,
        &root,
        Some(&range_end[..range_end_len]),
        Some(&range_start[..range_start_len]),
        seed,
        &mut |_k, _v| {
            empty += 1;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(empty, 0, "an inverted range must be empty");

    // Pruning is about I/O, not only output: a middle range must touch fewer
    // B-tree nodes than the full walk.  Without this the per-file extent and
    // checksum lookups still scan every node on a large volume.
    let before = dev.reads;
    btree::iterate_range(
        &mut dev,
        TREE_REFCOUNT,
        &root,
        Some(&range_start[..range_start_len]),
        Some(&range_end[..range_end_len]),
        seed,
        &mut |_k, _v| Ok(()),
    )
    .unwrap();
    let range_reads = dev.reads - before;
    let before = dev.reads;
    btree::iterate(&mut dev, TREE_REFCOUNT, &root, seed, &mut |_k, _v| Ok(())).unwrap();
    let full_reads = dev.reads - before;
    assert!(
        range_reads < full_reads,
        "iterate_range read {range_reads} nodes, full walk read {full_reads}"
    );

    let mut key = [0u8; MAX_KEY_LEN];
    let klen = make_refcount_key(1000, 1, &mut key).unwrap();
    let value = [0u8; 4];
    assert_eq!(
        btree::insert(
            &mut dev,
            TREE_REFCOUNT,
            &mut root,
            &key[..klen],
            &value,
            seed,
            &mut alloc
        ),
        Err(Error::DuplicateKey)
    );
    assert!(next > 100, "splits must have allocated blocks");
}

#[test]
fn btree_variable_length_directory_keys() {
    let mut dev = RamDev::new(8192);
    let seed = 0x1122_3344;
    let mut root = btree::create_empty_tree(&mut dev, TREE_DIRECTORY, 8, 1, seed).unwrap();
    let mut next = 200u64;
    let mut alloc = || {
        let b = next;
        next += 1;
        Ok(b)
    };
    let mut names = Vec::new();
    for i in 0..240usize {
        let name = format!("entry-{i:04}-{}", "x".repeat(i % 17));
        names.push(name);
    }
    names.sort();
    names.reverse();
    for (i, name) in names.iter().enumerate() {
        let hash = dir_hash(seed, &uuid().0, name.as_bytes());
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = make_directory_key(1, hash, name.as_bytes(), &mut key).unwrap();
        let mut value = [0u8; ffs2_core::directory::DIRENT_SIZE];
        DirEntry::new(1000 + i as u64, DT_REG).encode(&mut value).unwrap();
        btree::insert(
            &mut dev,
            TREE_DIRECTORY,
            &mut root,
            &key[..klen],
            &value,
            seed,
            &mut alloc,
        )
        .unwrap();
    }
    for (i, name) in names.iter().enumerate() {
        let hash = dir_hash(seed, &uuid().0, name.as_bytes());
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = make_directory_key(1, hash, name.as_bytes(), &mut key).unwrap();
        let mut out = [0u8; ffs2_core::directory::DIRENT_SIZE];
        assert!(
            btree::get(&mut dev, TREE_DIRECTORY, &root, &key[..klen], &mut out, seed)
                .unwrap()
                .is_some()
        );
        assert_eq!(DirEntry::decode(&out).unwrap().ino, 1000 + i as u64);
    }
    assert!(root.level > 0);
}

#[test]
fn btree_rejects_cycles_on_lookup() {
    let mut dev = RamDev::new(64);
    let seed = 0xFFFF_FFFF;
    // Root tree internal node at block 8 whose only child is itself.
    let mut key = [0u8; MAX_KEY_LEN];
    let klen = make_root_key(1, &mut key).unwrap();
    let child = 8u64.to_le_bytes();
    let mut block: Block = [0u8; BLOCK_SIZE];
    encode_node(
        &mut block,
        TREE_ROOT,
        1,
        4,
        0,
        &[(&key[..klen], &child)],
    )
    .unwrap();
    dev.write_block(8, &block).unwrap();
    let root = TreeRoot::new(8, 1, 4);
    let mut out = [0u8; 16];
    assert!(matches!(
        btree::get(&mut dev, TREE_ROOT, &root, &key[..klen], &mut out, seed),
        Err(Error::Corrupt("B-tree cycle detected"))
    ));
}

#[test]
fn superblock_ring_selection() {
    let mut dev = RamDev::new(MIN_TOTAL_BLOCKS as usize);
    let mut sb = Superblock::new(MIN_TOTAL_BLOCKS, uuid(), [0u8; 64], 1, 0, 8);
    // Empty root tree at block 8 so the volume view can load it.
    let mut block: Block = [0u8; BLOCK_SIZE];
    encode_empty_node_seeded(&mut block, TREE_ROOT, 0, 1, 0, sb.checksum_seed).unwrap();
    dev.write_block(8, &block).unwrap();
    for seq in 0..PRIMARY_SLOTS {
        sb.sequence = seq;
        let mut b: Block = [0u8; BLOCK_SIZE];
        sb.encode(&mut b);
        dev.write_block(seq, &b).unwrap();
        dev.write_block(sb.backup_slot_lba(seq).unwrap(), &b).unwrap();
    }
    let scan = volume::scan_superblock_slots(&mut dev).unwrap();
    assert_eq!(scan.valid_count, 8);
    assert_eq!(scan.selected_index, 3);
    assert_eq!(scan.superblock.sequence, 3);

    // Corrupt both copies of the latest slot; selection falls back to
    // sequence 2 while the valid count drops to 6.
    for lba in [3u64, sb.backup_slot_lba(3).unwrap()] {
        let mut bad: Block = [0u8; BLOCK_SIZE];
        dev.read_block(lba, &mut bad).unwrap();
        bad[100] ^= 0x55;
        dev.write_block(lba, &bad).unwrap();
    }
    let scan = volume::scan_superblock_slots(&mut dev).unwrap();
    assert_eq!(scan.valid_count, 6);
    assert_eq!(scan.selected_index, 2);
    assert_eq!(scan.superblock.sequence, 2);
}

#[test]
fn key_constructors_reject_bad_names() {
    let mut key = [0u8; MAX_KEY_LEN];
    assert!(make_directory_key(1, 0, b"", &mut key).is_err());
    assert!(make_directory_key(1, 0, &[b'a'; 256], &mut key).is_err());
    let mut small = [0u8; 4];
    assert!(make_inode_key(1, &mut small).is_err());

    let mut ck = [0u8; MAX_KEY_LEN];
    let n = make_checksum_key(5, 2, 1, &mut ck).unwrap();
    assert!(matches!(
        ffs2_core::key::validate_key(TREE_CHECKSUM, &ck[..n]),
        Err(Error::Corrupt(_))
    ));
}

#[test]
fn btree_checksum_range_prunes() {
    let mut dev = RamDev::new(8192);
    let seed = 0x55aa_1234;
    let mut root = btree::create_empty_tree(&mut dev, TREE_CHECKSUM, 8, 4, seed).unwrap();
    let mut next = 100u64;
    let mut alloc = || {
        let b = next;
        next += 1;
        Ok(b)
    };
    for i in 0..600u64 {
        let physical = i * 16;
        let mut key = [0u8; MAX_KEY_LEN];
        let klen = make_checksum_key(physical, 1, 1, &mut key).unwrap();
        let item = ChecksumItem::single(physical, 0x1000 + i as u32);
        let mut value = [0u8; 4];
        item.encode_value(&mut value).unwrap();
        btree::insert(
            &mut dev,
            TREE_CHECKSUM,
            &mut root,
            &key[..klen],
            &value,
            seed,
            &mut alloc,
        )
        .unwrap();
    }
    assert!(root.level > 0);

    let mut range_start = [0u8; MAX_KEY_LEN];
    let range_start_len = make_checksum_key(3008, 1, 1, &mut range_start).unwrap();
    let mut range_end = [0u8; MAX_KEY_LEN];
    let range_end_len = make_checksum_key(4000, 1, 1, &mut range_end).unwrap();

    let before = dev.reads;
    let mut seen = 0usize;
    btree::iterate_range(
        &mut dev,
        TREE_CHECKSUM,
        &root,
        Some(&range_start[..range_start_len]),
        Some(&range_end[..range_end_len]),
        seed,
        &mut |_k, _v| {
            seen += 1;
            Ok(())
        },
    )
    .unwrap();
    let range_reads = dev.reads - before;
    assert_eq!(seen, 62, "range must select 62 packed checksum items");

    let before = dev.reads;
    btree::iterate(&mut dev, TREE_CHECKSUM, &root, seed, &mut |_k, _v| Ok(())).unwrap();
    let full_reads = dev.reads - before;
    assert!(
        range_reads < full_reads,
        "checksum iterate_range read {range_reads} nodes, full walk read {full_reads}"
    );
}
