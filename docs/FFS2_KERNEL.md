# FerrumFS2 kernel mount and COW write path (A32 + M1 + snapshots M2)

Status: **read-only mount, kernel read-write M1 and persistent snapshots M2
implemented and tested**.  The kernel can mount a host-created FFS2 image
read-only or read-write, replace and offset-write file data, truncate, create
files, mkdir, rename files and directories, unlink and rmdir empty directories
through the VFS.  It can also create, list and delete persistent snapshots,
mount a snapshot read-only, and keep every block a snapshot references
allocated while the live COW path continues.  Every mutation and snapshot
operation is one COW transaction with data/metadata/superblock barriers;
power-cut tests produce only the old or the new committed generation.

The normal FerrumOS build now places FFS2 in the boot disk's type-0x99
partition and auto-mounts it at `/disk`; see
[FFS2_DEFAULT.md](FFS2_DEFAULT.md).  VFS file sizes and offsets are `u64`, so
FFS2 files are limited by free space and the bounded writer metadata caps, not
by a 256 MiB format ceiling.  `make test-largefile` writes, fsyncs, re-reads
and host-verifies a 300 MiB file, exercises snapshot COW and reclamation.

Extended attributes are now stored end to end: tree 4 value records carry a
versioned FFX1 header and an inner CRC32C, the VFS has get/set/list/remove
entry points, and Linux xattr syscalls 188..199 are wired.  The Linux
`system.posix_acl_access`/`default` payloads are validated, access ACLs update
the inode mode class, default ACLs are inherited on create/mkdir, a chmod
updates an attached access ACL in the same COW transaction, and the VFS
enforces access ACLs (named users/groups/mask/other and directory search) with
a lock-safe per-node cache.  Linux `xattrat` 463..466 is wired.  Quotas and
LSM labels remain absent; see "ACLs and xattrs" below.

Still absent: rollback/writable snapshots, host snapshot creation and host
write-back of snapshot volumes, quota enforcement, fallocate block
preallocation, kernel fsck repair and orphan cleanup.  The host
`fsck.ffs2 --repair` is a bounded derived-metadata repair, not a kernel repair
and not a general fsck (see `ffs2/README.md`).  A bounded VFS page cache
and lazy mounted-file mmap are present; the ELF loader is still eager.  The VFS
`mmap` path still has a separate 256 MiB per-map limit.  A write mount
refuses a volume it cannot validate; it never downgrades silently to
read-only.  DAC mode/uid/gid are
stored in the existing A28 inode fields and `chmod`/`chown` commit them as part
of the next COW transaction; see `docs/CREDENTIALS.md`.

## What is in the kernel

| Layer | Location | Notes |
|-------|----------|-------|
| Format core | `ffs2/core/src/*.rs` | Shared with host tools; `#![no_std]`, no allocation, no third-party crates |
| Kernel wrapper | `kernel/ffs2_core/` | Thin crate that `#[path]`-includes the core modules; host-only `host`/`mem` modules are excluded |
| Read/VFS glue | `kernel/src/ffs2.rs` | 4 KiB block adapter, mount validation, stat/lookup/readdir/extent+inline reads, mutation entry points |
| COW write engine | `kernel/src/ffs2_rw/` | Free-space map, path-copy B-trees, writable state load, operations, commit, strict ring |
| Snapshot transactions | `kernel/src/ffs2_rw/snapshot.rs`, `ffs2/core/src/snapshot.rs` | O(1) record capture, mark-and-sweep delete, transitive pin walk |
| Mount table | `kernel/src/mount.rs` | `FsKind::FerrumFs2`, `FsImpl::Ffs2`, per-mount rw flag, snapshot label, `write_file`/`write_file_at`/`truncate_file`/`create_entry`/`remove_entry`/`rename` |
| Shell | `kernel/src/shell.rs` | `mount ... -t ffs2`, `mount ffs2 ata1s@snap /mnt ro`, `ffs2write`, `ffs2trunc`, `ffs2stat`, `ffs2snap create\|list\|delete`, `ffs2crash` test hook |
| Tests | `tests/fs/ffs2_mount_test.py`, `tests/fs/ffs2_rw_test.py`, `tests/fs/ffs2_xattr_test.py`, `tests/fs/ffs2_snapshot_test.py`, `tests/fs/largefile_test.py` | A32 read-only matrix; M1 write + host cross-check + power-cut matrix; xattr/POSIX-ACL Linux-ABI probe, value corruption, truncation and xattr-commit crash matrix; M2 lifecycle, remount, host-reader and crash/torn-ring matrix; >256 MiB streaming + snapshot COW |

The wrapper is a path dependency in `kernel/Cargo.toml`:

```toml
ffs2_core = { path = "ffs2_core", package = "ferrum-ffs2-core" }
```

It is not a crates.io dependency and does not duplicate the format source.  The
Makefile tracks `ffs2/core/src/*.rs`, `kernel/ffs2_core` and
`kernel/src/ffs2_rw/*.rs` as kernel inputs.

## Block adapter

`Ffs2Dev` implements `ffs2_core::BlockDevice` over one A14 `VolumeDevice`:

* `block_count = volume_sectors / 8`; one 4 KiB block is exactly eight
  512-byte sectors at the volume start.
* `read_block` issues one eight-sector transfer and maps the A14 error to
  `IoError` with the Linux-style code (`EIO`, `ERANGE`, `EROFS`, `ENODEV`,
  `EOPNOTSUPP`).
* `write_block` is allowed only when the volume was pinned writable; an `ro`
  mount pins it read-only, so every write returns `EROFS`.
* `flush` forwards to the ATA/AHCI/NVMe flush path and is the durability
  barrier used by the commit ordering below.

Source names are the A14 names: `ata0m`, `ata0s`, `ata1m`, `ata1s`, `ahciN`,
`nvme0`, plus the optional `:partition` suffix.  `ata1s:1` resolves the MBR
partition first, then the adapter addresses FFS2 block 0 at that volume LBA.

Non-4K volumes are refused: the volume must contain a whole number of 8-sector
blocks (`EINVAL`), and the superblock itself must declare `block_size = 4096`.

## Read-only mount validation

`Fs2::mount(dev, false)` opens the volume through `ffs2_core::volume::Volume`,
then walks all six required trees once before publishing a mount entry
(A32 behaviour unchanged):

1. **Superblock ring** — all four primary and four backup slots are read.
   Selection is the highest valid `sequence`; equal sequences must agree on
   UUID, geometry, generation and root.
2. **Root tree and required tree roots** — owner, generation, level, block
   range, required tree presence; tree 8 (snapshots) is accepted as an optional
   live tree, every other unknown tree id is refused.
3. **Inode tree** — seeded CRC, `Inode::validate_local` (type, nlink,
   inline-size/tail rules).
4. **Extent tree** — 24-byte values, physical range below
   `total_blocks - 256`, no logical overflow.
5. **Directory tree** — core key validation (non-empty UTF-8 name, no NUL or
   slash, not `.`/`..`), 16-byte values, non-zero target inode.
6. **Free tree** — inside the data area, correct allocation group, no group
   crossing, no overlap.
7. **Checksum tree** — covered blocks inside the data area; reads require a
   stored CRC and compare `crc32c_seeded(seed, block)`.
8. **Refcount tree** — ranges decode and stay inside the data area.

The core B-tree walkers validate node magic, CRCs, item packing, value sizes,
key ordering and cycle freedom at every level.  This is a structural validator,
not fsck; the deep cross-checks listed below are only performed for a writable
mount.

## Writable mount validation

`Fs2::mount(dev, true)` first applies the strict superblock policy from
`ffs2/writer/src/ring.rs`:

* all four primary and all four backup slots must decode, be byte-identical
  per pair, agree on volume identity, be clean, and not carry the error or
  read-only flag;
* unknown read-only feature bits are refused; the selected generation must not
  be below `oldest_live_gen`;
* there is no silent fallback to an older slot.  A torn ring needs the host
  `fsck.ffs2 --recover` and `ffs2-write --repair-ring`.

It then loads the item maps with explicit caps (`MAX_INODES`,
`MAX_EXTENTS`, `MAX_DIRENTS`, `MAX_FREE_RANGES`, `MAX_REFCOUNT_BLOCKS`,
`MAX_CHECKSUM_BLOCKS`, `MAX_TREE_NODES` in `kernel/src/ffs2_rw/mod.rs`) and
performs the same deep checks the host `fsck` uses:

* every tree node is parsed (CRC, owner, generation, level, range), cycles and
  duplicate node blocks across trees are refused;
* extents reference existing regular-file inodes, do not overlap per inode, do
  not exceed the inode size, and `inode.blocks` equals the extent total;
* every directory target exists and its stored type matches the inode;
* the **refcount tree is authoritative**: tree blocks + extent references are
  rebuilt as `block -> count` and must equal the refcount tree exactly.  Blocks
  reached only through a snapshot graph are added with count 1, so pinned
  blocks remain accounted without pretending a snapshot is a live reference;
* the checksum tree covers exactly the written data blocks (unwritten extents
  excepted);
* `LOW_RESERVED_BLOCKS + BACKUP_RESERVE_BLOCKS + allocated + free` equals the
  volume size, so the free map cannot overlap allocated metadata or data.

A failure returns `EIO`/`EROFS`/`EOPNOTSUPP` and publishes no mount entry.  The
writable path never "repairs" on mount.

## Operations and data COW

`kernel/src/ffs2_rw/ops.rs` is a `no_std` port of the tested host operations:

* `create(parent, name, mode)`, `mkdir(parent, name)`, `remove(parent, name)`
  (unlink a file, rmdir an empty directory; non-empty returns `ENOTEMPTY`);
* `symlink(parent, name, target, mode, uid, gid)` using the format's `S_IFLNK`
  inode and `DT_LNK` directory entry.  Targets up to 80 bytes use the inline
  area; longer targets (up to the VFS `PATH_MAX` of 512 bytes) are written as
  extents in the same COW transaction.  `link(parent, name, ino)` adds a hard
  link and increments the A28 `nlink`; `fsck.ffs2 --check` cross-checks the
  count against the directory entries, and snapshots retain both link kinds.
* `rename(src_parent, src_name, dst_parent, dst_name)` with POSIX type checks,
  same-inode no-op, empty-directory replacement, parent link counts and
  `parent_ino` updates;
* `write(ino, offset, data)` at any byte offset, including offset 0 and
  mid-extent writes; bytes outside the range are preserved;
* `truncate(ino, size)` both directions, including inline -> extent and
  extent -> inline transitions;
* `replace(ino, data)` is the VFS `write_file` contract (truncate + write in
  one transaction).

Data writes are copy-on-write even when the refcount is one.  The old mapping
is read for partial edge blocks (both the first and last block and a short
aligned write inside one block), cleared, and its blocks are only queued for
freeing.  A new contiguous run is preferred; if the free map has no run the
writer falls back to one-block extents, never a fabricated non-contiguous
extent.  Each 4 KiB data block gets a CRC32C and a packed checksum entry.
Untouched extents remain structurally unchanged.  Inode size, blocks,
mtime/ctime (CMOS RTC) and nlink are updated as required.

Data allocation leaves the host-defined metadata reserve
(`clamp(total/200, 128, 1024)`) free; metadata COW may consume it.  If a
commit cannot reserve its metadata blocks it aborts before the superblock and
the previous generation remains authoritative.

## Commit ordering and COW metadata

`kernel/src/ffs2_rw/commit.rs` follows `ffs2/WRITE.md`:

```text
write data blocks (during the operation)
flush                                  <- data barrier
write new metadata nodes (bottom-up)   <- inode/extent/directory path copies;
                                          checksum/free/refcount/root rebuilt
flush                                  <- metadata barrier
write next primary + backup superblock slot
flush                                  <- commit barrier
discard freed blocks (hint, non-fatal)
```

* The inode, extent and directory trees are path-copied.  Every changed node on
  the path is reallocated; untouched subtrees are reused; replaced nodes go to
  `pending_free`.
* The checksum tree is path-copied as well.  The writable mount captures its
  canonical item list; a commit diffs the list against the live checksums and
  rewrites only the leaves whose packed 16-block window changed.  A dirty set
  that is too large or too scattered falls back to the full canonical rebuild.
* The free, refcount and root trees are rebuilt from their item maps every
  commit.  The refcount item list comes from a coalesced run index maintained
  by `refs_inc`/`refs_dec` (O(runs), not O(allocated blocks)); the free list is
  a two-way merge of the live and pending-free maps.  The free/refcount node
  reservation is iterated to a fixed point, with each item list cached by a
  mutation revision, and `TreeShape`/`required_nodes` compute the exact node
  count before a block is reserved, so reservations and written nodes match.
* A block freed by the transaction is written into the new free tree but stays
  in `pending_free` until the commit barrier returns.  It is never allocated by
  the same transaction, so a block reachable from the old generation cannot be
  overwritten before the new superblock lands.
* Each commit increments `generation` and `sequence`, sets
  `oldest_live_gen = generation`, rewrites the whole root tree with the new
  root/generation pair, and publishes `sequence % 4` plus its backup slot.  The
  previous generation's slots remain valid throughout.
* Kernel memory is bounded: item caps are checked while loading, and every
  on-disk key/value/offset/CRC is validated by the shared core before use.

The three `flush` calls are the *only* durability barriers.  The block layer
and every driver (ATA PIO, AHCI, NVMe, virtio-blk) submit a transfer without a
device cache flush; `flush()` is a separate primitive that ATA maps to
`FLUSH CACHE (EXT)`, AHCI to `FLUSH CACHE (EXT)`, NVMe to `FLUSH` and
virtio-blk to `VIRTIO_BLK_T_FLUSH`.  Before this split, ATA flushed after every
4 KiB transfer and NVMe issued a `FLUSH` per sector, so one commit paid a cache
round trip per block on top of the three that matter.  AHCI's block-layer
`flush()` used to return `Ok(())` without issuing anything, which made the
metadata barrier a no-op; it now issues the real command.

A commit no longer prints a serial line.  At 115200 baud one
`ffs2: commit gen=...` line costs ~7 ms, i.e. a large fraction of the latency
it reports, and the write path commits once per mutation.  Per-commit
telemetry is kept in bounded counters (`COMMIT_COUNT`, `COMMIT_TOTAL_MS`,
`COMMIT_MAX_MS`, `SLOW_COMMIT_COUNT` in `ffs2_rw/commit.rs`) and only a commit
that exceeds `SLOW_COMMIT_MS` (250 ms) prints:

```text
ffs2: slow commit gen=10 seq=9 +meta=6 -freed=7 free=16108 ms=412
```

(`+meta` is newly allocated metadata blocks, `-freed` is the size of the
deferred-free set realized by this commit, `ms` is TSC-measured using the PIT
calibration — under QEMU TCG that calibration is only indicative; use the
guest `rdtsc` harness in `tests/fs/ffs2_perf_test.py` for A/B numbers.)

`ffs2stat <mount>` appends the same per-boot telemetry
(`commits`, `total_ms`, `max_ms`, `slow`, `last_meta`, `last_freed`) to its
existing `gen/seq/total/free/dirty/pending` line.  The large-image benchmark
reads the last commit's `+meta`/`-freed` shape from there, so it can assert the
derived-tree cost without a serial line per commit.

The VFS calls one transaction per mutation.  A failed operation before commit
is discarded by reloading the published state; an I/O failure during commit
marks the mount write-failed and refuses further writes until remount.

### Derived-tree cost for many small writes

A desktop workload (a Firefox profile) performs hundreds of small writes and
each `write(2)` is one COW transaction.  On a 1.5 GiB volume with ~99k
allocated data blocks the checksum tree holds ~6.2k packed windows (~130
nodes), so the first implementation rewrote the whole checksum, free, refcount
and root trees on every commit: ~145 metadata blocks (~580 KiB) per 4 KiB
write, with commits of 250-1000 ms under TCG.  The commit path now:

* captures the published canonical checksum item list at mount;
* records every checksummed data block in `dirty_checksums` when it is written
  or freed;
* clusters the dirty blocks, snaps each cluster to safe published window
  boundaries (binary search), repacks only those windows, and path-copies the
  changed leaves with the existing `apply_changes`;
* derives refcount items from `RefcountRuns`, a coalesced
  `(start, len, count)` index updated in O(log runs) by
  `refs_inc`/`refs_dec` instead of walking the per-block map;
* caches each free/refcount item list by mutation revision so the fixed point
  walks a map once per change (the old loop walked `refs` and copied the
  merged free map two or three times per iteration plus a post-loop pass);
* counts nodes with a count-only `required_nodes` and encodes `build_tree`
  leaves directly from the item list, with no per-leaf `Vec<Item>` clones.

The dirty checksum set falls back to the full canonical rebuild when it has
more than 512 blocks, more than 32 clusters or a cluster span over 32768
blocks (for example a whole-file delete); the free, refcount and root trees
are still rebuilt from their maps, which is 1-2 nodes each.  The on-disk
format, superblock publication order, `pending_free` deferral and snapshot
pinning are unchanged.

`tests/ffs2/ref_runs_test.rs` is a host property test (300k random
increment/decrement operations checked against a per-block model, including
canonical coalescing and splits) and runs from `tests/ffs2/run.sh`.
`tests/fs/ffs2_commit_perf_test.py` / `make test-ffs2-perf` is the focused
large-image benchmark.  On the 1536 MiB / 98,304-data-block fixture (4 KiB
writes, one commit each, interleaved TCG runs) the baseline wrote 145 metadata
blocks and took 130-198 ms per commit while the new path writes 8-9 blocks and
takes 4.8-5.6 ms per commit (26-41x); the whole 64-commit run fell from
9,665 ms to 310 ms, and host wall time per guest write fell 9-12x.  The
benchmark's default `--max-meta 32` bound fails on the baseline kernel and
passes here.  See [PERFORMANCE.md](PERFORMANCE.md#follow-up-ffs2-derived-tree-commit-on-a-15-gib-volume-measured-2026-11-24)
for the full table and method.

## Extended attributes and POSIX ACLs

Tree 4 is optional; its key is `(ino u64, namespace u8, name_len u16, name)`
and an empty volume has no tree-4 root.  Each value is an `FFX1` record:
magic `0x31584646`, `version=1`, zero flags, `value_len <= 2048`, a seeded
CRC32C of the value bytes, then the bytes.  The B-tree node CRC and the inner
value CRC are both checked on read; `fsck.ffs2` also checks the key namespace
and that the inode exists.

* **Write/COW.** The first xattr builds tree 4 from the in-memory item set; a
  later change path-copies it; removing the last xattr frees its nodes and
  removes the root entry in the same commit as the inode/dir changes.  The
  xattr tree blocks enter the same refcount/checksum/free-tree accounting as
  every other metadata tree and are pinned by snapshots.
* **VFS/Linux ABI.** `kernel/src/vfs.rs` exposes get/list/set/remove; the Linux
  dispatch wires 188..199 (`setxattr`, `lsetxattr`, `fsetxattr`, `getxattr`,
  `lgetxattr`, `fgetxattr`, `listxattr`, `llistxattr`, `flistxattr`,
  `removexattr`, `lremovexattr`, `fremovexattr`).  `XATTR_CREATE` and
  `XATTR_REPLACE` are enforced; a missing name is `ENODATA`; values over 2048
  bytes are `ERANGE`.  `trusted.*` and `security.*` are root-only; non-ACL
  `system.*` writes are root-only; `user.*` writes require owner or root.
* **ACLs.** `system.posix_acl_access` and `system.posix_acl_default` use the
  Linux v2 encoding.  Setting an access ACL updates the inode's mode class;
  `chmod` rewrites the access ACL's user/mask/other entries in the same COW
  transaction; setting a default ACL requires a directory.  `create`/`mkdir`
  read the parent default ACL, clamp the requested mode, store the child's
  access ACL and (for a directory) copy the default ACL.  The VFS evaluates
  `system.posix_acl_access` for open/read/write/execute and directory search
  through a per-`Node` cache; named users, named groups, the mask and other
  are consulted, and mode bits are used only when no ACL exists.  The cache is
  invalidated on chmod/chown/xattr changes across hard-link aliases; a corrupt
  ACL denies rather than falling back.  Linux `xattrat` syscalls 463..466
  (`setxattrat`/`getxattrat`/`listxattrat`/`removexattrat`) support dirfd,
  `AT_SYMLINK_NOFOLLOW` and `AT_EMPTY_PATH` with the 16-byte `xattr_args`.

## Persistent snapshots (M2)

Snapshot records live in tree 8 (`ffs2/SNAPSHOTS.md`, 320-byte seeded-CRC
record keyed by `snapshot_id u64`).  The kernel implements the smallest
persistent slice:

* `ffs2snap create <mount> <name>` captures the live root descriptors, the free/
  checksum/refcount/inode/extent/directory roots, the current snapshot-tree root
  and the root tree in one record.  IDs are deterministic (`max id + 1`),
  labels must be unique UTF-8 (<= 64 bytes, no `/` or `@`), and creation is O(1)
  apart from the pin walk.
* `ffs2snap list <mount>` prints `id generation state root_ino label`.
* `ffs2snap delete <mount> <name>` removes the record and mark-and-sweeps blocks
  that only the deleted snapshot graph retained, in the same transaction.  A
  snapshot that is still mounted is refused with `EBUSY`.
* `mount ffs2 ata1s@name /mnt/snap ro` opens the captured trees read-only.
  Mutation through that mount returns `EROFS`; a snapshot mount may be detached
  even when it contains files (ordinary mounts still require an empty tree).

### Pinning without a per-block generation table

A snapshot does not increment per-block refcounts.  At writable mount the
kernel enumerates the live snapshot records and walks every captured tree
transitively, including snapshot records embedded in an older snapshot's
captured snapshot tree, collecting:

* every metadata node block of the captured trees (owner 0 or the record id),
* every physical data block of every captured extent tree (written and
  unwritten),
* the written subset that must retain a live checksum entry.

`Writer::pinned` is derived from that walk.  `free_meta` and `free_data_block`
leave a pinned block allocated at refcount 1, so live COW cannot reuse old file
or directory data.  The writable-mount cross-check requires
`refcount tree == live tree blocks + live extents + pinned blocks` (a block that
is both live and pinned has one allocation reference) and
`checksum tree == live written data + pinned written data`.  This is a
conservative generation pin: blocks allocated after the snapshot that are later
freed normally are not pinned.

Deleting the last snapshot removes the snapshot tree and its root-tree entry
and frees the old tree nodes in the same commit.  Deleting an earlier snapshot
while another remains keeps anything the remaining graph transitively names;
the freed-block set is published atomically with the record removal.

`tests/fs/ffs2_snapshot_test.py` proves create -> mutate -> mount -> old bytes,
two-generation persistence across remount, delete ordering, host `fsck` and
`ffs2-read --snapshot NAME cat` cross-checks, EROFS, and crash stages 3/4/5 for
create, delete and a live write with a snapshot.  The host writer intentionally
refuses a snapshot volume (`EOPNOTSUPP`) instead of dropping tree 8; it accepts
the image again after the last snapshot is deleted.

## Crash consistency test

`tests/fs/ffs2_rw_test.py` injects a real 64 MiB host image and drives the
guest.  Each write scenario is copied out and checked independently with
`fsck.ffs2 --check`, `ffs2-read cat` (exact bytes) and a further
`ffs2-write` commit (host writer accepts the kernel-produced image).

`ffs2crash <stage>` is a test-only hook that prints
`FFS2CRASH hit stage=N gen=G seq=S` and spins on the TSC so the harness can
kill QEMU deterministically.  Stages:

| Stage | Point | Expected state |
|---|---|---|
| 1 | before the data barrier | old |
| 2 | after the data barrier, before metadata | old |
| 3 | after the metadata barrier, before the superblock | old |
| 4 | after the primary superblock write, before its backup | torn pair: strict fsck refuses, `--recover` selects the new generation |
| 5 | after the final commit barrier | new |

Every crash image must be strict-clean unless it is the deliberately torn
stage-4 pair; that pair must pass `fsck --recover`, and
`ffs2-write --repair-ring` must restore strict 8/8 cleanliness without changing
the selected state.  The test also remounts one old and one new crash image in
the guest.

## Using it

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
make
cargo build --release --manifest-path ffs2/Cargo.toml
ffs2/bin/mkfs.ffs2 --size-mb 64 --label FFS2KERN --out /tmp/ffs2.img
printf 'create /hello.txt\nwritefile /hello.txt 0 /etc/hostname\n' \
    | ffs2/bin/ffs2-write --image /tmp/ffs2.img
```

Attach it as a scratch ATA disk and mount it read-write:

```sh
qemu-system-x86_64 -M pc -m 1024 \
    -drive file=build/ferrum-bios.img,format=raw,if=ide,index=0 \
    -drive file=/tmp/ffs2.img,format=raw,if=ide,index=3 \
    -nic none -nographic
# guest:
mount ffs2 ata1s /mnt/ffs2
ffs2stat /mnt/ffs2
write /mnt/ffs2/hello.txt new contents
ffs2write /mnt/ffs2/hello.txt 4 -at-offset
ffs2trunc /mnt/ffs2/hello.txt 10
mkdir /mnt/ffs2/dir
rm /mnt/ffs2/dir
ffs2snap create /mnt/ffs2 before-edit
write /mnt/ffs2/hello.txt changed after the snapshot
mount ffs2 ata1s@before-edit /mnt/snap ro
cat /mnt/snap/hello.txt          # old contents
umount /mnt/snap
ffs2snap list /mnt/ffs2
ffs2snap delete /mnt/ffs2 before-edit
```

Use `mount ffs2 ata1s /mnt/ffs2 ro` for a read-only mount; every mutation then
returns `EROFS`.  `mount ... -t ffs2` is the A14 option form.  A snapshot mount
requires the `@name` suffix and `ro`; `ffs2snap delete` refuses a snapshot that
is still mounted.

## Tests

```sh
make test-ffs2       # read-only matrix + kernel read-write/crash + snapshots
make test-ffs2-rw    # write/crash test + snapshots
make test-ffs2-snap  # persistent snapshot M2 test only
make test-fs         # full filesystem regression (includes the read-only test)
```

`tests/fs/ffs2_mount_test.py` covers the A32 read-only matrix:

* inline `hello.txt`, one-block `data.bin`, 5.8 KiB multi-block `multi.bin`,
  a subdirectory with an inline file, and a 96 KiB sparse file whose written
  head/tail survive an unwritten middle;
* `ls`, `stat`, `cat`, readdir and distinct VFS node keys on two mounts;
* `touch`/`mkdir`/`rm`/`write` return `EROFS`;
* bad CRC in every slot, bad magic, bad version, unsupported incompatible
  feature, a cyclic extent B-tree, an out-of-range extent and a non-4K volume
  are all refused with no mount entry;
* the same image mounted from an MBR partition (`ata1s:1`) and from a GPT
  partition;
* AHCI (`ahci1`) and NVMe (`nvme0`) mounts;
* the boot disk sha256 is unchanged.

`tests/fs/ffs2_fragmented_test.py` covers the multi-level derived trees that a
mostly-contiguous benchmark image does not: 400 × 64 KiB files with every
other one unlinked leave 202 interleaved free ranges, so the kernel free and
refcount B-trees grow an internal level.  The guest mounts read-write, writes,
creates/deletes a snapshot and writes again; the host then checks
`fsck.ffs2 --check`, exact retained-file bytes, absence of a deleted file, and
that `ffs2-write` still accepts the image.

`tests/fs/ffs2_rw_test.py` covers offset-0 replace, mid-extent offset writes,
truncate grow/shrink/shrink-to-inline, create, mkdir, file and directory
rename (including across parents), unlink, rmdir (including `ENOTEMPTY`),
remount, read-only immutability, a `FLAG_READ_ONLY` image whose
rw mount must return `EROFS` while an explicit ro mount reads, the five crash
stages, strict fsck after each image, exact host read-back, and host
`ffs2-write` acceptance.

`tests/fs/ffs2_snapshot_test.py` covers create -> live overwrite/truncate/unlink
-> read-only snapshot mount -> exact old bytes, EROFS mutation, delete-while-
mounted EBUSY, two-snapshot persistence across remount, delete ordering,
host `fsck`/`ffs2-read --snapshot` cross-checks, host-writer refusal and
post-delete acceptance, and crash stages 3/5 for create/delete/live-write plus
a torn stage-4 pair recovered with `fsck --recover`.  It prints 53 PASS checks.

Evidence (2026-11-22, TCG, no KVM):

* `make test`: 12/12 BIOS and 12/12 UEFI.
* `make test-ffs2`: read-only matrix 7/7 PASS; read-write/crash 16/16 PASS;
  snapshot M2 53/53 PASS.
* `make test-ffs2-snap`: 53 PASS, 0 FAIL (snapshot lifecycle, remount,
  host-reader exact bytes, crash/torn-ring matrix).
* Snapshot crash matrix: create stage 3 -> old generation, no record; create
  stage 5 -> one record and old captured bytes; delete stage 3 -> record and
  pins intact; delete stage 5 -> record and sweep published; live write stage 5
  with a snapshot -> new live bytes and old snapshot bytes; torn stage 4 ->
  strict fsck refuses, `--recover` selects the new generation with the record
  intact.  All non-torn images pass strict 8/8 fsck.
* Crash matrix: stages 1, 2 and 3 old generation (gen 11), stage 5 new
  generation (gen 12), stage 4 torn pair refused strictly, `--recover`
  selected the new generation, `--repair-ring` restored strict 8/8.
* Write scenarios advanced generations 11 -> 12 -> 13/14 -> 21 (file and
  directory rename commits included) with clean
  host fsck, exact `ffs2-read cat`, and a further host `ffs2-write` commit
  after every scenario. A first commit logged
  `gen=12 seq=11 slot=3 +meta=5 -freed=5 free=16108 ms=132` (132–174 ms
  across TCG runs).
* Host writer suite: `cargo test` 22/22 and `tests/ffs2/test_write.py`
  18/18 checks, including the new short-aligned partial-block regression.
  The wider host suite is core 25/25, crashdev 5/5, read-only Python 21/21.
* Write-path performance (`tests/fs/ffs2_perf_test.py`, TCG, fresh 96 MiB
  fixture, idle host): removing the per-write cache flush and the per-commit
  serial line took a 1-byte write (one metadata commit) from 65.5 ms to
  17.7 ms (4.9x), a 2048-byte write from 51.5 ms to 16.4 ms (3.2x), a 64 KiB
  single-transaction write from 74.3 ms to 42.4 ms (1.9x), and a native 64 KiB
  write (still 32 chunk commits) from 1887 ms to 427 ms (4.5x).  See
  `docs/PERFORMANCE.md` for the commands and the loaded-host numbers.
* Kernel bounds: `__kernel_start = 0x01000000`, `__kernel_end = 0x011b2000`,
  `__stack_top = 0x01232000` (2.20 MiB above the base, far below the 64 MiB
  image+stack bound; `kernel.bin` 1,619,408 bytes).

Rebase integration (onto main `3a2aa6a0`, which adds A18 SMP, A21/A30/A31,
A38 USB storage, GPT and RTC/NTP):

* FFS2 file and directory rename is wired through the merged `mount::rename`
  / `vfs::rename_result` path; the rw test moves files within and across
  directories and a directory across parents.
* The A38 USB storage test now requests `ro` explicitly for its read-only
  FFS2-over-USB check; `make test-usb-storage` passes all eight checks.
* Gates: `make test` 12/12 BIOS + 12/12 UEFI; `make test-fs`; `make test-linux`;
  `make test-threads`; `make test-usb-storage`; `make test-usb`;
  `make test-browser`; `make test-nativejs`; `make test-dom`; SMP BIOS
  `-smp 1`, `-smp 2`, `-smp 4` and UEFI `-smp 4` all pass (4/4 CPUs online,
  4/4 timer stats, 3 APs executed stress workers in the 4-CPU runs).
* Manual `-smp 4` smoke: rw FFS2 mount, whole-file write, mkdir and rename
  committed generations 10-12; host `fsck.ffs2 --check` clean and the file
  read back exactly.  The automated rw suite still runs on one CPU; FFS2
  commits are serialized by the global mount lock.

## Honest gaps

* **Snapshots (M2 slice):** create/list/delete, generation-pinned blocks and a
  read-only snapshot mount are implemented and crash-tested.  Rollback,
  writable snapshots, reflink/clone, parent chains (`parent` is always 0), the
  resumable `DELETING` state and live `oldest_live_gen` reclamation are not.
  Deletion is one mark-and-sweep transaction; a mounted snapshot cannot be
  deleted.  Pinning is conservative: it retains every block reachable from a
  captured tree, not a per-block born-generation filter.  The host writer
  refuses snapshot volumes, and the host tools can read but not create them.
* **ACLs/xattrs:** tree 4 is implemented (`FFX1` value records, inner CRC32C,
  `XATTR_VALUE_MAX=2048`, namespaces `user`/`trusted`/`system`/`security`) and
  is committed through the same COW path as inodes/directories.  The VFS
  exposes get/list/set/remove and Linux syscalls 188..199, including the
  `l*`/`f*` forms and `XATTR_CREATE`/`XATTR_REPLACE`.  `system.posix_acl_access`
  and `system.posix_acl_default` use the Linux v2 encoding; access ACLs update
  the mode class, chmod rewrites the access ACL in the same transaction, and
  create/mkdir apply a parent default ACL (requested mode clamps the ACL, and a
  new directory also inherits the default ACL).  `system.posix_acl_access` is
  enforced by the VFS permission path (open/read/write/execute and directory
  search): a per-`Node` ACL cache is loaded lazily under the mount lock, then
  `PosixAcl::permits` evaluates named-user/named-group/mask/other; mode bits
  remain the fallback when no ACL exists.  The cache is invalidated by
  chmod/chown and xattr changes for every hard-link alias, and a corrupt ACL
  fails closed rather than silently granting mode-class access.  `chmod`
  assigns the owner/mask/other classes (Linux `posix_acl_chmod`), so 0600 then
  0644 revokes and restores a named-user mask grant.  `trusted`/`security` are
  root-only and non-ACL `system` names are root-only for writes.  Quotas and
  LSM labels are not enforced.  Classic DAC permissions are:
  inode `mode`/`uid`/`gid` are stored by the A28 inode codec, returned by
  `stat`, checked by the VFS and updated by `chmod`/`chown` through the COW
  writer.  The 16-group supplementary list and setuid transition rules are
  kernel credential state, not part of the FFS2 format.
* **No fallocate block preallocation, direct I/O or filesystem-specific
  readahead.**  A bounded VFS page cache and lazy mounted-file mmap exist. Hard links and symlinks are implemented and exercised by
  `make test-fs` (`tests/fs/links_test.py`), including an extent-backed
  120-byte target.  Rename is implemented for FFS2; the shared VFS rename path
  removes a non-directory destination before calling the filesystem, so
  replacement is not atomic across that edge.
* **No kernel fsck/repair.** The host `fsck.ffs2 --check` remains the deep
  checker.  `fsck.ffs2 --repair` is a bounded host-only derived-metadata
  repair (superblock pairs, free/refcount trees, redundant checksums, orphan
  extents, derived inode/directory fields) on an atomic temporary copy; it
  refuses unique data/metadata corruption, snapshots, xattrs and tree
  reallocation.  `ffs2-write --repair-ring` and `repair-refcounts` remain the
  writer-side transactions.
* **Commit cost.** The checksum tree is path-copied; the free, refcount and
  root trees are still rebuilt from their maps each commit (1-2 nodes on the
  1.5 GiB / 99k-block volume).  A very large or scattered dirty checksum set
  falls back to the full rebuild by design.  There is no journal, no format
  change, no write-combining/batching, and the performance evidence is QEMU
  TCG only, not physical hardware.
* **VFS limits:** names 64 bytes, 1024 cached nodes.  File size and offsets
  are `u64`; FFS2 inode sizes are `u64` and extents have a `u32` 4 KiB-block
  length, so a single extent addresses 16 TiB and larger files use multiple
  extents.  The writable-mount metadata caps in `kernel/src/ffs2_rw/mod.rs`
  remain the practical bound (`MAX_EXTENTS = 524288`, `MAX_CHECKSUM_BLOCKS =
  524288`).  memfs keeps a 64 MiB per-file cap and the Linux `mmap` path a
  256 MiB per-map cap.
* **Writable-mount caps:** images whose metadata exceeds the caps in
  `kernel/src/ffs2_rw/mod.rs` mount read-only only.
* **Block layer:** whole 4 KiB blocks; polled ATA/AHCI/NVMe/USB drivers; FFS2
  commits are serialized by the global mount lock.  No discard forwarding
  beyond the `BlockDevice` default.
* FFS2 **is** auto-mounted at `/disk` by the normal build.  Unmounting a
  non-empty writable or ordinary read-only mount returns
  `EBUSY`; a read-only snapshot mount is the one exception because it hides no
  live tree.
* FFS2 remains unjournaled; crash safety comes from COW metadata and the
  superblock ring, not intent logging.
