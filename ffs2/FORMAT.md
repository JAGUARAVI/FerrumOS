# FerrumFS2 on-disk format (version 2, host write increment)

**Status: host format core plus kernel read-write M1.** This document is the
byte-level contract for `ffs2/core`, `mkfs.ffs2`, `ffs2-read`, `fsck.ffs2`, the
host write path in `ffs2-writer`, and the kernel `kernel/src/ffs2_rw/` port
(see `docs/FILESYSTEM.md`). The allocation, COW transaction, refcount,
directory mutation and deterministic crash-replay layer is described in
`WRITE.md`. Kernel fsck repair remains absent; the on-disk fields are the same
as the host format. The format fields and deterministic mkfs fixture are unchanged from
the first increment; the only semantic extension is that a writer may list
unreachable blocks in the low metadata area (8..15) as free, as described in
section 9.

The format is little-endian unless a field explicitly says otherwise. Every
block is 4096 bytes. All multi-byte integers are little-endian; B-tree key
comparison uses numeric field order (section 4), not raw byte comparison.

## 1. Conventions

| Item | Value |
|---|---|
| Block size | 4096 bytes |
| Volume block count | `total_blocks`, fixed at mkfs time |
| Minimum volume | 2048 blocks (8 MiB) |
| Allocation group | 32768 blocks (128 MiB) |
| Superblock slots | 4 primary + 4 backup |
| Superblock backup region | final 1 MiB (256 blocks) of the volume |
| Metadata checksum | CRC32C, reflected polynomial `0x82F63B78` |
| CRC final XOR | `0xFFFFFFFF` for every checksum |
| Incompatible features required | refcount tree + checksum tree (`0x3`) |

All reserved fields and padding bytes are zero and are covered by the enclosing
checksum. Readers reject nonzero reserved fields where stated. Strings in the
label and directory names are UTF-8; directory names are at most 255 bytes and
contain no NUL or `/`.

### 1.1 CRC32C

CRC32C uses the reflected Castagnoli polynomial `0x82F63B78` (normal form
`0x1EDC6F41`). Both variants below use the same bit loop and final XOR:

```
bootstrap_crc32c(data):
    reg = 0xFFFFFFFF
    for byte in data:
        reg ^= byte
        repeat 8:
            reg = (reg >> 1) ^ 0x82F63B78 if reg & 1 else reg >> 1
    return reg ^ 0xFFFFFFFF

seeded_crc32c(seed, data):
    reg = seed
    ... same loop ...
    return reg ^ 0xFFFFFFFF
```

`bootstrap_crc32c(b"123456789") == 0xE3069283`.

* **Superblock slots** always use `bootstrap_crc32c` (fixed seed
  `0xFFFFFFFF`). The volume seed is not involved.
* **Every other checksummed object** (B-tree node, inode record, file data
  block) uses `seeded_crc32c(checksum_seed, bytes)`.
* `checksum_seed` is a stored `u32` register seed, not a byte prefix. mkfs sets
  it to `LE32(uuid[0..4])`; any value is legal if `checksum_seed` says so.

The checksum field itself is zeroed while the CRC is computed. The field is
then filled with the result; no other byte changes.

## 2. Volume layout and reserved regions

| Blocks | Purpose |
|---|---|
| `0 .. 3` | four primary superblock slots |
| `4 .. 7` | low reserved; zero in this increment |
| `8 ..` | allocator-managed metadata/data; mkfs starts at 8 |
| `total_blocks - 256 .. total_blocks` | final 1 MiB reserved for the backup ring and future DUP metadata |
| `total_blocks - 4 .. total_blocks` | four backup superblock slots |

The free tree never lists blocks below 8 or at/above `total_blocks - 256`. In
the deterministic mkfs reference image it starts at 16, because blocks 8..15
are used by the fixture's seven tree roots and one data block. A write
implementation may free old tree nodes in 8..15 once they are unreachable from
the selected generation; such blocks are then ordinary metadata-reserved free
blocks. They are not superblock slots (0..3), low reserved blocks (4..7) or
backup-ring blocks. fsck accepts a free extent starting in 8..15 only if it
does not overlap a live tree or data block; a free extent starting below 8 is
always an error. Blocks at/above `total_blocks - 256` are the backup reserve
and are never free.

An allocation group never contains a free extent that crosses its boundary.
Group `g` covers `[g*32768, (g+1)*32768)`.

## 3. Superblock ring

Four primary slots are 4096-byte blocks 0..3. Four backup slots are the same
bytes mirrored at `backup_lba .. backup_lba+3`, where

```
backup_lba = total_blocks - 4
```

Each slot has this layout:

| Offset | Size | Field | Notes |
|---|---|---|---|
| 0 | 8 | `magic` | exactly `46 46 53 32 0D 0A 00 00` (`"FFS2\r\n\0\0"`) |
| 8 | 4 | `version` | 2 |
| 12 | 4 | `block_size` | 4096 |
| 16 | 8 | `total_blocks` | volume size in 4096-byte blocks |
| 24 | 16 | `uuid` | raw RFC 4122 byte order |
| 40 | 64 | `label` | UTF-8, NUL-padded; zero after first NUL |
| 104 | 8 | `features_compat` | unknown bits ignored |
| 112 | 8 | `features_ro` | unknown bits force read-only |
| 120 | 8 | `features_incompat` | unknown bits refuse the volume |
| 128 | 8 | `generation` | commit generation, nonzero |
| 136 | 8 | `sequence` | monotonically increasing slot sequence |
| 144 | 8 | `oldest_live_gen` | blocks younger than this may still be referenced |
| 152 | 8 | `root_tree` | block of the root tree |
| 160 | 8 | `backup_lba` | must equal `total_blocks - 4` |
| 168 | 4 | `checksum_seed` | seed for non-superblock CRC32C |
| 172 | 4 | `flags` | bit 0 clean, bit 1 error, bit 2 read-only |
| 176 | 4 | `checksum` | CRC of the 4096-byte slot with this field zeroed |
| 180 | 3916 | reserved | zero |

Feature bits:

| Set | Bit | Meaning |
|---|---|---|
| `features_incompat` | 0 | refcount tree present (authoritative) |
| `features_incompat` | 1 | packed checksum tree present |
| `features_incompat` | 2 | casefold — unsupported, refuses |
| `features_incompat` | 3 | compression — unsupported, refuses |
| `features_incompat` | 4 | encryption — unsupported, refuses |

Bits 0 and 1 are required. A mount/reader refuses unknown incompatible bits
with `UnsupportedIncompat`. Bits 2..4 are format-reserved and refused. Tree 4
needs no feature bit: presence is detected from the root tree, the value
record carries its own version, and a pre-xattr kernel refuses unknown tree
id 4. This keeps the deterministic mkfs bytes and superblock identity stable.
`features_compat` and `features_ro` have no defined bits in this increment;
unknown compatible bits are ignored, unknown read-only bits mean the caller
must treat the volume as read-only.

Commit protocol (implemented by `ffs2-writer`, crash-tested by
`ffs2-crashdev`; see `WRITE.md`):

1. Write the **next** slot (`sequence % 4`), never overwriting the only valid
   fallback, and write its backup copy in the same flush epoch.
2. Flush all data and metadata before the superblock write; flush the
   superblock epoch before publishing the new roots.
3. Publish the new roots/generation in memory only after that flush.
4. Keep all four primary and four backup slots independently CRC-valid on every
   commit. Every commit writes both copies of its slot, and each primary slot
   must stay byte-identical to its backup. Strict fsck and a writable mount
   enforce the mirror; a valid-but-stale backup is treated as an interrupted
   commit and repaired explicitly, not silently accepted.

A torn 4 KiB write is detected by CRC. The previous generation's slot remains
valid. Selection is the valid slot with the highest `sequence`; equal sequences
must agree on `uuid`, `total_blocks`, `root_tree` and `generation`. A writable
mount requires all eight slots valid and refuses a torn newest slot rather than
silently falling back. `ffs2-write --repair-ring` is the explicit recovery: it
selects the highest valid generation, copies it into invalid slots, flushes and
re-checks 8/8. `fsck --recover` is the read-only crash analogue. There is no
fallback to an arbitrary old generation: the writer reuses blocks freed by
generation N only after N's commit is durable, so N-1 remains intact if the
newest slot is lost. `oldest_live_gen` is reserved for generation pinning: the
current writer sets it to the commit generation, while the kernel snapshot M2
path pins blocks by walking the captured roots rather than by a per-block born
generation. A future reclamation pass must not reuse blocks younger than it.

`mkfs.ffs2` writes generation 4, sequences 0,1,2,3, identical content except
`sequence`/CRC, and byte-identical backup copies. The first writer commit uses
sequence 4 in slot 0 and generation 5.

## 4. B-tree keys

Every key starts with:

| Offset | Size | Field |
|---|---|---|
| 0 | 2 | `key_len`, total key bytes including this 4-byte prefix |
| 2 | 1 | `key_type` |
| 3 | 1 | `tree_id` |
| 4 | ... | type-specific payload |

`key_type == tree_id`; a mismatch is corruption. `key_len` must equal the
actual item key length. Maximum key length is 277 bytes (a directory key with a
255-byte name).

| ID | Tree | Key payload | Key length | Value |
|---|---|---|---|---|
| 1 | inode | `ino u64` | 12 | 256-byte inode |
| 2 | extent | `ino u64, logical u64` | 20 | 24-byte extent |
| 3 | directory | `dir_ino u64, hash64 u64, name_len u16, name bytes` | 22+n | 16-byte dirent |
| 4 | xattr | `ino u64, namespace u8, name_len u16, name` | 15+n | xattr value record |
| 5 | free | `group u32, length u32, start u64` | 20 | flags u32 |
| 6 | checksum | `physical u64, count u16, bitmap u16` | 16 | packed CRCs |
| 7 | refcount | `physical u64, length u32` | 16 | refcount u32 |
| 8 | snapshot | `snapshot_id u64` | 12 | 320-byte snapshot record |
| 9 | orphan | `ino u64` | 12 | format-reserved |
| 10 | quota | `type u8, id u64` | 13 | 64-byte quota record |
| 11 | root | `tree_id u8` | 5 | root block + generation |

The root tree uses ID 11. It stores roots for trees 1,2,3,5,6,7, plus optional
tree 4 (xattrs), tree 8 (snapshots) and tree 10 (quotas). ID 9 (orphan) remains
format-reserved and is refused. The inode does **not** carry `extent_root`,
`xattr_root` or `quota_root`. An absent optional tree is simply not listed, so
a volume with no quotas has no tree-10 root and a pre-quota kernel refuses the
id rather than treating quota blocks as free space.

### 4.0a quota values

Tree 10 keys are `(type u8, id u64)` where `type` is `0` user, `1` group,
`2` project (any other value is refused) and `id` is the uid/gid/project id.
Values are exactly 64 bytes, little-endian:

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | `version` = 1 |
| 4 | 4 | `flags` = 0 (reserved; nonzero refuses) |
| 8 | 8 | `used_bytes` |
| 16 | 8 | `soft_bytes` (0 = unlimited) |
| 24 | 8 | `hard_bytes` (0 = unlimited) |
| 32 | 8 | `used_inodes` |
| 40 | 8 | `soft_inodes` (0 = unlimited) |
| 48 | 8 | `hard_inodes` (0 = unlimited) |
| 56 | 8 | `grace_expiry_ns` (signed; 0 = no active grace) |

`soft <= hard` when both are nonzero, and `used_*` must not exceed a nonzero
`hard_*`. `used_bytes`/`used_inodes` are the allocation the record's subject
held at the last quota-aware commit; the inode tree is the authoritative source
and a writable mount recomputes these counters at load and on `fsquota sync`.
fsck validates the encoding, type, limits and the over-hard invariant, but
accepts a stale-but-sane usage because a crash between a data commit and the
quota update leaves the record behind the inode tree rather than corrupt.
Hard limits are enforced in the kernel write path (`EDQUOT`); a soft limit is
recorded and reported but no grace-deadline timer is armed yet.

### 4.0 xattr values

Tree 4 values are versioned records, not bare bytes:

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | `magic` = `0x31584646` (bytes `46 46 58 31`, "FFX1") |
| 4 | 2 | `version` = 1 |
| 6 | 2 | `flags` = 0 (reserved; nonzero refuses) |
| 8 | 4 | `value_len` (0..=2048) |
| 12 | 4 | `value_crc` = seeded CRC32C of the value bytes |
| 16 | `value_len` | value bytes |

The record length must be exactly `16 + value_len`. The payload limit is 2048
bytes so one record fits a 4 KiB B-tree node with its key. Namespace ids are
1=`user`, 2=`trusted`, 3=`system`, 4=`security`; the stored name excludes the
Linux `namespace.` prefix. `system.posix_acl_access` and
`system.posix_acl_default` payloads use the Linux version-2 ACL encoding (see
`METADATA.md`). A default ACL is valid only on a directory. Host fsck validates
the record header, length, inner CRC and ACL encoding. The xattr tree is
optional: an empty inode has no entries and a volume with no xattr has no tree-4
root and no root entry.

### 4.1 Key order

Keys are ordered field-by-field numerically, not by `memcmp` of little-endian
bytes:

| Tree | Order |
|---|---|
| inode/snapshot/orphan | `ino` |
| extent | `(ino, logical)` |
| directory | `(dir_ino, hash64, name bytes lexicographic)` |
| xattr | `(ino, namespace, name bytes)` |
| free | `(group, length, start)` |
| checksum | `(physical, count, bitmap)` |
| refcount | `(physical, length)` |
| quota | `(type, id)` |
| root | `tree_id` |

Duplicate keys are rejected, never overwritten. Directory names `.` and `..`
are never stored. Name hashing uses SipHash-1-3 with this per-volume key:

```
k0 = LE64(uuid[0..8]) ^ checksum_seed
k1 = LE64(uuid[8..16]) ^ 0xD6E8FEB86659FD93
hash = SipHash-1-3(k0, k1, name_utf8)
```

SipHash-1-3 is the standard SipHash initialization constants, 8-byte
little-endian message words, one compression round per word, length byte in the
top byte of the final word, `v2 ^= 0xff`, then three finalization rounds.
Collisions compare the full name in the key. The hash is not a substitute for
the name.

## 5. B-tree nodes

All tree blocks are 4096 bytes. Node header:

| Offset | Size | Field | Notes |
|---|---|---|---|
| 0 | 4 | `magic` | `0x32544646` = bytes `46 46 54 32` (`"FFT2"`) |
| 4 | 1 | `tree_id` | must match the traversal tree |
| 5 | 1 | `level` | 0 leaf, max 8 |
| 6 | 2 | `flags` | zero |
| 8 | 8 | `generation` | node creation generation, nonzero |
| 16 | 8 | `owner` | 0 for live trees; snapshot id otherwise |
| 24 | 2 | `nritems` | max 504 |
| 26 | 2 | `data_start` | exactly `64 + 8*nritems` |
| 28 | 2 | `data_end` | end of packed payload area |
| 30 | 2 | reserved | zero |
| 32 | 4 | `checksum` | seeded CRC over the block with this field zeroed |
| 36 | 28 | reserved | zero |
| 64 | 8*n | item table | `key_off u16, key_len u16, val_off u16, val_len u16` |

Payloads are packed consecutively from `data_start`: item 0 key, item 0 value,
item 1 key, item 1 value, and so on, with no gaps. `data_end` is exactly the end
of the last value. Item table entries are in key order. A node parser must
reject: bad magic/tree id/CRC, nonzero flags/reserved, level > 8, item count >
504, `data_start` mismatch, overlapping/unpacked payloads, an item crossing
`data_end`, an invalid key, a wrong value size, and keys that are not strictly
increasing (equal = duplicate key).

Leaf values are type-specific (section 4). Internal values are exactly 8 bytes:
the child block number. In an internal node, `key[i]` is the smallest key in
child `i`. Lookup descends to the greatest separator `<= target`, or child 0 if
none. The first key of a child must equal its separator key exactly.

Split on insert (implemented and tested in `ffs2_core::btree`):

* A leaf that would overflow splits into left (first `m` entries) and right
  (remaining entries). The separator promoted to the parent is the first key of
  the right node. The right node keeps that key.
* An internal node splits the same way: left keeps entries `0..m`, right keeps
  `m..n`; the promoted separator is the first key of the right node and is
  removed from the parent-visible sequence by becoming the parent entry for
  right. Keys are unique, so separators remain strictly increasing.
* A root split allocates a new root at `level+1` with two entries:
  `(first key of old root, old root block)` and `(separator, right block)`.
* Splits allocate blocks through a caller-provided allocator. The read-only
  core's `btree::insert` rewrites nodes in place; the write path uses its own
  path-copying update in `ffs2-writer`, which allocates a new block for every
  node on a changed path and reuses untouched subtrees. Empty leaves are
  removed from their parent; underfull nodes are not merged in this increment.

Node generations must not be newer than the superblock generation; children
must not be newer than their parent. Live-tree owner is 0. A global fsck walk
records every referenced tree block, so a block referenced twice is a cycle,
cross-link or stale-tree reuse.

## 6. Inodes

Inode records are 256 bytes, values of tree 1 keyed by `ino u64`.

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | `mode` (POSIX type + permission bits) |
| 4 | 4 | `uid` |
| 8 | 4 | `gid` |
| 12 | 4 | `nlink` |
| 16 | 4 | `project_id` |
| 20 | 4 | `flags` |
| 24 | 8 | `size` bytes |
| 32 | 8 | `blocks` (allocated 4 KiB data blocks) |
| 40 | 8 | `generation` (inode reuse/version counter) |
| 48 | 8 | `parent_ino` |
| 56 | 8 | `rdev` |
| 64 | 8 | `atime_ns` i64 |
| 72 | 8 | `mtime_ns` i64 |
| 80 | 8 | `ctime_ns` i64 |
| 88 | 8 | `btime_ns` i64 |
| 96 | 2 | `inline_len` (0..80) |
| 98 | 80 | `inline_data` |
| 178 | 74 | reserved (zero) |
| 252 | 4 | `checksum` (seeded CRC of the record with this field zeroed) |

There are no `extent_root`/`xattr_root` fields. Mode types used by this
increment: `S_IFREG=0100000`, `S_IFDIR=0040000`, `S_IFLNK=0120000`. Other POSIX
types are format-recognized but fsck refuses them as unsupported.

Inode flags: bit 0 immutable, bit 1 append-only, bit 2 casefold, bit 3
compressed, bit 4 encrypted. Casefold/compressed/encrypted are refused unless a
future incompat feature implements them; mkfs writes 0. Mount policy for
immutable/append-only is not implemented.

Inline rules:

* `inline_len <= 80` and `inline_len == size` for inline files.
* Inline inodes have `blocks == 0` and no extents.
* Directories never carry inline data; directory `size` is 0.
* Files above 80 bytes use one or more extents. A directory has no extents.

`blocks` equals the sum of extent lengths for the inode. `nlink` for a regular
file/symlink is the number of stored directory entries pointing to it. For a
directory it is `2 + number of child directories` (`.`, `..`, and one per
subdirectory). Directory `parent_ino` is the containing directory; root's
`parent_ino` is 1.

All timestamps are signed nanoseconds since the Unix epoch. mkfs sets all
timestamps to 0 so images are deterministic.

## 7. Extents

Extent tree values are 24 bytes:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | `physical` block |
| 8 | 4 | `length_blocks` |
| 12 | 2 | `flags` |
| 14 | 2 | reserved (zero) |
| 16 | 4 | `checksum` (single-block CRC) |
| 20 | 4 | reserved (zero) |

Key: `(ino u64, logical_block u64)`; value: the extent above. Flags: bit 0
unwritten, bit 1 shared (advisory), bit 2 compressed, bit 3 encrypted.
Compressed/encrypted are refused. The refcount tree is authoritative for
sharing, not the shared bit.

Checksum rules:

* `length == 1`, written: `checksum` is `seeded_crc32c(checksum_seed, data
  block)`. It must equal the packed checksum tree entry for that block.
* `length == 1`, unwritten: `checksum == 0`; no data checksum is required.
* `length > 1`: `checksum == 0`; every written block's CRC lives in the packed
  checksum tree.
* Holes are the absence of an extent and read as zeros. Extents may not
  overlap, may not exceed `ceil(size / 4096)` logical blocks, and may not
  overlap tree blocks, the superblock slots, low reserved blocks, or the final
  1 MiB.

This increment's mkfs emits one 1-block extent for `data.bin`; multi-block
extent decode/consistency is implemented but not exercised by mkfs.

## 8. Directories

Directory values are 16 bytes:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | target `ino` |
| 8 | 1 | file type |
| 9 | 7 | reserved (zero) |

File types: 0 unknown (not stored), 1 regular, 2 directory, 3 symlink,
4 char device, 5 block device, 6 FIFO, 7 socket. The type must match the target
inode's mode.

Keys are `(dir_ino, hash64, name_len, name)` as in section 4. Directory order
is by `(hash64, name)`; a readdir cursor is `(hash64, name)` and resumes after
that exact entry. `.` and `..` are synthesized from the directory inode and
`parent_ino`; they are never stored and are rejected if found in the tree.
Names are UTF-8, 1..255 bytes, no NUL or `/`, not `.` or `..`.

The directory hash is SipHash-1-3 described in section 4.1. fsck recomputes it
for every entry.

## 9. Free-space tree

Key: `(group u32, length u32, start u64)`; value: `flags u32` (zero in this
version).

* `length > 0`; `start + length` does not overflow.
* `group == start / 32768`; the extent does not cross a 128 MiB group boundary.
* Free extents do not overlap; adjacent free extents within one group are
  coalesced (an implementation must not leave two adjacent entries in one
  group). Cross-group boundaries appear as separate entries.
* The free tree is the allocator's source of truth. Group free counts are
  derived, not stored elsewhere in this version.

mkfs reserves blocks 0..15 and the final 1 MiB, then describes the remaining
runs, split per group. A writer may free the fixture's old tree nodes in 8..15
once they are unreachable; those blocks become ordinary free extents (section
2). The mkfs reference image itself still starts its free tree at 16, so its
bytes are unchanged.

## 10. Refcount tree

Key: `(physical u64, length u32)`; value: `refcount u32` (nonzero).

* Covers every allocated data extent block and every metadata tree block.
* One refcount per allocated block in the reference image; ranges may be
  coalesced when contiguous and the refcount is equal.
* Refcount ranges do not overlap.
* The count is authoritative: for every block,
  `refcount == number of extents referencing it + 1 if it is a tree block`.
  A shared data block has one refcount per referencing extent. The advisory
  `shared` extent flag does not change the count; the refcount tree does.
* Writer rules: allocate -> count 1; reflink -> increment each shared block;
  COW/truncate/unlink -> decrement, and only a zero count returns the block to
  the free tree and removes its checksum. Metadata tree blocks are not shared
  in this increment.
* Snapshots are live records in tree 8.  The kernel M2 slice creates them,
  pins every block reachable from a captured tree (rather than a per-block born
  generation), and mounts a record read-only.  Rollback, writable snapshots and
  host snapshot creation/write-back are not implemented; see
  `ffs2/SNAPSHOTS.md` and `docs/FILESYSTEM.md`.

## 11. Packed checksum tree

Key: `(physical u64, count u16, bitmap u16)`; value: `count` little-endian
CRC32C values in ascending bit order.

* `bitmap != 0`; `count == popcount(bitmap) == 1..16`.
* Bit `i` means block `physical + i` has a stored CRC. The window always spans
  16 logical positions, but only set bits consume a value.
* The value length is exactly `4 * count`.
* Data-block CRCs use `seeded_crc32c(checksum_seed, full 4096-byte data block)`.
* Checksum items cover data blocks only. Metadata nodes, inode records and
  superblock slots have their own CRC fields; a checksum-tree entry for a
  metadata block is an error.
* Every written data block of every extent must have exactly one checksum
  entry. Unwritten extent blocks have none (a checksum tree entry for one is
  accepted but not required by this implementation).
* Every set bit must name a block in the data region (`physical + i >= 8` and
  `physical + i < total_blocks - 256`).  Canonical windows start at their
  lowest set bit and never overlap, so the final window may extend past the
  backup reserve with its trailing bits clear.  This keeps the
  reserve-boundary block covered when a dense window chain shifts left.  Older
  reference images pinned the final window to `backup_start - 16`; readers
  accept that form, and the first write canonicalizes it.

## 12. Root tree

Key: `tree_id u8`; value: `root u64, generation u64` (16 bytes).

The root tree is itself located by `superblock.root_tree`; it has no entry for
tree 11. Every required tree (1,2,3,5,6,7) has exactly one root entry. The root
node's tree id and generation must match the entry; live nodes have owner 0.
Root entries for unsupported tree ids are refused. A future tree is added by
adding a root entry, not by changing the superblock layout.

## 13. Reference mkfs image (32 MiB example)

`mkfs.ffs2 --size-mb 32 --label probe --uuid
00112233-4455-6677-8899-aabbccddeeff` produces 8192 blocks:

| Block(s) | Content |
|---|---|
| 0..3 | primary superblock slots, sequences 0..3, generation 4 |
| 4..7 | reserved, zero |
| 8 | root tree leaf (tree 11) |
| 9 | inode tree leaf (4 inodes) |
| 10 | extent tree leaf (one extent) |
| 11 | directory tree leaf (3 root entries) |
| 12 | free tree leaf (one run `[16, 7936)`) |
| 13 | refcount tree leaf (blocks 8..15, count 1) |
| 14 | checksum tree leaf (block 15, one CRC) |
| 15 | `data.bin` data block |
| 16..7935 | free |
| 7936..8191 | final 1 MiB reserve, including backup slots 8188..8191 |

Inodes: 1 root directory (nlink 3), 2 `hello.txt` (inline 18 bytes), 3
`data.bin` (4096 bytes, one extent), 4 `sub/` (empty directory, nlink 2).
Root entries: `hello.txt`, `data.bin`, `sub/`. `data.bin` bytes are
`byte[i] = (i*31 + 7) & 0xff`; its SHA-256 is recorded in
`tests/ffs2/test_ffs2.py`.

## 14. fsck expectations

`fsck.ffs2 --check` is strict on a current image: all eight superblock slots
must be individually valid, CRC-correct and agree on volume identity. It then:

1. Requires each primary superblock slot to be byte-identical to its backup
   (strict mode), then walks the root tree and every required tree, validating
   node CRC/magic/tree id/level/owner/generation, separator keys, key order,
   duplicate keys, cycles and cross-links.
2. Validates inode CRCs, local invariants, `parent_ino`, inline rules and that
   `blocks` equals extent coverage.
3. Validates extent ranges, non-overlap with metadata, logical bounds, flags,
   single-block checksum fields, and consistent written/unwritten state for a
   physical block referenced by multiple (shared) extents.
4. Recomputes every directory hash, checks target inode existence and type,
   link counts and parent membership, and rejects unreachable inodes and
   directory cycles.
5. Parses free/refcount/checksum trees, checks block accounting
   (`reserved + backup + allocated + free == total_blocks`), overlapping
   ranges, and the exact refcount for every allocated block. A duplicate extent
   without a matching refcount bump is a refcount mismatch. It also checks
   data CRCs.
6. Reports the first failure with tree/block/inode context and exits 1.
   Exit 0 means the checks above passed.

`fsck.ffs2 --repair` is the bounded host repair path.  It selects the highest
valid superblock generation and can rewrite invalid/torn/non-mirrored
superblock pairs, rebuild the free and refcount trees from the live roots,
repair redundant packed/inline data checksums when the other copy agrees with
the data, remove an extent whose inode does not exist, recompute derived inode
`blocks`/`nlink`/`parent_ino`, and rewrite or remove directory entries with a
stale hash, wrong type or missing target.  It rewrites only the tree node
blocks already allocated (same root, depth and child grouping), refuses a
node-count change, unique data/B-tree-node corruption, snapshot volumes and
xattr payload repair, and performs the work on a same-directory temporary copy
that is strictly re-checked and atomically renamed over the original.
`--dry-run` validates the same repair on the temporary copy without replacing
the original.  `ffs2-write --repair-ring` and the writer script command
`repair-refcounts` remain the writer-side transactions.

`fsck.ffs2 --check --recover` is the crash-replay mode: CRC-invalid
(torn/uncommitted) superblock slots are reported and ignored, the highest valid
generation is selected, and that generation is validated completely. Strict
mode never falls back.

The reader is lenient about superblock slots: it selects the highest valid
`sequence`; unknown incompatible features still refuse the volume.

## 15. Deliberately not implemented

* Kernel mount, VFS glue and block-layer integration are no longer absent; see
  `docs/FILESYSTEM.md`.  This section keeps only the host-tool limits.
* Snapshots: kernel M2 implements records, conservative block pinning,
  create/list/delete and a read-only snapshot mount.  Rollback, writable
  snapshots, resumable deleting, per-block generation reclamation and host
  snapshot write-back are not implemented. Reflink of data extents is
  implemented in the host writer but not exposed through the kernel.
* B-tree node merging/rebalancing: empty nodes are removed, underfull nodes are
  not merged.
* Compression, encryption, casefold, quotas, NFSv4/Windows ACLs. Linux
  `system.posix_acl_access`/`default` xattrs are stored and validated; ACL
  permission enforcement is only wired in the VFS model, not every open path.
* General repair/lost+found/scrub; the host `fsck.ffs2 --repair` is bounded to
  derived metadata and refuses unique data/B-tree corruption, snapshots,
  xattr payloads and tree reallocation. TRIM/discard is a logged hint in the
  crash simulator; the host `FileDevice` default is a no-op.
* Checksums for multi-block extent windows beyond the packed 16-block items.
  The writer emits multi-block extents and packs every written block into the
  checksum tree.
* POSIX permissions enforcement, open-file/orphan cleanup, mmap and page cache;
  this is a host tool policy layer, not a kernel VFS.
