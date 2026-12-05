# Filesystems, mount table and block devices

FerrumOS has one on-disk data filesystem, FerrumFS2 (FFS2), plus the FAT family
(FAT32/FAT16/FAT12 share one read/write driver) for the UEFI System Partition
and interchange media, and ext2/ext3/ext4 for Linux volumes.  All mount through
a small VFS and a fixed-size mount table over a logical-sector block layer.
The in-memory root, embedded initrd, `/tmp` and synthetic `/dev` tree are
volatile VFS objects.  exFAT and NTFS are active workstreams, not yet
implemented.

| Area | Status |
|---|---|
| VFS, node cache, mount table | **Implemented**, bounded (node cache 1024→262,144 growable; 64 mounts) |
| FFS2 format, mkfs, reader, host fsck/writer | **Implemented** |
| FFS2 kernel read-only mount | **Implemented** |
| FFS2 kernel COW writes, create/mkdir/unlink/rmdir/rename/link/symlink | **Implemented** |
| FFS2 persistent snapshots | **Implemented**, bounded slice |
| FFS2 xattrs and POSIX ACLs | **Implemented**; ACL enforcement in the VFS |
| FFS2 per-uid/gid/project quotas (tree 10) | **Implemented**: persisted limits, enforced hard limits, `fsquota`; soft-grace timer absent |
| FFS2 `fallocate` (0 / KEEP_SIZE / PUNCH_HOLE) | **Implemented**: real unwritten extents and block release |
| FAT12/FAT16/FAT32 read/write, VFAT LFN, 4K BPB | **Implemented**, bounded |
| FAT12/FAT16 fixed root, 12/16-bit FAT write | **Implemented**, fixed root cannot grow |
| ext2/ext3/ext4 read/write (unjournaled subset) | **Implemented**, bounded; journaled/crc16 volumes read-only |
| NTFS read-only (M1) | **Implemented**, bounded; no write path, no `$LogFile` replay |
| 4Kn logical sectors | **Implemented** on NVMe/AHCI paths; AHCI 4Kn not machine-tested here |
| Journal, in-kernel fsck/repair, LSM labels | **Not implemented** |
| Writable snapshots, rollback, kernel reflink | **Not implemented** |

QEMU suites run under TCG on this host (no `/dev/kvm`); host-only FFS2 tests run without QEMU.

## 1. Layer model

```text
shell / native syscalls (int 0x80) / Linux ABI (syscall)
                         |
                  kernel/src/vfs.rs       namespace, node cache, path walk, DAC/ACL
                         |
                  kernel/src/mount.rs     mount table, per-mount dispatch, syscall ABI
                    /              \
       kernel/src/ffs2.rs       kernel/src/fat32.rs
       kernel/src/ffs2_rw/      (read/write FAT32)
                    \              /
                  kernel/src/block.rs    512/4096-byte sectors, MBR/GPT
                    /      |      \
               ata.rs  ahci.rs  nvme.rs  virtio_blk.rs  usb.rs
```

`kernel/src/diskfs.rs` is a compatibility facade: the historical `dls`/`dcat`/`dwrite`/`dmkdir`/`drm`
commands translate `/disk`-relative paths and call the same VFS operations as `ls`, `cat` and `write`; they
do not bypass the mount table or permission checks.

`vfs::mount_boot()` probes the type-`0x99` partition and mounts FFS2 read/write at `/disk`; a type-`0xEF`
partition mounts read-only at `/esp`. `/` (memfs + initrd) and `/dev` (devtmpfs) are always present.  The
initrd is read-only; `/tmp` is writable heap-backed memfs with the sticky bit (`01777`); memfs files are
capped at 64 MiB.  Mounted-file reads and `mmap` use the RAM-derived 32–192 MiB page cache described in
[MEMORY.md](MEMORY.md); FFS2 writes are synchronous transactions, not write-back cache traffic.

**Evidence:** `kernel/src/vfs.rs`, `kernel/src/mount.rs`, `kernel/src/diskfs.rs`, `kernel/src/ffs2.rs`,
`kernel/src/fat32.rs`, `kernel/src/block.rs`.

## 2. VFS model and limits

A `Node` is a cached handle, not an inode.  The node cache is one heap-backed array addressed by flat index:
node ids are `u32` indices, so `NO_NODE` is `u32::MAX` and a stale id is detected by the slot generation
rather than by the width.  Memory nodes have `mount_id == 0`; mounted nodes carry `(mount_id, file_id)`,
where `file_id` is an FFS2 inode or FAT directory-entry location.  Lookup keys on that pair, so inode 7 on
`/disk` and inode 7 on another FFS2 volume are distinct.

The cache **grows**: it starts at `NODE_CAPACITY_INITIAL = 1024` entries and doubles when full, up to the
hard ceiling `MAX_NODES = 262,144` (2^18).  At 632 bytes per `Node` (the name
buffer grew from 64 to 256 bytes for the 255-byte VFS/FFS2 name limit) the
ceiling costs 158 MiB, and only
when that many nodes are actually live; a default boot stays at the 1024-entry initial allocation.  Growth
happens under the VFS growth lock: a complete new array is allocated and the live range copied into it
before a single store republishes the pointer, so indices, `used` flags and generations are preserved
exactly, so an open file description keeps naming the same node (its pinned generation still matches) and
its bytes stay readable across a doubling.  A failed allocation leaves the old table, its capacity and every
live node untouched and the create reports `ENOSPC` — there is no partial state.  The superseded array is deliberately retained, not
freed, because the VFS reads `NODES_PTR` without a per-read generation and a reader could still hold the
old base pointer; growth is rare (1024 → 2048 → 4096 …) and capped, so the retained total is bounded by the
ceiling.

A creation that exceeds a genuinely full 262,144-entry cache returns `ENOSPC` for the new lookup/list; the
cache is still not an on-disk inode limit.  `mem` prints `vfs: N node(s) used of LIVE live / CEILING
ceiling` so growth is observable, and `df /` reports the live capacity rather than the ceiling.

Each node stores a monotonic slot generation; an open-file description pins it, so an unlinked-but-open file
cannot be reached through a stale descriptor after slot reuse.  Unlink-while-open keeps the node and memfs
data until the last reference is released.  Directory order is the filesystem's readdir order.

| Limit | Value | Consequence |
|---|---|---|
| VFS node-name buffer | 256 bytes | 255 usable bytes plus NUL; a longer create/rename is `ENAMETOOLONG` |
| FFS2 on-disk name | 255 bytes | Same limit as the VFS, so every on-disk name is cacheable and listable |
| Path component | 255 bytes | Longer component is `ENAMETOOLONG` |
| Path text (`PATH_MAX`) | 512 bytes | Native syscalls accept 1..=511 bytes; longer is `ENAMETOOLONG` |
| Symlink target / `PATH_MAX` | 512 bytes | FFS2 targets up to 511 bytes |
| Symlink expansions | 40 | Further expansion is `ELOOP` |
| Mount point / source | 96 / 24 bytes | Longer mount point is `EINVAL` |
| Node cache | 1024 → 262,144 | Starts at 1024; doubles when full; global across all mounts |

Path resolution is symlink-aware and walks one component at a time. Intermediate symlinks are followed; the
final component is followed for open/stat/exec/chdir and not for `lstat`, `readlink`, `unlink` or `rename`.
A relative target starts at the link's parent, an absolute target at `/`. `..` is applied to the node
already reached, so crossing a mount root works; at `/` it stays at `/` rather than escaping.  The separate
textual normalizer used for mount points rejects `..` above `/` with `EINVAL`.

VFS creation addresses the same 255-byte names FFS2 stores, so a host-created 200- or 255-byte name is
listed at full length and can be opened, renamed, copied and unlinked by path.  There is no truncation
anywhere on this path: a component of 256 bytes or more is `ENAMETOOLONG` at create, rename, lookup and
`readdir`, never a shortened name.  (Before the name-width fix the VFS held 63 usable bytes while FFS2
stored 255, so a long host-created name listed as an unopenable prefix.)  The native `Dirent` wire record
grew to `name[256]` (272 bytes) for the same reason; a caller that asks for the legacy 80-byte stride gets
`ENAMETOOLONG` rather than a truncated record — see `docs/SYSCALL_ABI.md`.

The VFS stores `mode`/`uid`/`gid` and checks DAC on lookup (directory search), open, read, write, truncate,
unlink and rename.  Root bypasses read/write and may search any directory, but executing a regular file
still needs an execute bit.  `ftruncate` on an existing open file description is authorized by the
access established at `open`; a later `fchmod(fd, 0)` does not revoke it.  Path-based `truncate`
still re-checks the inode's current DAC.  This is Linux's rule and is required by wlroots, which
creates its keymap shm file, `fchmod`s the descriptor to 0 and then `ftruncate`s it.  `read`/`write`
still re-check the node DAC in this milestone, so a non-root write after `fchmod(fd, 0)` would fail
where Linux allows it; `tests/linux/fileabi_probe.c` runs as root, so its write step exercises root
bypass rather than that non-root rule.
Sticky directories and the parent set-gid rule are implemented.  For FFS2,
`system.posix_acl_access` is evaluated by the same permission path through a per-node cache; a corrupt ACL
fails closed.  FAT32 and memfs have no ACLs and use mode bits.

**Evidence:** `kernel/src/vfs.rs` (`Node`, `MAX_NODES`, `NODE_CAPACITY_INITIAL`, `NODES_CAP`,
`node_table_grow`, `NAME_MAX`, `PATH_MAX`, `MAX_SYMLINK_DEPTH`, `resolve_walk`, `may_access_node`).

## 3. Mount table and syscall surface

`MAX_MOUNTS` is 64.  Slot 0 is the in-memory root; the table is heap-allocated (64 × ~264 bytes).  At boot
`/`, `/dev`, `/disk` and `/esp` occupy four slots, leaving 60 for additional mounts.  Mount ids stay `u8`
through the VFS, the page-cache key and the syscall ABI, so a compile-time assertion keeps `MAX_MOUNTS`
below `u8::MAX`; the table is not otherwise dynamic, because a mount is a long-lived filesystem instance
rather than a per-object cache entry.  Each entry records mount point, source, kind, read/write flag,
block device and partition extent, open references, the VFS mount node, the previous host directory
identity, a page-cache generation and the filesystem instance.

Resolution is longest-prefix: `/disk/docs` selects `/disk`, while `/mnt/fs2` selects the second FFS2 mount
even though `/mnt` is in memfs.  A volume (device + start LBA + sector count) can be mounted once; a second
mount is `EBUSY`.  Reusing a mount point is `EEXIST`.  A mount is published only after the probe succeeds; a
missing mount-point directory is created and removed again on failure, so a rejected mount leaves neither an
entry nor a stray directory.  Mounting over a directory requires it to be empty.  A mount point inside
another filesystem is allowed and the host directory is restored on unmount.

`umount` returns `EBUSY` for an open file description, a child mount, a non-empty root, the memfs root or
`/dev`.  A read-only snapshot mount is the one exception to the non-empty rule: it hides no live tree and
may be detached with contents.  Read/write mounts are synced before removal; a sync failure keeps the mount
live.  A read-only ordinary mount must still be empty.  Both ABIs share the unified `fdtable`, so a native
or Linux descriptor opened on a mounted file increments the mount reference and must be closed before
`umount`.

| Number | Name | Arguments | Result |
|---|---|---|---|
| 39 | `SYS_MOUNT` | source ptr/len, target ptr/len, flags | 0 or `-errno` |
| 40 | `SYS_UMOUNT` | target ptr/len | 0 or `-errno` |
| 41 | `SYS_MOUNTS` | `MountInfo` array ptr, max entries | count or `-errno` |

`SYS_MOUNT` accepts only flag bit 0 (read-only); any other bit is `EINVAL`. `SYS_MOUNTS` accepts at most 16
requested entries but the table has 8. `MountInfo` is 112 bytes: `point[64]`, `source[24]`, `kind`, `rw`,
two pad bytes, `refs`, `free_bytes`, `total_bytes`.  Point strings truncate to 63 bytes and sources to 23.
Kind values are `0` memfs, `1` reserved/retired, `2` FAT32, `3` FerrumFS2, `4` devtmpfs, `5` ext2/3/4,
`6` exFAT, `7` NTFS.

Shell commands: `mount`/`mounts`, `mount <source> <dir> [ro] [-t fat32|exfat|ntfs|ffs2|ext4]`, `mount ffs2
<source>@<snapshot> <dir> ro`, `umount`, `blk`, `disk`, `df`, `sync`, `ffs2stat`, `ffs2snap
create|list|delete`, `fsquota list|get|set|remove|sync`, `ffs2write`, `ffs2trunc`, and the `/disk`-relative
`dls`/`dcat`/`dwrite`/`dmkdir`/`drm`.

| Condition | errno |
|---|---|
| path component too long | `ENAMETOOLONG` (-36) |
| mount point not a directory / already used | `ENOTDIR` (-20) / `EEXIST` (-17) |
| same volume, non-empty unmount, mounted snapshot delete | `EBUSY` (-16) |
| unknown device / malformed filesystem | `ENODEV` (-19) / `EIO` (-5) or `EOPNOTSUPP` (-95) |
| write on read-only mount | `EROFS` (-30) |
| directory not empty / cross-filesystem | `ENOTEMPTY` (-39) / `EXDEV` (-18) |
| permission / symlink loop | `EACCES` (-13), `EPERM` (-1) / `ELOOP` (-40) |

**Evidence:** `kernel/src/mount.rs` (`MAX_MOUNTS`, `MOUNT_PATH_MAX`, `create`, `remove`, `summary`),
`kernel/src/syscall.rs` (`MountInfo`, `sys_mount`, `sys_mounts`), `kernel/src/vfs.rs` (`mount_volume`,
`umount`), `kernel/src/shell.rs`.

## 4. Block layer and partition scan

The block layer exposes logical-sector reads/writes, a separate `flush()`, and a byte-granular
`read_bytes()` for probing unaligned structures. Filesystems hold a `VolumeDevice` pinning one partition (or
whole disk) and carrying the mount-time read-only flag.

| Item | Bound |
|---|---|
| Devices / mountable volumes | 8 / 32 |
| Logical sector size | 512 or 4096 bytes |
| ATA DMA/PIO | 512-byte sectors, LBA28 plus LBA48 when advertised; DMA with PIO fallback |
| AHCI | 512/4096 from IDENTIFY words 106/117/118, 48-bit LBA |
| NVMe | 512/4096 from active LBA format (`LBADS` 9 or 12), 64-bit LBA |
| USB BOT | 512-byte sectors only; 4Kn not registered |
| virtio-blk | 512/4096, read-only flag honored |

Names are `ata0m`, `ata0s`, `ata1m`, `ata1s`, `ahci0..`, `nvme0`, `vd0..` and `usb0...`.  A source may be
`dev` (auto-select), `dev:N` or `dev:0` (whole disk).  Without a suffix, the first partition with a
recognized filesystem type wins, then the first partition, then a whole-disk volume.

All partition LBAs are device logical sectors.  MBR entries are decoded from bytes 446..510 of LBA 0; `0xEE`
is the GPT protective entry, not a filesystem. Only the four primary MBR entries are parsed;
extended/logical partitions are not.  A disk with no usable table and no protective MBR exposes its whole
extent as partition 0, which is how a raw `mkfs.ffs2` or `mkfs.vfat` image mounts.

GPT validates the protective MBR, primary header at LBA 1 (or backup at the last LBA), `EFI PART`,
`header_size` within one logical sector, header CRC with the CRC field zeroed, `my_lba`, entry-array CRC
over exactly `entry_count * entry_size` bytes, and entry extents inside the device.  A torn primary header
or array falls back to the backup.  A protective MBR with no valid GPT exposes no whole-disk fallback.
Entry size must divide the logical sector; up to 128 entries are accepted though only 32 volumes fit.  Type
GUIDs map to MBR type bytes; unknown GUIDs become `0xF1` (explicit `dev:N` only).

Recognized types are `0x99` FerrumFS2, `0xEF` FAT/ESP and `0x83` Linux. `0x83` is reported and selectable
but no Linux filesystem driver is linked; ext2 is detected by superblock magic and reported unsupported
rather than misidentified.  There is no general partition-table rescan after boot; USB hotplug rescans the
new device.  There is no `/etc/fstab`, automounter, UUID/LABEL lookup or online resize.

`flush()` is separate: ATA (DMA or PIO) issues `FLUSH CACHE`/`FLUSH CACHE EXT`, AHCI `FLUSH CACHE (EXT)`, NVMe `FLUSH`, virtio-blk
`VIRTIO_BLK_T_FLUSH` when offered. Transfers do not flush per sector or per block; FFS2 places its three
barriers explicitly.

**Evidence:** `kernel/src/block.rs` (`MAX_DEVICES`, `MAX_VOLUMES`, `decode_mbr`, `decode_gpt`,
`scan_device`, `source_volume`), `kernel/src/ata.rs` (`LBA28_MAX`), `kernel/src/ahci.rs`,
`kernel/src/nvme.rs`, `kernel/src/usb.rs`, `kernel/src/virtio_blk.rs`.

## 5. FerrumFS2 on-disk format

FFS2 is a 4 KiB-block, little-endian, CRC32C-checksummed filesystem, format version 2.  Host tools and the
kernel compile the same `ffs2/core` codec, so mount, fsck and the writer share one byte-level contract.

| Item | Value |
|---|---|
| Block size / minimum volume | 4096 bytes / 2048 blocks (8 MiB) |
| Allocation group | 32,768 blocks (128 MiB) |
| Superblock slots | 4 primary + 4 backup |
| Backup reserve / low reserved | final 256 blocks (1 MiB) / blocks 0..7 |
| Root inode | inode 1 (no root pointer in the superblock) |
| B-tree depth / node items | 8 / 504 |

Blocks 0..3 are the primary ring; 4..7 are reserved; the allocator starts at block 8.  The last 1 MiB is
reserved for the backup ring and future duplicated metadata, so the free tree never lists it.  Free extents
never cross a 128 MiB group boundary.

### Superblock ring

Each 4096-byte slot carries magic `FFS2\r\n\0\0`, version 2, block size, `total_blocks`, UUID, 64-byte UTF-8
label, compatible/read-only/incompatible feature bits, generation, sequence, `oldest_live_gen`, root-tree
block, `backup_lba`, CRC seed, flags (clean/error/read-only) and a CRC over the slot with the CRC field
zeroed.  CRC32C uses the reflected Castagnoli polynomial `0x82F63B78`; superblock slots use the bootstrap
seed, all other objects use `crc32c_seeded(checksum_seed, bytes)`.

Backup slots mirror `total_blocks - 4 .. total_blocks`; `backup_lba` must equal `total_blocks - 4`.
Selection is the valid slot with the highest `sequence`; equal sequences must agree on UUID, geometry, root
and generation.  The read-only kernel mount and reader accept any valid selected slot.  A writable mount
requires all eight slots to decode, each primary slot to be byte-identical to its backup, every slot clean
and writable, supported features, and generation not below `oldest_live_gen`.  There is no silent fallback
to an older generation; a torn pair needs host `fsck.ffs2 --recover` / `ffs2-write --repair-ring`.

`mkfs.ffs2` writes generation 4 and sequences 0..3; the first writer commit uses sequence 4 and generation 5.  The deterministic mkfs fixture has zero timestamps.

### Trees

Every tree is a 4 KiB B-tree with a node header (`FFT2` magic, tree id, level, generation, owner, item
count, packed key/value offsets, seeded CRC) and variable-length keys ordered numerically.  The root tree
(tree 11) stores each other tree's root and generation, so adding a tree does not change the superblock.

| ID | Tree | Key | Value |
|---|---|---|---|
| 1 | inode | `ino u64` | 256-byte inode |
| 2 | extent | `ino u64, logical u64` | 24-byte extent |
| 3 | directory | `dir_ino, SipHash64, name_len, name` | 16-byte dirent |
| 4 | xattr (optional) | `ino, namespace, name_len, name` | `FFX1` record |
| 5 | free | `group, length, start` | flags |
| 6 | checksum | `physical, count, bitmap` | packed CRCs |
| 7 | refcount | `physical, length` | `u32` count |
| 8 | snapshot (optional) | `snapshot_id u64` | 320-byte record |
| 9 | orphan | format-reserved | refused |
| 10 | quota | `type u8, id u64` | 64-byte quota record (optional) |
| 11 | root | `tree_id u8` | root + generation |

Required trees are 1, 2, 3, 5, 6 and 7.  Tree 4 exists only when an inode has an xattr; tree 8 only when a
snapshot exists.  Any other root-tree id is refused.  Directory names are UTF-8, 1..255 bytes, never
`.`/`..`; the hash is SipHash-1-3 keyed from the UUID and checksum seed.

An inode is 256 bytes: mode, uid, gid, nlink, project id, flags, `u64` size, `u64` allocated blocks,
generation, `parent_ino`, `rdev`, four nanosecond timestamps, up to 80 bytes inline, and a seeded CRC.
Regular files up to 80 bytes are inline; larger files use extents.  Directories never have inline data.
`blocks` equals the sum of extent lengths.

An extent is 24 bytes: physical block, `u32 length_blocks`, flags, single-block checksum, reserved.  Extents
may be written or unwritten, may not overlap, may not exceed `ceil(size / 4096)` logical blocks, and may not
overlap metadata or the backup reserve.  Holes are absent extents and read as zeros. The format's only hard
single-extent limit is the `u32` length (16 TiB - 4 KiB); larger files use multiple extents, and inode size
is `u64`.

Every written data block has a CRC32C in the packed checksum tree; a single-block extent may carry the same
CRC inline.  Multi-block extents leave the inline checksum zero and rely on the packed tree.  Unwritten
extents have no data checksum.  The refcount tree is authoritative; the extent `shared` bit is advisory.
Covering must account for every allocated block, including metadata tree blocks and snapshot pins.

### Directories, xattrs, snapshots, quotas

Directory entries are 16 bytes (target inode, type, reserved).  `.` and `..` are synthesized.  `readdir`
order is `(hash64, name)` with a resumable cursor. Rename updates parent link counts and `parent_ino`.

Tree 4 values are `FFX1` records: magic `0x31584646`, version 1, zero flags, `value_len <= 2048`, an inner
seeded CRC, then the bytes.  Namespace ids are user, trusted, system and security; the stored name omits the
Linux `namespace.` prefix.  `system.posix_acl_access`/`default` use the Linux v2 ACL encoding.  A record
must fit one B-tree node with its key.

Tree 8 records are 320 bytes and capture twelve root descriptors, generation, label, flags, state and delete
cursor.  Tree 10 values are 64-byte quota records (version, flags, used/soft/hard bytes, used/soft/hard
inodes, grace deadline); the key is `(type, id)` with type 0 user, 1 group, 2 project.  Soft and hard limits
use 0 for unlimited.  The inode tree is the accounting source of truth: a writable mount recomputes every
record's `used_*` from it at load and on `fsquota sync`, and hard limits are enforced in the kernel write
path (`EDQUOT`).  Tree 9 (orphan) remains format-reserved and is refused.
Inode flags for immutable, append-only, casefold, compression and encryption are format fields;
casefold/compressed/encrypted are refused unless a future incompatible feature implements them, and
immutable/append-only policy is not enforced.  Device nodes, FIFOs and sockets are not a supported live
inode class for the kernel VFS.

**Evidence:** `ffs2/FORMAT.md`,
`ffs2/core/src/{superblock,btree,inode,extent,directory,free_space,refcount,checksum,key,node,snapshot,xattr,quota,orphan}.rs`,
`ffs2/mkfs/src/*`, `ffs2/fsck/src/*`, `kernel/src/ffs2.rs`, `kernel/src/ffs2_rw/`.

## 6. Kernel FFS2 read path

`Ffs2Dev` adapts a `VolumeDevice` to the core 4 KiB block device: eight 512-byte sectors per block on 512e
media, one 4096-byte sector on 4Kn.  A volume must contain a whole number of 4 KiB blocks and the superblock
must declare block size 4096.  A read-only mount pins the volume read-only; every write through it is
`EROFS`.

A read-only mount selects the superblock, loads the root and required tree roots, checks that inode 1 is a
directory whose parent is itself, then walks every required tree once.  The core walker validates node
magic, CRC, tree id, level, owner, generation, item packing, key ordering and cycle freedom.  The kernel
adds semantic range checks: extent physical ranges and logical overflow, directory key/value sizes,
free-extent group/overlap accounting, checksum-window bounds and refcount range bounds.  Optional xattrs are
decoded and ACL payloads validated.  This is a structural validator, not a deep cross-check; refcount
equality, checksum coverage, directory targets and free-space accounting are fully cross-checked only for a
writable mount.

Reads translate logical blocks through the extent cache.  Up to 16 physically contiguous blocks are fetched
as one `read_block_range` call (64 KiB on 512e) and each block's CRC is checked against the packed tree and
any inline single-block checksum.  A missing or mismatched checksum returns `EIO`, not zero bytes.  Inline
payloads are covered by the inode CRC.  Holes and unwritten extents read as zeros.  `stat`, `lookup`,
`readdir` and `readlink` use the same validated trees.

`mount ffs2 <source>@<label> <dir> ro` opens a snapshot view: captured roots are validated with the same
owner/generation rules, only `LIVE` records are mountable, and no writer is installed, so every mutation is
`EROFS`.

**Evidence:** `kernel/src/ffs2.rs` (`Ffs2Dev`, `mount`, `mount_snapshot`, `validate_trees`, `read_at`,
`read_cached`), `ffs2/core/src/volume.rs`, `tests/fs/ffs2_mount_test.py`, `tests/fs/ffs2_snapshot_test.py`.

## 7. Kernel FFS2 write path and crash consistency

A writable mount applies the strict ring policy, loads item maps into bounded heap structures, and performs
the deep cross-checks the host fsck uses.  The refcount tree is rebuilt as `block -> count` from live tree
blocks, extent references and snapshot pins and must match on disk exactly.  The checksum tree must cover
exactly the written data blocks (unwritten extents excepted). Directory targets/types, inode blocks, parent
links, xattr records and ACL payloads are validated.  Free space plus metadata reserve plus allocated blocks
must equal the volume size.  A failure returns `EIO`, `EROFS` or `EOPNOTSUPP` and publishes no mount entry;
a write mount never silently downgrades to read-only.

The COW writer supports `replace` (whole-file write at offset 0), `write` at any byte offset, `truncate`
both directions (including inline <-> extent), `create`, `mkdir`, `unlink`, `rmdir` (`ENOTEMPTY`), `rename`
with POSIX type checks and empty-directory replacement, `symlink` (target inline up to 80 bytes, extents
above), `link` for non-directories with `nlink` increments, `chmod`/`chown`, `utimensat`, xattrs, POSIX
ACL inheritance, quotas (tree 10), `fallocate` mode 0 / `KEEP_SIZE` / `PUNCH_HOLE` and snapshot
create/list/delete.

Data writes are COW even when the refcount is one.  The writer reads only the partially covered edge blocks,
allocates a new physical run (falling back to one-block extents when no run is available), writes interior
full blocks as one device-level run, inserts/splits extents, and updates packed checksums. The old mapping
stays readable until the commit publishes new roots; its blocks go to a deferred-free set.

Each mutation is one COW transaction:

```text
write new data blocks
flush                                  <- data barrier
write new metadata nodes bottom-up    <- inode/extent/directory path copies
flush                                  <- metadata barrier
write next primary superblock slot
write its backup slot
flush                                  <- commit barrier
discard freed ranges (hint, non-fatal)
publish in-memory roots
```

The inode, extent and directory trees are path-copied; untouched subtrees are reused and replaced nodes
enter `pending_free`.  The checksum tree is path-copied too: the writable mount captures its canonical
packed 16-block windows, records every checksummed data block in a dirty set, recomputes only the windows
touched by those blocks (clustering and snapping to published window starts) and rewrites the changed
leaves.  A dirty set larger than 512 blocks, more than 32 clusters or a span over 32,768 blocks falls back
to the full canonical rebuild, as does a change set over 64 Del/Put items or a near-empty checksum tree
(64 items or fewer) still taller than one leaf.  The free, refcount and root trees are still rebuilt from their item maps
each commit, but the refcount list comes from a coalesced run index updated in O(log runs), the free list is
a two-way merge of the live and pending-free maps, and each item list is cached by a mutation revision.
The free/refcount reservation is iterated to a fixed point with a count-only `required_nodes`, so reserved
and written node counts match, and `build_tree` encodes borrowed leaf items without per-leaf clones.  The
reservation carves contiguous runs from the largest free extent and releases a contiguous tail in one
batch, and unused reservation blocks enter `pending_free`; this keeps the free extent count stable across
the fixed-point iteration at the 4 KiB leaf boundary.  The incremental checksum recompute extends and
merges the dirty window range until the repacked tail ends before the next kept window, so a left-shifted
window cannot absorb keys from the next published window.  Canonical windows start at their lowest set bit
and never overlap; the final window may extend past the 1 MiB backup reserve with trailing bits clear, so
shifting a dense window chain cannot uncover the reserve-boundary block.  An older image whose final window
was pinned to `backup_start - 16` still mounts, and its first commit takes the full canonical rebuild.
A block freed by the transaction is encoded in
the new free tree but is not allocatable until the commit barrier returns, so it cannot overwrite a block
still reachable from the previous generation.  Each commit
increments `generation` and `sequence`, sets `oldest_live_gen` to the oldest retained snapshot generation
(or the new generation when no snapshot exists), and rewrites the root tree.  Data allocation leaves
`metadata_reserve = clamp(total_blocks / 200, 128, 1024)` blocks free; metadata COW may consume it.  If the
commit cannot reserve its metadata blocks it aborts before the superblock and the previous generation
remains authoritative.

The only durability barriers are the three `flush()` calls.  A commit taking at least 250 ms is reported
once; routine commits do not print serial lines. Per-boot counters are `COMMIT_COUNT`, `COMMIT_TOTAL_MS`,
`COMMIT_MAX_MS` and `SLOW_COMMIT_COUNT`.

A failed operation before commit is discarded by reloading the published state.  A failed reload or commit
I/O failure marks the mount write-failed and refuses further writes until remount, while reads continue from
the last published roots.  `fsync`/`syncfs` on FFS2 return success because every `write(2)` mutation already
committed; there is no separate write-back cache or delayed allocation.  Dirty
`MAP_SHARED` pages are flushed only by `msync`/`munmap` today, so `fsync` does not
yet cover them (documented gap).  All FFS2 mounts serialize through the global
mount lock; there is no concurrent commit and no per-inode locking.

`ffs2crash <stage>` is a test-only marker that prints `FFS2CRASH hit stage=N gen=G seq=S` and spins so the
harness can kill QEMU.

| Stage | Point | Expected state |
|---|---|---|
| 1 | before the data barrier | old generation |
| 2 | after data barrier, before metadata | old generation |
| 3 | after metadata barrier, before superblock | old generation |
| 4 | after primary superblock, before backup | torn pair: strict fsck refuses; `--recover` selects new; `--repair-ring` restores 8/8 |
| 5 | after final commit barrier | new generation |

Every non-torn crash image must be strict-clean and contain exactly old or new bytes.  The test copies each
image out, runs `fsck.ffs2 --check` and `ffs2-read cat`, then performs one further host `ffs2-write` commit
to prove the kernel image is accepted by the writer.

A writable mount loads metadata maps fully, with caps in `kernel/src/ffs2_rw/mod.rs`: 131,072 inodes,
524,288 extents, 262,144 directory entries, 65,536 xattrs, 32,768 free ranges, 524,288 refcount blocks,
524,288 checksum blocks and 131,072 tree nodes per tree.  The refcount/checksum cap of 524,288 4 KiB blocks
is 2 GiB of allocated blocks; this and free space bound practical writable file sizes.  The format itself is
not limited to 2 GiB.  A volume whose metadata exceeds the caps cannot mount writable; an explicit read-only
mount still validates and reads it.  No kernel allocation is sized from an unvalidated on-disk length.

`ffs2stat <mount>` reports the last commit shape (`+meta`/`-freed`/`last_meta`/`last_freed`) in addition to
the live generation, free and pending counts.  On the 1536 MiB / 98,304-data-block fixture, 4 KiB writes
now write **8-9** metadata blocks and take **4.8-5.6 ms** per commit (26-41x) instead of 145 blocks and
130-198 ms; the whole 64-commit run falls from **9,665 ms to 310 ms**.  `make test-ffs2-perf` fails on the
baseline at its default `--max-meta 32` bound and passes here.  `make test-ffs2` retains the read-only,
17 RW, 9 xattr and 53 snapshot checks; the fragmented test writes 400 x 64 KiB files, unlinks every other
one (202 interleaved free ranges) and forces the derived trees to grow an internal level.  Large or
scattered checksum changes take the full canonical rebuild by design; the on-disk format, snapshot pinning
and superblock publication order are unchanged.  There is no journal, write batching or physical-hardware
claim; the benchmark is QEMU TCG.

**Evidence:** `kernel/src/ffs2_rw/{mod,state,ops,commit,tree,free_map,ring,snapshot,ref_runs}.rs`, `ffs2/WRITE.md`,
`tests/fs/ffs2_rw_test.py`, `tests/fs/ffs2_xattr_test.py`, `tests/fs/ffs2_snapshot_test.py`,
`tests/fs/largefile_test.py`.

## 8. Persistent snapshots

A snapshot is a 320-byte record in tree 8 keyed by `snapshot_id u64`.  It captures twelve root descriptors
(required trees plus optional xattr, snapshot and root tree), generation, label, flags, state and delete
cursor.  Record capture is constant-size; the expensive part is computing the set of blocks the captured
roots reference.

`ffs2snap create <mount> <name>` validates a unique UTF-8 label of at most 64 bytes with no `/` or `@`,
takes `max(id) + 1`, captures live roots, walks the captured trees to pin every metadata node, data extent
block and written checksum, and inserts the record in the next COW transaction.  The maximum is 4096
records.  `ffs2snap list` prints id, generation, state, root inode and label.  `ffs2snap delete` removes the
record and mark-and-sweeps blocks that only the deleted snapshot graph retained, in the same transaction; a
snapshot whose label is mounted anywhere is `EBUSY`.  `mount ffs2 ata1s@<name> /mnt/snap ro` opens the
captured trees read-only; a read/write snapshot mount is `EROFS`, and mutation through it is `EROFS`.

Snapshots do not increment per-block refcounts.  At writable mount the kernel walks every live record's
captured trees transitively, including records embedded in older snapshots' captured snapshot trees.  Pinned
blocks stay allocated at refcount one, so COW cannot reuse them.  The writable-mount cross-check requires
`refcount tree == live tree blocks + live extents + pins` and `checksum tree == live written data + pinned
written data`.  This is a conservative reachability pin, not a per-block born-generation filter.
`oldest_live_gen` is published as the oldest snapshot generation for compatibility, but reclamation uses the
reachability walk.

`parent` is always zero; there are no snapshot chains.  Rollback, writable snapshots, resumable `DELETING`
state, kernel reflink and host-side snapshot creation are absent.  The host reader can list snapshots and
`ls`/`cat`/`stat` through `--snapshot NAME`; the host writer refuses a volume containing tree 8 rather than
dropping it.

**Evidence:** `ffs2/SNAPSHOTS.md`, `ffs2/core/src/snapshot.rs`, `kernel/src/ffs2_rw/snapshot.rs`,
`kernel/src/ffs2.rs` (`mount_snapshot`), `kernel/src/mount.rs` (`ffs2_snapshot_*`),
`tests/fs/ffs2_snapshot_test.py`, `tests/fs/largefile_test.py`.

## 9. Hard links and symbolic links

| Filesystem | Symlinks | Hard links | Notes |
|---|---|---|---|
| FFS2 | yes | yes | `S_IFLNK`/`DT_LNK`, `nlink` in the inode |
| memfs (`/tmp`) | yes | yes | target in heap data; same-directory rename only |
| initrd | no entry type | no | read-only files/directories only |
| FAT32 | `EOPNOTSUPP` | `EOPNOTSUPP` | no on-disk representation |
| exFAT | `EOPNOTSUPP` | `EOPNOTSUPP` | no on-disk representation |

VFS resolution follows intermediate symlinks and the final link according to the operation.  A relative
target expands from the link's parent, an absolute target from `/`; a mount point is a normal node whose
`mount_id` switches when the walker enters it.  After 40 expansions the walker returns `ELOOP`. `O_NOFOLLOW`
on an existing symlink is `ELOOP`; `O_CREAT` through a dangling link reports `ENOENT` rather than silently
creating the target.  `readlink` needs search permission on traversed directories, not permission on the
target.

FFS2 symlinks use the format's `S_IFLNK` inode and `DT_LNK` entry.  Targets up to 80 bytes use inline data;
longer targets are written to extents in the same COW transaction.  The VFS caps a target at 511 bytes, well
below Linux's 4095. `nlink` is stored in the inode and fsck checks it against directory entries. Hard links
are non-directory only: a directory source is `EPERM`, a cross-filesystem target is `EXDEV`, and the last
unlink frees the inode.

`ln -s TARGET PATH`, `ln SRC PATH`, `readlink`, `ls -l` and `stat` exist in the native shell; `cat`, `write`
and `run` follow links.  `lchown` and `fchownat(AT_SYMLINK_NOFOLLOW)` change the link's owner;
`fchmodat(..., AT_SYMLINK_NOFOLLOW)` is `EOPNOTSUPP`.  `renameat2` flags (`RENAME_NOREPLACE`,
`RENAME_EXCHANGE`, `RENAME_WHITEOUT`) are `EINVAL`; `O_PATH` is accepted; there is no
`fs.protected_symlinks` policy.  Host `hostfs` has no `readlink`; `ffs2-read stat`/`ls` identify symlinks
and `ffs2-read cat` prints inline targets but does not copy an extent-backed external target.

**Evidence:** `kernel/src/vfs.rs` (`resolve_walk`, `symlink_result`, `hard_link_result`),
`kernel/src/mount.rs` (`create_symlink`, `hard_link`, `read_link`), `kernel/src/ffs2.rs` (`symlink_entry`,
`link_inode`), `kernel/src/ffs2_rw/ops.rs`, `kernel/src/fat32.rs`, `tests/fs/links_test.py`,
`tests/linux/link_probe.c`.

## 10. FAT family (FAT12/FAT16/FAT32 read/write)

The FAT driver is read/write for all three widths with VFAT long names.  It serves the ESP (mounted
read-only at `/esp`) and interchange media.  One driver handles all three widths so directory, LFN, read
and write paths are identical; only FAT entry encoding and root layout differ.

* Boot signature `55 AA`; `bytes_per_sector` must be 512 or 4096 and equal the device logical sector size.  A
  512-byte BPB on 4Kn is refused with a diagnostic naming both sizes, never reinterpreted.  exFAT carries
  its own `EXFAT   ` OEM name and `55 AA` at 510 and is rejected by the FAT driver by name before any BPB
  parse; it is handled by the separate exFAT driver (section 10b).
* Power-of-two cluster size, nonzero reserved/FAT geometry, media byte `>= 0xF0`, a root cluster for FAT32 or
  a non-empty fixed root region for FAT12/16, FAT capacity for all clusters, and total sectors inside the
  device.  The width is selected by the computed cluster count per the Microsoft specification
  (`<= 4084` FAT12, `< 65,525` FAT16, otherwise FAT32), never by the `BS_FilSysType` label; a BPB whose
  fields contradict that geometry (FATSz32 with too few clusters, FATSz16 with a zero RootEntCnt, a small-FAT
  BPB claiming 65k+ clusters) is refused as `BadBpb`.  exFAT is not a FAT width and is never selected here.
* FAT32 FSInfo is validated by its signature triple.  Valid FSInfo supplies free and next-free hints; invalid
  FSInfo triggers a full FAT free count.  Hints are written to the primary and, when present, backup FSInfo.
  FAT12/16 have no FSInfo; free space is counted once at mount.
* FAT12 packs two 12-bit entries in three bytes (`n + n/2`); an entry may straddle a BPB-sector boundary and
  its second byte is read from the next sector.  Even clusters take the low 12 bits, odd clusters the high 12.
  FAT16 entries are little-endian 16-bit words.  EOC is `>= 0xFF8` / `>= 0xFFF8`; the eight values below EOC
  (bad cluster included) are reserved and rejected as chain links.  Every walk is bounded by the cluster
  count, so a cycle, a zero link, or a link outside the data region is `Corrupt`, never a hang.
* The complete root chain (FAT32) or the whole fixed root region (FAT12/16) is scanned and every entry
  validated before publication, so a cyclic chain, out-of-range start cluster or nonsense zero-cluster file is
  rejected at mount.

FAT12/16 write into the **fixed root region**, which cannot grow: a full root is `ENOSPC`, not a chain
extension.  The region is addressed internally as parent `0` (no real cluster is 0) and its entries get
`dir = u32::MAX` (`FIXED_ROOT`), so their ids never alias the root id `{0,0}`.  `Fat32::mount` accepts a
writable mount of any width when the device is writable and reports the width and mode.  The driver keeps its
own `writable()` gate, so a caller that bypassed the mount table's `ro` flag still gets `EROFS` from every
mutating entry point.  Reads (`list`, `lookup`, `stat`, `read_at` at any offset) are unchanged.

Every width shares one set of mutators.  `fat_set` merges a FAT12 entry against the neighbouring nibble of
the packed 12-bit pair (including an entry whose second byte lives in the next BPB sector), writes FAT16 as a
16-bit word, preserves the four reserved high bits of a FAT32 slot, updates every FAT copy and reads the
primary back before reporting success.  `alloc_cluster` zeroes the cluster it returns, `free_chain` is
width-aware, and a one-entry chain cache (`first`, `len`, `last` plus a cursor at the last resolved index)
keeps an append O(1) and makes a sequential write linear in the bytes written: without the cursor a large
write at a high offset re-walked the chain from the first cluster for every call, which is quadratic.  A free slot run
is contiguous in *directory order*: a run that starts at the `0x00` end marker and continues into a newly
allocated cluster keeps the first slot as its start, so new entries never land behind an end marker that
would hide them from another FAT reader.  `create`, `mkdir` (with `.` and `..`; root-child `..` is cluster
0), `unlink`/`rmdir` (directories only when empty), `rename` (same- and cross-directory, LFN slot
growth/shrink, directory `..` update) and `set_times` all work for FAT12, FAT16 and FAT32.

Writes are real partial writes: `write_at(offset, data)` extends the chain, zero-fills a hole, writes only
the affected sectors, and publishes the new first cluster/size only after the data is on the medium.  A
failed extension is rolled back (the old chain is re-terminated and the new clusters freed), so a write that
fails with `ENOSPC` leaves the target's previous bytes and size intact.  `truncate_to(size)` shrinks by
publishing the smaller size before freeing the tail, and grows by extending and zero-filling (FAT has no
holes).  The VFS routes FAT through `write_file_at`/`truncate_file`, so there is no whole-file
read-modify-replace and no 256 MiB cap.

FAT32 FSInfo is maintained exactly: a valid free-count hint is used at mount, the `0xFFFFFFFF` "unknown"
sentinel (or an out-of-range value) triggers a full FAT count, and `sync` writes the counted free/next-free
values back to the primary and (when present) backup FSInfo.  The `fsck.fat` clean-shutdown bit in FAT[1] is
cleared on the first mutation and set again only after every data/FAT/directory write has been issued and
flushed; FAT[0]/FAT[1] keep their reserved bits.  FAT12's FAT[1] is left untouched because `fsck.fat` does
not check a clean bit for that width.  FAT has no journal: the two FAT copies are written sequentially, so a
crash between them can leave them divergent and `fsck.vfat` is the repair tool.

Bare `mount <src> <mnt>` auto-detects all three widths.  `fat32::Fat32::probe` parses the boot sector with
the same `Geometry::parse` the driver's own `mount` uses and reports the width it computes, so the probe can
only claim a volume the mount path accepts; a FAT-shaped BPB it refuses is reported as
`BadBpb`/`Corrupt`/`Unsupported` through the bare form too, never detected and then failed at mount.  The
explicit form (`mount fat32|fat|vfat <src> <mnt>`) still works and resolves the same width from the same BPB;
the type name covers the whole family because `FsKind` has one FAT variant.  A bare mount of any width is
read-write; add `ro` to mount read-only.  exFAT is claimed only by the
exFAT driver's own probe (section 10b), never by the FAT family.

Entries support 8.3 names with NT lowercase flags, VFAT LFN runs with checksum/sequence validation, volume
labels (skipped), deleted `0xE5` and the `0x00` end marker.  Lookup is ASCII case-insensitive and accepts
the 8.3 alias of a long-named file.  A new long name gets a collision-checked `NAME~N.EXT` short alias and
an LFN run.  The SFN+LFN run must fit one cluster, otherwise `ENAMETOOLONG`; with 512-byte clusters this
bounds a long name well below 255 bytes.  Non-ASCII LFN bytes are stored verbatim but decoded as `?`, so
non-ASCII names do not round-trip; there is no UTF-16.

Read follows the cluster chain.  The on-disk `u32` size field allows 4 GiB; `write_at`/`truncate_to` reject
offsets or sizes above `u32::MAX` with `EFBIG` (`TooLarge`).  Reads above `u32::MAX` offset return EOF.

Rename returns the entry's new `FileId`: a longer name can need more slots than the old run and the entry
moves, so the VFS re-keys its node to the new directory-entry location (the FAT file id *is* the slot).  It
handles same-directory and cross-directory moves, LFN slot growth/shrink, directory `..` updates and
non-directory destination replacement; the VFS removes a non-directory destination first, so that
replacement is not atomic.  `tests/fs/fat_rename_test.py` exists but is not wired into a Makefile target;
`make test-fat12-16` now covers rename on all three widths.

FAT has no hard links, symlinks, mode/uid/gid, xattrs, ACLs or per-entry `fsync`.  `stat` reports 0755 for
directories, 0644 for files, uid/gid 0, and one DOS write timestamp for atime/mtime/ctime.  That timestamp
has two-second resolution and no timezone; FerrumOS interprets it as UTC.  New entries are stamped with the
RTC value captured when the filesystem was mounted, not at each write; `utimensat` can update a specific
entry's write time.  There is no journal; FAT copies are written sequentially, so a crash between copies can
leave them divergent and `fsck.vfat` is the repair tool.

**Evidence:** `kernel/src/fat32.rs` (`mount`, `validate_root`, `load_fsinfo`, `write_fsinfo`,
`load_reserved_fat`, `fat_get_copy`/`fat_set`, `find_free_run`, `write_slot`, `ensure_chain`,
`write_at_raw`, `truncate_to`, `create`, `unlink`, `rename`), `kernel/src/mount.rs`,
`tests/fs/mount_fat_test.py`, `tests/fs/fat_negative_test.py`, `tests/fs/fat_rename_test.py`,
`tests/fs/4kn_test.py`, `tests/fat/fat12_16_test.py` and `tests/fat/fat_write_test.py`
(`make test-fat12-16`, BIOS + UEFI for the read matrix and BIOS for the write matrix).  The write gate
builds real `mkfs.vfat` FAT12 (256 KiB, 475 clusters, one sector per cluster, so the fill also crosses the
FAT12 sector boundary at entry 341)/FAT16/FAT32 images, drives create/write/append/offset-write/
multi-cluster/truncate/LFN/rename/mkdir/rmdir/unlink and an ENOSPC fill in the guest, reboots to re-read and
re-write, and requires host `fsck.vfat -n` 0 errors plus `mdir`/`mtype` byte equality.

## 10a. ext2/ext3/ext4 (read/write subset)

Every Linux-installed volume is ext4, so this is the format that matters for interchange.  The driver
reads ext2, ext3 and ext4 and writes the unjournaled subset it can keep consistent.  A writable mount is
accepted only when:

* the volume has **no journal** (`HAS_JOURNAL`) and no `RECOVER`; this driver has no journal replay or
  commit, so a journaled volume is refused with `EROFS` **before** a mount entry exists and stays
  available read-only;
* the checksum scheme is one the writer can maintain: `metadata_csum`/`metadata_csum_seed` (CRC32C) or no
  checksum at all.  A crc16 `uninit_bg`/`gdt_csum` volume is refused for writes rather than mounted and
  corrupted later;
* the superblock is marked clean.  A crash leaves the volume dirty and the next writable mount refuses it
  until the host runs `e2fsck`.

The writable path covers block and inode allocation with real `ENOSPC`, extent-tree and classic indirect
block mapping, `write`/append/partial overwrite, `truncate` (including a partial trailing block and sparse
extension), create/`mkdir`/`symlink`/`link`, `unlink`/`rmdir`, `rename` within one mounted volume, and
`chmod`/`chown`/`utimes`.  Directory inserts split a record when it has no slack and append a block when
the block is full; deletes merge into the previous record.  A depth-0 htree directory is linearized before
its first write; a deeper tree is refused rather than losing its index nodes.

| Piece | Supported |
|---|---|
| Block size | 1024 / 2048 / 4096 (larger refused) |
| Revision | 0 and 1; inode size 128..=1024 |
| Descriptors | 32-byte, plus the 64BIT high words and META_BG placement |
| Feature bits accepted | `FILETYPE`, `META_BG`, `EXTENTS`, `64BIT`, `MMP`, `FLEX_BG`, `CSUM_SEED` |
| Feature bits refused by name | `RECOVER`, `INLINE_DATA`, `BIGALLOC`, `ENCRYPT`, `CASEFOLD`, `COMPRESSION`, `JOURNAL_DEV`, `EA_INODE`, `DIRDATA`, `LARGEDIR`, and any unknown incompatible bit |
| Writable feature set | unjournaled, `metadata_csum` (CRC32C) or no checksum; `HAS_JOURNAL`, `RECOVER`, `GDT_CSUM`/`uninit_bg` refused |
| File mapping | Extent trees to depth 5, written and unwritten (`ee_len > 0x8000`) extents; classic 12-direct / single / double / triple indirect map for ext2 inodes |
| Allocation | Per-group block/inode bitmaps with real `ENOSPC`, `bg_free_blocks`/`bg_free_inodes`/`bg_used_dirs`/`bg_itable_unused` maintenance and superblock counter recomputation |
| Checksums | Superblock, group descriptor, inode, directory tail, extent block and both bitmap CRC32C values written with e2fsprogs' raw-register convention (no final XOR) |
| Names | `ext4_dir_entry_2` with and without `FILETYPE`, 4-byte alignment, deletion markers, metadata-checksum tail; up to 255 bytes |
| Links | Fast symlinks (`i_size <= 60`, no data blocks), slow symlinks (direct pointers), hard links sharing the inode and its `i_links_count` |
| Other inodes | Block/char/fifo/socket reported as "other" with the real `st_mode` |
| Crash ordering | Data, inode, bitmap, group descriptors, superblock, with device flushes; freed blocks/inodes are deferred until the inode that referenced them is durable |

A volume with `RECOVER` set is refused: this driver never replays a journal, so a filesystem whose committed
metadata still depends on one is not the tree the VFS assumes.  Metadata checksums are written but not
verified on read; `DIR_INDEX` leaves are walked linearly (the htree root lives in the record padding and is
skipped by the normal walk), and there are no xattrs or ACLs — `xattr_get` reports the attribute absent and
`setxattr` returns `EOPNOTSUPP` rather than guessing.  Every on-disk length, index, block number and record
is bounded against the superblock, so a malformed image returns an error and never panics, loops or
addresses outside the volume.

Without a journal the guarantee is ordered writes, not atomic transactions: an interrupted mutation can
leak an allocated block or an inode that no directory references (which `e2fsck` repairs), but it cannot
leave a live pointer to a block that is marked free or free a block an inode still uses.  The mount clears
`VALID_FS` before its first change; `sync` and `unmount` set it again once everything is durable, so a
cleanly synced image passes `e2fsck -fn`.  `sync` is a real durability point for the deferred frees and
the clean state; every mutation already committed its bitmaps, descriptors and superblock.

Node keying is `(mount_id, file_id(u32))`, so equal inode numbers on two different mounts stay distinct.
Hard links produce distinct VFS nodes that share the inode number and report the inode's `nlink`.

Auto-detection probes FFS2 first, then the whole FAT family through `fat32::Fat32::probe`, then the
`0xEF53` superblock magic at byte 1024 (`1024 + 0x38`), so ext4 can never shadow either of the native
formats and a FAT12/16 volume is found by its BPB.  `MountInfo.kind` is `5`, and `statfs` reports
`EXT2_SUPER_MAGIC` (`0xEF53`) with the real block totals.

**Evidence:** `kernel/src/ext4.rs`, `kernel/src/mount.rs`, `tests/fs/ext4_ro_test.py`,
`tests/ext4/ext4_rw_test.py`, `make test-ext4`.  The read gate builds three images with host
`mke2fs`/`debugfs` and compares the guest's results against `dumpe2fs` (a 256 MiB ext4 with 4 KiB blocks,
a 64 MiB ext2 with 1 KiB blocks and indirect mapping, and a 64 MiB ext4 with 1 KiB blocks and depth-2
extent trees).  The write gate builds fresh unjournaled images with `mke2fs`, injects a native probe into
the boot image's FFS2 partition, has the guest create/write/append/truncate/rename/unlink/mkdir/rmdir and
split a directory past one block on 4 KiB ext4, 1 KiB ext2 and 1 KiB ext4, then checks with independent
host tools: `e2fsck -fn` exit 0 with no "Fix?" lines, `debugfs` exact sizes/contents/300-entry directory,
`dumpe2fs` header free counters equal to the group sums, a second boot reads the persisted bytes, a 4 MiB
volume reaches `ENOSPC` and is cleanly unmounted (`state=clean`), and a journaled control is refused
read-write, mounts read-only and stays byte-identical.  Non-claims: no journal replay/commit, no htree
index maintenance beyond linearizing a depth-0 tree, no xattrs/ACLs, no inline data, no bigalloc, no
encryption/casefolding, no quotas, no physical-media validation.

## 10b. exFAT (read/write M1)

exFAT is the default filesystem on SDXC cards and most large USB drives.  `kernel/src/exfat.rs` is a
read/write M1 driver for one volume at a time; it is a separate on-disk format from FAT and is selected by
its own probe, never by a FAT BPB.

* **Probe/validation.** The first sector must carry `EXFAT   ` at offset 3, `55 AA` at 510 and a zero
  `MustBeZero` field (11..64).  The 512/4096-byte sector-size shift must equal the device logical sector
  size; a 512-byte exFAT volume on 4Kn (or the reverse) is refused with both sizes named.  The cluster-size
  shift (max 32 MiB clusters), one or two FATs, FAT offset/length, cluster-heap offset/count, root cluster,
  volume length, FAT capacity for every cluster and heap-end bounds are checked before any other sector is
  read.  The main boot region is the first 11 sectors; its 32-bit rotate/add checksum (VolumeFlags at
  106/107 and PercentInUse at 112 excluded) must match every word of sector 11, and the backup region at
  sectors 12..22 with checksum sector 23 must match the main geometry.  A mismatch is a named `Corrupt`
  refusal, never a reinterpretation.  The up-case table's 32-bit checksum, the allocation-bitmap length,
  the metadata clusters' bitmap bits and the root FAT chain (range, cycle and EOC) are validated at mount.
* **Metadata.** The root directory is a FAT chain.  The `0x81` allocation-bitmap and `0x82` up-case-table
  entries are read as contiguous metadata streams; their FAT chains are checked for contiguity.  The up-case
  table is decoded to `u16` mappings (indices beyond the table map to themselves) and used for
  case-insensitive lookup and name-hash validation.  The `0x83` volume label and benign `0xA0`/`0xA1`/`0xA2`
  and vendor entries are skipped, never treated as files.
* **Entry sets.** A file/directory is a primary `0x85` entry, a stream extension `0xC0` and 1..17
  `0xC1` name entries (UTF-16LE, 15 units each, max 255 units).  The 16-bit set checksum (primary bytes 2/3
  excluded) and the up-cased name hash are verified on every parse.  Deleted entries have bit 7 clear in
  every entry of the set and are skipped; `0x00` ends the directory.  `NoFatChain` streams are read
  contiguously, everything else follows the FAT chain with a bounded cycle/range check.  `ValidDataLength <
  DataLength` reads as zero after VDL without touching those disk bytes.
* **VFS read path.** `lookup` compares UTF-8 query names decoded to UTF-16 through the up-case table;
  `readdir`/`ls` convert the on-disk UTF-16 name to UTF-8 (a name longer than the VFS's 255-byte name buffer
  is reported `NameTooLong`, never truncated); `read` handles arbitrary offsets, partial clusters and the
  VDL zero-fill; `stat` maps directory/file modes to `040755`/`0100644`, uid/gid to 0 and exFAT's
  create/modify/access timestamps to ctime/mtime/atime.  exFAT stores no POSIX owner or permission bits, so
  `chmod`/`chown`/xattrs/ACLs/symlinks/hard links are `EOPNOTSUPP`.
* **Write path.** Mounting read-write refuses a volume whose VolumeDirty or MediaFailure flag is set (the
  read-only mount still works) and refuses TexFAT (`NumberOfFats == 2`).  The allocation bitmap is loaded
  and updated in memory, flushed by `sync`; FAT chains and cluster zeroing are written through.  Create,
  write/append/partial overwrite (read-modify-write per sector), truncate/grow with zero fill, unlink,
  mkdir/rmdir, directory growth (FAT or contiguous `NoFatChain` directories) and rename are implemented.
  Every mutation sets VolumeFlags bit 1 in both boot regions before its first write and `sync` clears it
  after flushing the bitmap; unmount calls `sync`.  Rename rewrites an entry set in place when the new name
  fits, otherwise allocates a new slot and records an old-id -> new-id forwarding pair so the VFS's live
  `file_id` stays resolvable; the old slot range is reserved from reuse for the lifetime of the mount so a
  new file cannot inherit a stale forwarding id.  Moving a directory into its own subtree is rejected.
* **Integration.** `FsKind::Exfat` is named `exfat`, reports `EXFAT_SUPER_MAGIC` (`0x2011BAB0`) through
  statfs and `MountInfo.kind = 6`, is reachable as `mount exfat <src> <mnt>` and through the Linux
  `mount(2)` fstype `exfat`.  Detection order is FFS2, exFAT, the FAT family, ext4; an exFAT-shaped boot
  region the driver refuses is reported with its own reason through the bare `mount` form.
* **Limits and non-claims.** No TexFAT, no 4Kn exFAT fixture (the sector-size checks exist but only 512-byte
  fixtures are gated), no physical SDXC/USB media, no journal (exFAT has none), no crash-consistency claim
  beyond the dirty flag plus `fsck.exfat`, no fsck/repair in the kernel, no backup-region recovery, no
  POSIX metadata, no symlinks/hard links/xattrs/ACLs, no quotas, no compression or encryption (the format
  defines neither), no >16,384-entry directories, no >16 MiB allocation bitmaps or >128 KiB up-case tables,
  and no multiple concurrent writable mounts of the same volume.  Directories created by this driver use FAT
  chains; growing a foreign `NoFatChain` directory that must be converted to a chain is on-disk correct, but a
  live VFS id created before that conversion is not guaranteed stable (a remount re-reads the flag).  The
  driver reads and writes the format as
  specified; it does not claim interoperability testing beyond the host `mkfs.exfat`/Linux-driver fixtures
  and `fsck.exfat -n` in `make test-exfat`.

**Evidence:** `kernel/src/exfat.rs`, `kernel/src/mount.rs`, `kernel/src/shell.rs`,
`kernel/src/linux.rs` (`ns_kind_from_fstype`), `tests/fs/exfat_probe.rs`, `tests/fs/exfat_test.py`,
`make test-exfat`.  The gate formats 64 MiB volumes with host `mkfs.exfat`, populates one through the host
Linux exFAT driver and re-lays-out one contiguous, one fragmented and one VDL<DataLength file with a host
patcher (each step `fsck.exfat -n` clean), has the guest recursively read every file with exact size/FNV/mode
checks, case-insensitive and UTF-16 long-name lookups, EROFS on the read-only mount, then create/write/
append/overwrite/truncate/grow/rename/unlink/mkdir/rmdir and a 40-file directory growth on a second image.
After the guest run `fsck.exfat -n` must be clean and an independent host exFAT reader must return the exact
persisted bytes; a second boot re-reads them; a dirty control must refuse read-write and mount read-only; a
corrupt boot-checksum control must be refused by name; and the read/dirty/corrupt images plus the boot image
are SHA-256 compared before/after.

## 10c. NTFS (read-only M1)

Windows-formatted disks use NTFS, so FerrumOS has a reader for the on-disk format.  The driver is
**read-only by construction**: a writable mount request is refused with `EROFS` before a mount-table entry
exists, every VFS mutator returns `EROFS`, and the driver has no write routine.  It does not replay
`$LogFile`.  A volume whose `$Volume` `$VOLUME_INFORMATION` dirty flag is set is still mounted read-only,
but the mount prints `WARNING: volume is dirty` and the shell mount line includes `dirty`; a dirty volume is
never presented as clean.

| Piece | Supported |
|---|---|
| Boot sector | `NTFS    ` OEM name, `0xAA55`, 512- or 4096-byte logical sectors (must equal the device), power-of-two cluster size, `$MFT`/`$MFTMirr` clusters, signed clusters-per-record/index-buffer, volume serial |
| MFT records | `FILE` magic, 512-byte update-sequence units, sequence numbers, in-use/directory flags, base-record reference |
| Attributes | `$STANDARD_INFORMATION`, `$FILE_NAME`, `$DATA` (resident and non-resident), `$INDEX_ROOT`, `$INDEX_ALLOCATION`, `$BITMAP` |
| Attribute lists | `$ATTRIBUTE_LIST` extension records, including a `$DATA` split across the base and an extension record (merged by `start_vcn`); the fixture also moves `$FILE_NAME` to an extension record (directory names come from the index, so this is extra attribute-list coverage) |
| Runlists | Variable-length signed LCN deltas, sparse runs (`lcn == None`), partial clusters, initialized-size (valid-data-length) zero fill |
| Directories | `INDEX_ENTRY`/`FILE_NAME` keys, `INDX` blocks with their own fixups, `$BITMAP` allocation, `$I30` index name, DOS 8.3 alias skipped in `readdir` but accepted by `lookup` |
| Names | UTF-16LE ↔ UTF-8, the `$UpCase` table for full Unicode case folding; ASCII-only fold if `$UpCase` is unreadable (named on the serial console) |
| Metadata | Directories `0755`, files `0644`, uid/gid 0; NTFS `$STANDARD_INFORMATION` access/modification/MFT-change times, allocated-size blocks, record hard-link count |

Node keying is `(mount_id, file_id(u64))`, where the id is `(sequence << 48) | MFT record number`; a stale
sequence is `ENOENT`.  The root is record 5.  `MountInfo.kind` is `6` and `statfs` reports
`NTFS_SB_MAGIC` (`0x5346544E`) with the real cluster totals and the `$Bitmap` free count.

Auto-detection probes FFS2 first, then NTFS (OEM name + `0xAA55`) before FAT, then the ext4 magic.  The
probe only identifies the format; the driver re-validates the whole boot sector, `$MFT`, `$Volume` and root
record at mount.  The Linux ABI maps `ntfs`/`ntfs3` to the same driver; a writable `mount(2)` gets `EROFS`.

Deliberately refused or unsupported, by name:

* Any write path (M1), `$LogFile` replay and `$MFTMirr` recovery.  `$LogFile` replay remains **out of
  scope**: it needs the full NTFS log-restart/redo/undo machinery and a write path to apply it, so a dirty
  volume is mounted read-only with a named warning and never presented as clean.  Dirty volumes are
  read-only with a diagnostic.
* Compressed (`0x0001`) and encrypted (`0x4000`) `$DATA` attributes: `stat` still reports the size, but
  `read` returns `EOPNOTSUPP` rather than returning compressed/encrypted bytes as file data.
* Alternate data streams: only the unnamed `$DATA` stream is exposed.  Reparse points/symlinks, object ids,
  quotas, USN, security descriptors and ACLs are not decoded.
* 4Kn media beyond the sector-size check: a 4096-byte boot sector is accepted **only** when the device
  itself reports 4096-byte logical sectors; a 4096-byte BPB on a 512-byte device (or the reverse) is refused
  by name because every LCN/offset would be ambiguous.  `make test-ntfs` boot 3 mounts a real 4096-byte
  NTFS volume over a q35 NVMe namespace and reads MFT records, INDX blocks and multi-cluster data exactly.
* `$MFT` attribute lists: record 0's `$DATA` must be wholly in record 0, and the bootstrap read of MFT
  record 0 assumes its first record is contiguous from the boot sector's `$MFT` cluster.  A volume whose
  first record is split across non-contiguous runs fails that parse and is refused by name rather than
  misread.
* NTFS metadata files (`$MFT`, `$Extend`, `$UpCase`, ...) are hidden from `readdir` and `lookup`; only user
  files are exposed.  A user file that merely starts with `$` but lacks the NTFS system attribute stays
  visible.
* NTFS names whose UTF-8 encoding exceeds the 255-byte VFS name buffer are skipped in `readdir` (never
  truncated into a different name); lookups of such a name return `ENAMETOOLONG`.
* The driver is not a Windows ACL mapping and has no physical-media validation.

**Evidence:** `kernel/src/ntfs.rs`, `kernel/src/mount.rs`, `tests/ntfs/ntfs_test.py`,
`make test-ntfs`.  The gate builds five images with host `mkfs.ntfs`/`ntfs-3g` (64 MiB 4K-cluster main and
fragmented volumes, a 16 MiB 512-byte-cluster volume, a dirty copy and a 4096-byte-sector image), injects a
static native probe into the boot image's FFS2 partition, and compares the guest's reads, hashes, names,
sizes, modes, nlink, times and statfs totals against `ntfscat`/`ntfsls`/`ntfsinfo` and the raw boot sector.
The fragmented volume's 300-run `$DATA` is split by a non-resident `$ATTRIBUTE_LIST`; the 512-byte-cluster
volume's 4096-byte `INDX` blocks span eight clusters.  Every mutator must return `EROFS` (-30), a writable
mount is refused before an entry exists, a second mount is `EBUSY`, a dirty volume mounts read-only with the
named warning, and a 4Kn-shaped image is refused by name.  The boot image and all fixture SHA-256 values
must be unchanged after the run.

## 11. 4Kn storage

FerrumOS addresses block devices in their logical sectors; a 4096-byte device is never presented to a
filesystem as 512-byte.

* `blk` prints geometry and labels 4096-byte devices `(4Kn)`.
* AHCI takes the sector size from IDENTIFY words 117/118 when word 106 advertises them; NVMe takes it from
  `LBADS`; legacy ATA (DMA/PIO) and USB BOT are 512-byte transports.  USB BOT 4Kn devices are reported and not
  registered.
* MBR `start_lba`/`sector_count` are logical sectors.  GPT headers are read at LBA 1 / last LBA; header CRC
  covers `header_size` bytes; `my_lba` must match; the entry array is CRC'd as the exact `entry_count *
  entry_size` stream.  Torn primary falls back to backup; protective MBR with no valid GPT exposes no
  whole-disk volume.
* FAT32 requires `bytes_per_sector == device logical sector size`; a 4Kn image uses a 4096-byte BPB
  (`mkfs.vfat -S 4096`).
* FFS2 keeps a 4096-byte block: eight 512-byte sectors or one 4096-byte sector per block.  `mount` rejects a
  volume that is not a whole number of 4 KiB blocks.

`make test-4kn` builds a 640 MiB 4Kn NVMe disk with a 320 MiB FAT32 partition and a 64 MiB FFS2 partition,
mounts both read/write, reads 8.3/LFN and subdirectory files, writes files, and checks host images with
`fsck.vfat`, `mdir`, `mtype`, `fsck.ffs2` and `ffs2-read`.  A second boot checks a 4Kn MBR and rejects a
512-byte FAT on 4Kn.  A third tears the primary GPT header CRC and recovers both partitions from the backup.

QEMU 8.2 cannot instantiate a 4096-byte-LBA `ide-hd` (its IDE device requires `discard_granularity` 512), so
AHCI 4Kn is code-complete but not machine-tested here.  NVMe 4Kn exercises the same block/filesystem paths
end to end.  USB BOT 4Kn remains rejected; boot loaders and embedded images remain 512-byte.

**Evidence:** `kernel/src/block.rs`, `kernel/src/ahci.rs`, `kernel/src/nvme.rs`, `kernel/src/usb.rs`,
`kernel/src/fat32.rs`, `kernel/src/ffs2.rs`, `tests/fs/4kn_test.py`, `docs/BUILDING.md`.

## 12. Host tools, hostfs and fsck

`ffs2/` builds an allocation-free `no_std` core plus host tools:

| Tool | Function |
|---|---|
| `mkfs.ffs2` (`ffs2-mkfs`) | deterministic image, 4 primary + 4 backup slots, fixture root/inode/extent/directory/free/refcount/checksum trees |
| `ffs2-read` | `super`, `ls`, `cat`, `stat`, `xattr`, `extents`, `tree`, `hash`, `snapshots`, `quota`, `statfs`; `--snapshot NAME` for `ls`/`cat`/`stat` |
| `ffs2-write` | host writer: create/mkdir/write/truncate/rename/link/reflink/symlink/xattr/fallocate/punch, `quota-set`/`quota-remove`/`quota-list`/`quota-sync`; `--repair-ring`, `repair-refcounts` |
| `fsck.ffs2` | strict `--check`, crash-replay `--check --recover`, bounded `--repair [--dry-run]` |

`mkfs.ffs2 --size-mb 32 --label probe --uuid 00112233-4455-6677-8899-aabbccddeeff` produces 8192 blocks; two
runs are byte-identical (`sha256 110c72b18b16e927ccd878e1df3630e3ad6eafa0c6f68a51ed103c671abaa721`). The
minimum size is 8 MiB.  `tools/mkffs2.py` wraps `ffs2-mkfs` and an `ffs2-write` transaction, produces
`build/ffs2.img`, creates parent directories for injected files, uses mode 0755 for `--put` and an explicit
octal mode for `--put-mode`.  The auth image uses `--put-mode` for `/bin/{su,passwd}` (04755 root:root) and
`/etc/shadow` (0600 root:root); owner is root because `ffs2-write create` has no chown command.  The final
image is reproducible only without injection, because injection commits RTC-timestamped transactions.

`ffs2-read super` prints all eight slot CRCs plus selected sequence, geometry, UUID, label, features, seed,
roots and flags.  `fsck.ffs2 --check` prints `8/8 slots valid`, counts and `clean`; inconsistencies print
tree/block/inode context and exit 1.

Strict `--check` requires all eight slots valid and each primary byte-identical to its backup, then
validates tree CRCs/structure/cycles, inode CRCs and local invariants, extent ranges/overlaps, directory
hashes/targets/link counts, free/refcount/checksum accounting and data CRCs.  Tree 4 xattrs and ACL payloads
are validated; tree 8 snapshots are read for snapshot volumes; tree 10 quota records must decode, use a known
type and keep `soft <= hard`.  A stored usage above a hard limit is legitimate (an administrator may lower a
limit below current usage) and the kernel then refuses further allocation; fsck does not report it as corrupt. `--recover` ignores CRC-invalid/torn slots,
selects the highest valid generation and validates it.  Strict mode never falls back.

`--repair` is bounded derived-metadata repair, not general fsck.  It rewrites non-mirrored/invalid
superblock pairs from the selected generation, rebuilds free/refcount trees from live roots, corrects
redundant packed/inline checksums only when the other copy agrees with the data, removes an extent whose
inode does not exist, recomputes unambiguous inode `blocks`/`nlink`/`parent_ino`, and rewrites/removes
directory entries with a stale hash, wrong type or missing target.  It rewrites only existing tree nodes (no
allocation, no node-count change), works on a same-directory temporary copy, strictly re-checks it, then
atomically renames it over the original.  It refuses unique data/B-tree-node corruption, snapshot volumes,
xattr payload repair, orphan-inode lost+found recovery and any repair that would change the node count.
`--dry-run` does the same on a temporary copy and deletes it. There is no kernel fsck/repair and no
`lost+found`.

`/disk/etc/shadow` is the writable auth database (0600 root:root).  FFS2 stores the mode/uid/gid and
ordinary xattrs/ACLs, but the platform has no native `fsync`; `passwd` uses tmp+rename and FFS2 COW metadata
as the crash backstop, not a proven power-loss durability or secure-erase claim.  Snapshots can retain old
hashes, so snapshot access is root-only in this M1.

`hostfs --image FILE [--check] [--put HOST GUEST]... [--put-list FILE] [--get GUEST HOST] [--ls PATH]` edits
FFS2 images offline.  Repeated `--put` writes share one transaction; parent directories are created and host
permission bits preserved.  `--get` does not preserve host mode.  `--check` runs strict fsck and prints
`RESULT: PASS`/`FAIL`.  `hostfs` has no `readlink`, snapshot creation or directory removal.

Host suites run on this tree: `tests/ffs2/run.sh` EXIT 0 with 21 read-only/probe checks, 19 write/COW/
ENOSPC/corruption checks, 23 repair checks (including a live quota tree preserved byte-identically) and
15 quota/fallocate/punch checks (persistence, lowered-limit fsck rule, unwritten allocation, sparse and
mid-block punch, truncate shrink/regrow).  Guest suites: `make test-ffs2-quota` EXIT 0 (14 host + 12 guest
checks; EDQUOT on a hard inode limit, real `fallocate`/`PUNCH_HOLE`/`statvfs`/`st_blocks` through libc, and a
5-case quota-set/remove crash matrix), `make test-ntfs` EXIT 0 (including a real 4Kn NVMe mount),
`make test-fs`, `test-ffs2`, `test-ffs2-rw`, `test-ffs2-snap`, `test-4kn`, `test-largefile`, `test-ext4`,
`test-exfat` and `test-fat12-16` all EXIT 0.

**Evidence:** `ffs2/README.md`, `ffs2/mkfs/src/*`, `ffs2/reader/src/*`, `ffs2/writer/src/*`,
`ffs2/fsck/src/*`, `hostfs/src/main.rs`, `tools/mkffs2.py`, `Makefile` (`ffs2-tools`, `hostfs`, `fs`,
`ffs2-inspect`), `tests/ffs2/{test_ffs2,test_write,test_repair}.py`.

## 13. Default images and large-file evidence

The normal build produces 512 MiB sparse hybrid BIOS and UEFI images:

| Region | Value |
|---|---|
| ESP | 64 MiB FAT32 at LBA 2048, type `0xEF`, `EFI/BOOT/BOOTX64.EFI` + `kernel.bin` |
| Data | 384 MiB FFS2 at LBA 135168, type `0x99`, label `FERRUM`, 98,304 x 4 KiB blocks |
| Builder | `tools/mkdisk.py` embeds `build/ffs2.img`; `tools/mkffs2.py` builds it with `/bin/js`, `/fonts/*`, `/etc/fonts/fonts.conf` and the auth seed (`/bin/{su,passwd}`, `/etc/{passwd,group,shadow,hostname,pam.d/*}`) |

`make ffs2-inspect` prints the superblock, root listing and strict fsck; `make hostfs` builds the editor;
`make fs` checks the fixture.  `make verify` checks 21 conditions per hybrid image, including MBR signature,
ESP placement and bootability, FFS2 partition extent and magic at LBA 135168, stage2 header/load address,
kernel extent and non-overlap, FAT32 boot sector, and ESP `/EFI`, `BOOTX64.EFI` and `kernel.bin`.

A 300 MiB file fits the default 384 MiB partition, but `make test-largefile` uses a 1 GiB sparse disk with a
768 MiB FFS2 partition so snapshot COW and reclamation have headroom.  It streams 314,572,800 bytes through
Linux-ABI `write(2)` in 8 MiB chunks, `fsync`s, reopens and verifies every byte; the host runs `fsck.ffs2
--check`, `ffs2-read stat/cat` and SHA-256 checks; a reboot creates a snapshot, overwrites the first 4 KiB
with `lseek`+`write`, and checks live and snapshot bytes; a final boot deletes both and verifies free blocks
return to the initial count.  Each 8 MiB write is one FFS2 commit (38 writes), not millions of small
transactions.

**Evidence:** `Makefile` (`DISK_MB`, `FS_MB`, `ESP_MB`), `tools/mkffs2.py`, `tools/mkdisk.py`,
`tools/verify_image.sh`, `tests/fs/largefile.c`, `tests/fs/largefile_test.py`.

## 14. Limits and status

| Limit | Value |
|---|---|
| VFS nodes / name buffer / cached name | 1024 initial → 262,144 ceiling / 256 / 255 bytes |
| VFS `PATH_MAX` / symlink work buffer / expansions | 512 / 1024 bytes / 40 |
| Mount table / point / source | 64 entries / 96 / 24 bytes |
| `MountInfo` | 112 bytes (point 64, source 24) |
| Block devices / volumes / sector size | 8 / 32 / 512 or 4096 |
| ATA DMA/PIO | 512-byte; LBA28 plus LBA48 when advertised; 64 KiB per DMA command |
| memfs per-file cap | 64 MiB |
| FAT32 clusters / VFS whole-file fallback / size field | 65,525 min / 256 MiB / `u32` |
| FAT12/FAT16 clusters | `<= 4,084` / `< 65,525`; read-only |
| exFAT clusters / cluster size / name / dir entries | `<= 0xFFFF_FFF5` / `<= 32 MiB` / 255 UTF-16 units / 16,384 |
| exFAT metadata caps | 16 MiB allocation bitmap / 128 KiB up-case table |
| FFS2 block / minimum / group | 4096 / 2048 blocks / 32,768 blocks |
| FFS2 inode / inline / extent length | 256 / 80 bytes / `u32` blocks (16 TiB - 4 KiB) |
| FFS2 xattr / snapshot record / snapshot label | 2048 / 320 / 64 bytes |
| FFS2 snapshots | 4096 records |
| FFS2 writable caps | see section 7; 2 GiB checksum/refcount coverage |
| FFS2 metadata reserve | `clamp(total/200, 128, 1024)` blocks |

Status vocabulary is defined at the top.  FFS2 ring/checksum/COW, kernel
reads/writes, links, xattrs/ACLs and snapshots are **Implemented** (snapshots
bounded); FAT32 is **Implemented** and bounded; FAT12/FAT16 are **Implemented**
read-only; exFAT read/write M1 is **Implemented** and bounded (no TexFAT,
journal or POSIX metadata); FFS2 quotas and `fallocate` are **Implemented**
(hard limits enforced; soft-grace timer absent); journal, kernel fsck/repair,
reflink, immutable/append-only policy, casefold, compression and encryption are
**Not implemented**.

## 15. Tests and known gaps

| Target | Coverage |
|---|---|
| `make test-fs` | hostfs/FFS2 edit, links, multi-filesystem + FAT32 (18-check mount syscall probe), AHCI/NVMe scratch mount, FFS2 read-only matrix, negative FAT32 |
| `make test-ffs2` | read-only matrix + read-write/crash + xattr/ACL + snapshots |
| `make test-ffs2-rw` | read-write/crash + snapshots |
| `make test-ffs2-snap` | snapshot lifecycle, remount, host-reader, crash/torn-ring |
| `make test-largefile` | 300 MiB streaming write/read/fsync, snapshot COW, delete/reclaim |
| `make test-ext4` | ext2/3/4 read-only + read-write (e2fsck/debugfs) |
| `make test-exfat` | real mkfs.exfat fixtures: recursive read, UTF-16/case-insensitive lookup, contiguous/fragmented/VDL files, EROFS, read-write create/write/append/truncate/rename/unlink/mkdir/rmdir/directory growth, `fsck.exfat -n` + independent host reader, second-boot persistence, dirty and corrupt-boot controls; BIOS |
| `make test-4kn` | 4Kn NVMe GPT/MBR, FAT32 4K BPB, FFS2 4K blocks, 512-byte FAT rejection, backup GPT |
| `make test-ffs2-quota` | host tree-10 format/persistence/fsck + unwritten/punch (15 checks) and the guest `fsquota`/EDQUOT/`fallocate`/`statvfs`/sparse/`st_blocks`/truncate path plus a 5-case quota-set/remove crash matrix (12 checks, BIOS) |
| `make test-ntfs` | NTFS read-only fixtures (main/frag/small/dirty) + a real 4Kn NVMe mount/read (boot 3) |
| `make test-fat12-16` | read-only FAT12/FAT16 at 512-byte and 4K BPB, 8.3/LFN/nested/200+ entries, arbitrary-offset reads, EROFS (shell + probe), corrupt geometry, hand-crafted FAT-sector straddle, **bare-mount auto-detect of FAT12/16/FAT32/exFAT and of contradictory BPBs**, FAT32 control; BIOS + UEFI |
| `make test-vfs-dynamic` | >1024 simultaneous live nodes (create/resolve/unlink), open-fd coherence across growth, and >8 simultaneous mounts |
| `make ffs2-inspect` / `hostfs` / `fs` | host superblock/listing/fsck and image editor |

The read-only FFS2 script prints seven PASS lines (ATA and partitioned mounts,
inline/multi-block/subdirectory/sparse reads, `ls`/`stat`/`readdir`, `EROFS`, malformed images, AHCI/NVMe,
unchanged boot-disk hash).  The read-write script has 17 PASS assertions (seven operation scenarios, four
crash stages, two guest remounts, torn stage 4 and the read-only flag case).  The snapshot script has 53
named assertions.  The xattr/ACL script has nine PASS assertions plus a multi-marker Linux-ABI probe.  The
mount syscall probe has 18 named checks.

`tests/fs/gpt_test.py`, `tests/fs/fat_rename_test.py` and `tests/fs/rename_test.py` exist and exercise GPT
recovery, FAT rename and VFS rename, but none is wired into a Makefile target.  They are leads, not gates.

Host-only checks, run on this tree:

* `cargo test` in `ffs2/core`: 25 passed (2 library smoke, 12 core, 11 metadata).
* `cargo test` in `ffs2/writer`: 24 passed (4 library, 5 crash-replay, 15 write); the crash-replay
  test now covers 13 operation scenarios (quota create/remove, fallocate and punch included) with
  ~20 old-or-new crash images each.
* `cargo test` in `ffs2/crashdev`: 5 passed.
* `tests/ffs2/test_ffs2.py`: 21 checks, including determinism, independent SipHash agreement and a corruption
  matrix.
* `tests/ffs2/test_write.py`: 19 checks, including ENOSPC, crash replay, torn-superblock detection, ring
  repair and fuzz (250 mutated images, 0 panics).
* `tests/ffs2/test_repair.py`: 23 checks, including dry-run, refusals and preserving a live quota tree.
`tests/ffs2/test_quota.py`: 14 checks, including tree-10 persistence, the lowered-limit fsck rule,
unwritten allocation, sparse/mid-block punch exactness and punch-of-sparse releasing nothing.

`ffs2-mkfs` with the documented 32 MiB arguments was run twice; both images had the same SHA-256, and strict
fsck reported 8/8 slots, four inodes, one extent and `clean`.

Known gaps:

* **No journal and no kernel repair.**  FFS2 crash safety is COW metadata, checksums, refcounts and the
  superblock ring.  FAT32 writes FAT copies sequentially with no journal.
* **No kernel fsck, orphan cleanup or lost+found.**  Host `fsck.ffs2` is the deep checker; `--repair` is
  bounded derived-metadata repair only.
* **FFS2 quotas are per-uid/gid/project hard limits; the Linux `quotactl(2)` entry point is still `ENOSYS`** (the
  native `fsquota` shell command is the live interface), and no soft-limit grace timer is armed.  `security.*`
  xattrs can be stored by root but no LSM consumes them.
* **Snapshots are one-way and conservative.**  No rollback, writable snapshot, parent chains, resumable delete
  or per-block generation reclamation. Pinning retains every reachable block, not just blocks born before the
  snapshot.  The host writer refuses snapshot volumes.
* **`fallocate` is real on FFS2, not on every filesystem.**  `fallocate(fd, 0, ...)` allocates unwritten
  extents and grows the size; `KEEP_SIZE` inside EOF reserves blocks without changing the size; and
  `PUNCH_HOLE|KEEP_SIZE` releases the blocks and leaves a sparse hole.  `KEEP_SIZE` past EOF is
  `EOPNOTSUPP` because an FFS2 inode cannot describe allocated blocks beyond its size.  `ZERO_RANGE` and
  `COLLAPSE_RANGE` remain content operations (zero/shift through the write path), and `INSERT_RANGE`/
  `UNSHARE_RANGE` are `EOPNOTSUPP`.  FAT, exFAT and ext4 mounts return `EOPNOTSUPP` for `fallocate`; there
  is no kernel reflink.
* **One transaction per mutation, unless the caller groups.**  A single `write`/`create`/`unlink` still costs
  one durable generation.  No write-back cache or journal: every written block has a checksum entry and every
  mutation rebuilds the derived checksum/free/refcount/root trees.  A caller that needs a burst (a package
  install, a browser profile flush) can open the grouped transaction (`SYS_FS_TXN` 110, both ABIs, process
  leader only): mutations stay in the in-memory dirty overlay and one final publish path-copies each changed
  tree once.  That is explicit batching, not a write-back cache; there is still no background coalescing and
  no journal.  `tests/linux/fs_txn_probe.c` measures the grouping (24 files: one or two publications, not
  24), and `/proc/ffs2stat` reports the live per-mount `generation`/`sequence` a caller samples before and
  after.
* **FAT32 is not crash-safe.**  Duplicate FATs are written sequentially, FSInfo is a hint, and there is no
  journal.  FAT32 cannot persist mode/uid/gid, xattrs, ACLs, links or separate timestamps; non-ASCII LFN names
  decode as `?`.
* **VFS name/cache limits.**  The node cache starts at 1024 entries and doubles up to 262,144; names
  hold the full 255 bytes FFS2 stores (a 256-byte component or a path over 511 bytes is `ENAMETOOLONG`,
  never truncated), and the mount table has 64 slots including `/` and `/dev` (so 60 are available at
  boot).  Growth is a whole-table copy and never frees the superseded array; there is no shrinking, per-mount
  quota or LRU eviction of cold nodes.  There is no automounter, `/etc/fstab`, UUID/LABEL lookup or
  partition rescan.
* **4Kn has an untested AHCI path here.**  QEMU 8.2 cannot create a 4096-byte-LBA `ide-hd`; only NVMe is
  machine-tested.  USB BOT 4Kn is rejected.
* **ext4 writes are a bounded subset.**  Only unjournaled volumes with `metadata_csum`
  (CRC32C) or no checksum are writable; journal replay/commit, htree maintenance beyond
  linearizing a depth-0 tree, xattrs/ACLs, quotas and physical-media validation remain
  absent.  Crash consistency is ordered writes, not transactions.
* **Host editor boundaries.**  `hostfs` has no `readlink`, snapshot creation, directory removal or
  mode-preserving extraction; `ffs2-read --snapshot` supports only `ls`, `cat` and `stat`.

**Evidence:** `Makefile`, `tests/fs/*.py` (including `ata_dma_test.py`), `tests/ffs2/*`, `ffs2/README.md`, `hostfs/src/main.rs`,
`tools/verify_image.sh`; host test results above were produced by the commands named.
