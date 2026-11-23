//! 4 KiB B-tree node layout and validation.
//!
//! ```text
//! 0   magic u32 = 0x32544646 ("FFT2" bytes)
//! 4   tree_id u8
//! 5   level u8              0 = leaf
//! 6   flags u16             must be 0
//! 8   generation u64
//! 16  owner u64             0 = live tree, otherwise snapshot id
//! 24  nritems u16
//! 26  data_start u16        64 + 8*nritems
//! 28  data_end u16
//! 30  reserved u16
//! 32  checksum u32          seeded CRC32C over the block with this field zeroed
//! 36  reserved[28]
//! 64  item table: { key_off u16, key_len u16, val_off u16, val_len u16 } * n
//! ```
//!
//! Item payloads are packed consecutively starting at `data_start`; for every
//! item the key is immediately followed by its value. There are no gaps. Keys
//! in a node are strictly increasing under [`crate::key::cmp_keys`].

use core::cmp::Ordering;

use crate::block::{Block, BLOCK_SIZE};
use crate::crc::crc32c_seeded;
use crate::error::{Error, Result};
use crate::key::{
    cmp_keys, key_len, validate_key, MAX_KEY_LEN, TREE_CHECKSUM, TREE_DIRECTORY, TREE_EXTENT,
    TREE_FREE, TREE_INODE, TREE_ORPHAN, TREE_QUOTA, TREE_REFCOUNT, TREE_ROOT, TREE_SNAPSHOT,
    TREE_XATTR,
};
use crate::le::{get_u16, get_u32, get_u64, put_u16, put_u32, put_u64};
use crate::xattr::XATTR_RECORD_MAX;

pub const NODE_MAGIC: u32 = 0x3254_4646; // little-endian bytes 'F','F','T','2'
pub const NODE_HEADER_SIZE: usize = 64;
pub const NODE_ITEM_SIZE: usize = 8;
pub const NODE_CHECKSUM_OFFSET: usize = 32;
pub const MAX_TREE_DEPTH: u8 = 8;
pub const MAX_NODE_ITEMS: usize = (BLOCK_SIZE - NODE_HEADER_SIZE) / NODE_ITEM_SIZE; // 504

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeHeader {
    pub tree_id: u8,
    pub level: u8,
    pub flags: u16,
    pub generation: u64,
    pub owner: u64,
    pub nritems: u16,
    pub data_start: u16,
    pub data_end: u16,
}

/// Leaf value-size rule for a tree. `Xattr` accepts 0..=XATTR_VALUE_MAX; all
/// other supported trees have one fixed size. Internal values are always
/// 8-byte child block numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueSize {
    Exact(usize),
    Xattr,
}

pub fn value_size_rule(tree_id: u8, level: u8, key: &[u8]) -> Option<ValueSize> {
    if level > 0 {
        return Some(ValueSize::Exact(8));
    }
    match tree_id {
        TREE_INODE => Some(ValueSize::Exact(crate::inode::INODE_RECORD_SIZE)),
        TREE_EXTENT => Some(ValueSize::Exact(crate::extent::EXTENT_SIZE)),
        TREE_DIRECTORY => Some(ValueSize::Exact(crate::directory::DIRENT_SIZE)),
        TREE_FREE => Some(ValueSize::Exact(crate::free_space::FREE_VALUE_SIZE)),
        TREE_CHECKSUM => crate::key::decode_checksum_key(key)
            .ok()
            .map(|(_, count, _)| ValueSize::Exact(count as usize * 4)),
        TREE_REFCOUNT => Some(ValueSize::Exact(crate::refcount::REFCOUNT_VALUE_SIZE)),
        TREE_ROOT => Some(ValueSize::Exact(crate::root::ROOT_VALUE_SIZE)),
        TREE_XATTR => Some(ValueSize::Xattr),
        TREE_SNAPSHOT => Some(ValueSize::Exact(crate::snapshot::SNAPSHOT_RECORD_SIZE)),
        TREE_ORPHAN => Some(ValueSize::Exact(crate::orphan::ORPHAN_VALUE_SIZE)),
        TREE_QUOTA => Some(ValueSize::Exact(crate::quota::QUOTA_RECORD_SIZE)),
        _ => None,
    }
}

/// Fixed leaf value size, or `None` for variable xattr values and unsupported
/// trees. Kept for the existing six-tree callers/tests.
pub fn expected_value_size(tree_id: u8, level: u8, key: &[u8]) -> Option<usize> {
    match value_size_rule(tree_id, level, key)? {
        ValueSize::Exact(n) => Some(n),
        ValueSize::Xattr => None,
    }
}

fn value_size_ok(tree_id: u8, level: u8, key: &[u8], len: usize) -> bool {
    match value_size_rule(tree_id, level, key) {
        Some(ValueSize::Exact(want)) => len == want,
        Some(ValueSize::Xattr) => {
            (crate::xattr::XATTR_VALUE_HEADER_SIZE..=XATTR_RECORD_MAX).contains(&len)
        }
        None => false,
    }
}

pub struct NodeView<'a> {
    buf: &'a Block,
    header: NodeHeader,
}

impl<'a> NodeView<'a> {
    /// Parse a node using the standard CRC32C seed. This is the test/isolated
    /// codec entry point; real volumes call [`NodeView::parse_seeded`].
    pub fn parse(buf: &'a Block, expected_tree: u8) -> Result<NodeView<'a>> {
        let stored = get_u32(buf, NODE_CHECKSUM_OFFSET);
        let mut tmp = *buf;
        tmp[NODE_CHECKSUM_OFFSET..NODE_CHECKSUM_OFFSET + 4].fill(0);
        let computed = crc32c_seeded(0xFFFF_FFFF, &tmp);
        if stored != computed {
            return Err(Error::BadCrc {
                what: "B-tree node",
                stored,
                computed,
            });
        }
        Self::parse_structure(buf, expected_tree)
    }

    /// Parse with the volume checksum seed used by real images.
    pub fn parse_seeded(buf: &'a Block, expected_tree: u8, seed: u32) -> Result<NodeView<'a>> {
        let stored = get_u32(buf, NODE_CHECKSUM_OFFSET);
        let mut tmp = *buf;
        tmp[NODE_CHECKSUM_OFFSET..NODE_CHECKSUM_OFFSET + 4].fill(0);
        let computed = crc32c_seeded(seed, &tmp);
        if stored != computed {
            return Err(Error::BadCrc {
                what: "B-tree node",
                stored,
                computed,
            });
        }
        Self::parse_structure(buf, expected_tree)
    }

    fn parse_structure(buf: &'a Block, expected_tree: u8) -> Result<NodeView<'a>> {
        if get_u32(buf, 0) != NODE_MAGIC {
            return Err(Error::BadMagic { what: "B-tree node" });
        }
        let tree_id = buf[4];
        let level = buf[5];
        let flags = get_u16(buf, 6);
        let generation = get_u64(buf, 8);
        let owner = get_u64(buf, 16);
        let nritems = get_u16(buf, 24);
        let data_start = get_u16(buf, 26);
        let data_end = get_u16(buf, 28);
        let reserved = get_u16(buf, 30);
        if tree_id != expected_tree {
            return Err(Error::Corrupt("B-tree node tree_id mismatch"));
        }
        if level > MAX_TREE_DEPTH {
            return Err(Error::TreeTooDeep);
        }
        if flags != 0 || reserved != 0 {
            return Err(Error::Corrupt("B-tree node reserved header fields are not zero"));
        }
        if buf[36..64].iter().any(|&b| b != 0) {
            return Err(Error::Corrupt("B-tree node reserved bytes are not zero"));
        }
        if nritems as usize > MAX_NODE_ITEMS {
            return Err(Error::Corrupt("B-tree node item count exceeds capacity"));
        }
        if data_start as usize != NODE_HEADER_SIZE + nritems as usize * NODE_ITEM_SIZE {
            return Err(Error::Corrupt("B-tree node data_start does not match item count"));
        }
        if (data_start as usize) > (data_end as usize) || (data_end as usize) > BLOCK_SIZE {
            return Err(Error::Corrupt("B-tree node data area is out of range"));
        }
        let view = NodeView {
            buf,
            header: NodeHeader {
                tree_id,
                level,
                flags,
                generation,
                owner,
                nritems,
                data_start,
                data_end,
            },
        };
        let mut expected_off = data_start as usize;
        for i in 0..nritems as usize {
            let table = NODE_HEADER_SIZE + i * NODE_ITEM_SIZE;
            let key_off = get_u16(buf, table) as usize;
            let klen = get_u16(buf, table + 2) as usize;
            let val_off = get_u16(buf, table + 4) as usize;
            let vlen = get_u16(buf, table + 6) as usize;
            if key_off != expected_off {
                return Err(Error::Corrupt("B-tree node item payloads are not packed"));
            }
            if klen < 4 || klen > MAX_KEY_LEN || val_off != key_off + klen {
                return Err(Error::Corrupt("B-tree node item key bounds"));
            }
            if val_off + vlen > data_end as usize {
                return Err(Error::Corrupt("B-tree node item value bounds"));
            }
            let key = &buf[key_off..key_off + klen];
            validate_key(tree_id, key)?;
            if value_size_rule(tree_id, level, key).is_none() {
                return Err(Error::Unsupported("B-tree tree id in this format version"));
            }
            if !value_size_ok(tree_id, level, key, vlen) {
                return Err(Error::Corrupt("B-tree node value has the wrong size"));
            }
            if level > 0 && get_u64(buf, val_off) == 0 {
                return Err(Error::Corrupt("B-tree internal child pointer is zero"));
            }
            if i > 0 {
                let pt = NODE_HEADER_SIZE + (i - 1) * NODE_ITEM_SIZE;
                let pk_off = get_u16(buf, pt) as usize;
                let pk_len = get_u16(buf, pt + 2) as usize;
                match cmp_keys(tree_id, &buf[pk_off..pk_off + pk_len], key) {
                    Ordering::Less => {}
                    Ordering::Equal => return Err(Error::DuplicateKey),
                    Ordering::Greater => {
                        return Err(Error::Corrupt("B-tree node keys are out of order"))
                    }
                }
            }
            expected_off = val_off + vlen;
        }
        if expected_off != data_end as usize {
            return Err(Error::Corrupt("B-tree node data_end does not match item payloads"));
        }
        Ok(view)
    }

    pub fn header(&self) -> NodeHeader {
        self.header
    }

    pub fn level(&self) -> u8 {
        self.header.level
    }

    pub fn generation(&self) -> u64 {
        self.header.generation
    }

    pub fn owner(&self) -> u64 {
        self.header.owner
    }

    pub fn len(&self) -> usize {
        self.header.nritems as usize
    }

    pub fn is_empty(&self) -> bool {
        self.header.nritems == 0
    }

    pub fn item(&self, i: usize) -> Result<(&'a [u8], &'a [u8])> {
        if i >= self.len() {
            return Err(Error::OutOfRange {
                what: "node item index",
                value: i as u64,
                limit: self.len() as u64,
            });
        }
        let table = NODE_HEADER_SIZE + i * NODE_ITEM_SIZE;
        let key_off = get_u16(self.buf, table) as usize;
        let klen = get_u16(self.buf, table + 2) as usize;
        let val_off = get_u16(self.buf, table + 4) as usize;
        let vlen = get_u16(self.buf, table + 6) as usize;
        Ok((
            &self.buf[key_off..key_off + klen],
            &self.buf[val_off..val_off + vlen],
        ))
    }

    pub fn key(&self, i: usize) -> Result<&'a [u8]> {
        Ok(self.item(i)?.0)
    }

    pub fn value(&self, i: usize) -> Result<&'a [u8]> {
        Ok(self.item(i)?.1)
    }

    /// First item index with key >= target.
    pub fn lower_bound(&self, tree_id: u8, target: &[u8]) -> usize {
        let (mut lo, mut hi) = (0usize, self.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            let k = match self.key(mid) {
                Ok(k) => k,
                Err(_) => return lo,
            };
            if cmp_keys(tree_id, k, target) == Ordering::Less {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// Greatest item index whose separator key is <= target, else 0.
    pub fn child_index(&self, tree_id: u8, target: &[u8]) -> usize {
        if self.len() == 0 {
            return 0;
        }
        let mut best = 0usize;
        for i in 0..self.len() {
            match self.key(i) {
                Ok(k) if cmp_keys(tree_id, k, target) != Ordering::Greater => best = i,
                _ => break,
            }
        }
        best
    }

    pub fn child(&self, i: usize) -> Result<u64> {
        let v = self.value(i)?;
        if v.len() != 8 {
            return Err(Error::Corrupt("B-tree internal value is not 8 bytes"));
        }
        Ok(get_u64(v, 0))
    }

    pub fn first_key(&self) -> Result<&'a [u8]> {
        if self.len() == 0 {
            return Err(Error::Corrupt("empty B-tree node has no first key"));
        }
        self.key(0)
    }

    pub fn last_key(&self) -> Result<&'a [u8]> {
        if self.len() == 0 {
            return Err(Error::Corrupt("empty B-tree node has no last key"));
        }
        self.key(self.len() - 1)
    }
}

/// Streaming node encoder. The final item count must be known before the first
/// push so the item table size and data start are fixed.
pub struct NodeEncoder<'a> {
    buf: &'a mut Block,
    tree_id: u8,
    level: u8,
    seed: u32,
    n: usize,
    i: usize,
    data: usize,
    last_key: [u8; MAX_KEY_LEN],
    last_len: usize,
    has_last: bool,
}

impl<'a> NodeEncoder<'a> {
    pub fn new(
        buf: &'a mut Block,
        tree_id: u8,
        level: u8,
        generation: u64,
        owner: u64,
        n: usize,
        seed: u32,
    ) -> Result<NodeEncoder<'a>> {
        if level > MAX_TREE_DEPTH {
            return Err(Error::TreeTooDeep);
        }
        if n > MAX_NODE_ITEMS {
            return Err(Error::NoSpace);
        }
        let data_start = NODE_HEADER_SIZE + n * NODE_ITEM_SIZE;
        if data_start > BLOCK_SIZE {
            return Err(Error::NoSpace);
        }
        for b in buf.iter_mut() {
            *b = 0;
        }
        put_u32(buf, 0, NODE_MAGIC);
        buf[4] = tree_id;
        buf[5] = level;
        put_u16(buf, 6, 0);
        put_u64(buf, 8, generation);
        put_u64(buf, 16, owner);
        put_u16(buf, 24, n as u16);
        put_u16(buf, 26, data_start as u16);
        put_u16(buf, 28, data_start as u16);
        put_u16(buf, 30, 0);
        put_u32(buf, NODE_CHECKSUM_OFFSET, 0);
        Ok(NodeEncoder {
            buf,
            tree_id,
            level,
            seed,
            n,
            i: 0,
            data: data_start,
            last_key: [0u8; MAX_KEY_LEN],
            last_len: 0,
            has_last: false,
        })
    }

    pub fn push(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        if self.i >= self.n {
            return Err(Error::NoSpace);
        }
        validate_key(self.tree_id, key)?;
        let klen = key_len(key).ok_or(Error::Corrupt("key length"))?;
        if klen > MAX_KEY_LEN {
            return Err(Error::Corrupt("key too long"));
        }
        if value_size_rule(self.tree_id, self.level, key).is_none() {
            return Err(Error::Unsupported("B-tree tree id in this format version"));
        }
        if !value_size_ok(self.tree_id, self.level, key, value.len()) {
            return Err(Error::InvalidArgument("B-tree value size"));
        }
        if self.has_last {
            match cmp_keys(self.tree_id, &self.last_key[..self.last_len], key) {
                Ordering::Less => {}
                Ordering::Equal => return Err(Error::DuplicateKey),
                Ordering::Greater => return Err(Error::Corrupt("B-tree insert key order")),
            }
        }
        self.last_key[..klen].copy_from_slice(key);
        self.last_len = klen;
        self.has_last = true;
        let table = NODE_HEADER_SIZE + self.i * NODE_ITEM_SIZE;
        let key_off = self.data;
        let val_off = key_off + klen;
        let end = val_off + value.len();
        if end > BLOCK_SIZE || end > u16::MAX as usize {
            return Err(Error::NoSpace);
        }
        self.buf[key_off..val_off].copy_from_slice(key);
        self.buf[val_off..end].copy_from_slice(value);
        put_u16(self.buf, table, key_off as u16);
        put_u16(self.buf, table + 2, klen as u16);
        put_u16(self.buf, table + 4, val_off as u16);
        put_u16(self.buf, table + 6, value.len() as u16);
        self.data = end;
        self.i += 1;
        Ok(())
    }

    pub fn finish(self) -> Result<()> {
        if self.i != self.n {
            return Err(Error::Corrupt("not all node items were encoded"));
        }
        put_u16(self.buf, 28, self.data as u16);
        let crc = crc32c_seeded(self.seed, &self.buf[..]);
        put_u32(self.buf, NODE_CHECKSUM_OFFSET, crc);
        Ok(())
    }
}

pub fn encode_node_seeded(
    buf: &mut Block,
    tree_id: u8,
    level: u8,
    generation: u64,
    owner: u64,
    entries: &[(&[u8], &[u8])],
    seed: u32,
) -> Result<()> {
    let mut enc = NodeEncoder::new(buf, tree_id, level, generation, owner, entries.len(), seed)?;
    for (k, v) in entries {
        enc.push(k, v)?;
    }
    enc.finish()
}

pub fn encode_node(
    buf: &mut Block,
    tree_id: u8,
    level: u8,
    generation: u64,
    owner: u64,
    entries: &[(&[u8], &[u8])],
) -> Result<()> {
    encode_node_seeded(
        buf,
        tree_id,
        level,
        generation,
        owner,
        entries,
        0xFFFF_FFFF,
    )
}

pub fn encode_empty_node_seeded(
    buf: &mut Block,
    tree_id: u8,
    level: u8,
    generation: u64,
    owner: u64,
    seed: u32,
) -> Result<()> {
    encode_node_seeded(buf, tree_id, level, generation, owner, &[], seed)
}
