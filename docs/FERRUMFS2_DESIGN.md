# FerrumFS2: design for a mature filesystem (v2)

**Status: design only. FerrumFS2 is not implemented or shipped.** v1 was
reviewed against the current kernel, the in-progress mount/FAT32 work and the
ext4/XFS/Btrfs/ZFS/F2FS/APFS feature set. This v2 resolves the review's
blockers: persistent refcounts, superblock generation safety, the in-place
data contradiction, variable-length keys, the VFS/ABI gap, the 4 MiB kernel
budget, ENOSPC/metadata reserves, snapshot mechanics, block-layer flush and
discard, and deterministic crash testing.

The current filesystem remains FerrumFS1 (384 MiB, 256 MiB files). The VFS
mount framework and FAT32 driver are a separate workstream.

## 1. Thesis

No filesystem wins on every axis. FerrumFS2 targets **FerrumOS's workload and
constraints**: one BSP, 8 GiB managed RAM, polled NVMe/AHCI, a 4 MiB kernel,
no third-party kernel crates, and real hardware with NVMe/SATA/FAT32 ESPs.
It borrows checksums and snapshots from ZFS/Btrfs, extents and allocation
groups from XFS/ext4, and SSD awareness from F2FS, but chooses a simpler
single-device design.

If a claim below is a target rather than a measured fact, it says so.

## 2. Gap analysis (corrected)

| Filesystem | Existing strengths | Gaps FerrumFS2 targets |
|---|---|---|
| FAT32 | universal, firmware-readable | permissions, consistency, checksums, large files, snapshots, hardlinks |
| ext4 | extents, journal, mature allocation, **metadata checksums** | data checksums, snapshots/reflink, scalable directory index |
| XFS | allocation groups, metadata checksums, **reflink since 2016** | **snapshots** (not reflink) |
| Btrfs | data/metadata checksums, snapshots, compression | COW write amplification, complexity, memory; no RAID5/6 in this design |
| ZFS | end-to-end checksums, snapshots, pools | CDDL licensing and porting complexity; memory hunger; no RAIDZ here |
| F2FS | SSD/log-structured writes, TRIM, **compression/atomic writes in modern kernels** | GC cleaner complexity, metadata maturity |
| APFS | clones/snapshots, encryption | proprietary |
| NTFS | compression, ACLs; **VSS snapshots are a service, not an NTFS feature** | proprietary, complex |
| FerrumFS1 | tiny, simple, double-indirect 256 MiB files | checksums, consistency, permissions, snapshots, scalable dirs |

FerrumFS2 does **not** claim to beat every filesystem on every benchmark. The
goal is the best fit with explicit tradeoffs.

## 3. Requirements

### Functional
* 64-bit block numbers, 4 KiB blocks; practical volume limit is the device
  (ATA/AHCI 48-bit LBA, NVMe 64-bit).
* Files up to 2^63 bytes; sparse files; extents; punch-hole and `fallocate`
  eventually.
* POSIX-style mode/uid/gid, nanoseconds + btime, hardlinks, symlinks, xattrs,
  ACLs (Linux xattr encoding), quotas, project IDs.
* Atomic create/unlink/rename (including replace semantics), snapshots,
  reflink, readdir cursors, `fsync`/`fdatasync`/`syncfs`, `statfs`.
* Checksums for metadata and data; scrub; host fsck.
* TRIM/discard after durable free; SSD-friendly allocation.
* Mount/umount through the VFS mount table; multiple volumes.

### Reliability contract
* **Metadata** is old-or-new at every crash point (COW roots + superblock
  ring). No exceptions.
* **File data** is old-or-new only in `data=ordered-cow` (the default). In
  `data=overwrite`, the contract is: metadata is consistent, data may be a
  mix of old and new, torn blocks are detected by checksum and reported as
  `EIO`. `data=overwrite` is for scratch/non-snapshotted files, never the
  default.
* Every B-tree node, inode, superblock and **file data block** is checksummed.
  Holes/unwritten extents have no data checksum; inline data is covered by the
  inode checksum.
* Unique corrupt data/metadata cannot be reconstructed. fsck repairs
  **derived** metadata (free space, refcounts, link counts, orphans) and
  salvages readable subtrees to `lost+found`. It does not promise data repair.
* Bad blocks are reported; optional metadata DUP is a later feature.

### Performance targets (aspirational, measured only after prerequisites)
* Small-file create/delete: ≥20k ops/s on NVMe **after** multi-sector,
  flush-capable block I/O and batched transactions exist.
* 4K random read: ≥50k IOPS warm / ≥10k cold (define cache size and queue
  depth).
* Sequential: ≥1 GiB/s NVMe / ≥400 MiB/s SATA **after** multi-sector
  transfers and no per-sector flush.
* Recovery: <1 s clean; no full scan on mount.
* Cache: default page cache 64 MiB or RAM/16, whichever is smaller.

The current block layer issues one 512-byte command per sector, AHCI flush is
a no-op, and NVMe flushes after every sector. Those are phase-0.5 blockers,
not implementation details.

## 4. Architecture

```
user syscalls / VFS mount table
        |
   FerrumFS2 kernel glue (small; ≤40-60 KiB)
        |
   ffs2_core: no_std/core-only on-disk logic (shared with host mkfs/fsck)
        |
   block layer: read_blocks/write_blocks/flush/fua/discard + capabilities
        |
   ATA / AHCI / NVMe / USB storage
```

`ffs2_core` contains superblock, CRC32C, B-tree, extent, directory, refcount,
checksum and allocation encode/decode. It is `core`-only (optional `alloc`
behind a feature) and uses a `BlockDevice` trait. The kernel glue handles
locking, page cache, VFS, syscalls and interrupts. Host `mkfs.ffs2`/`fsck.ffs2`
link the same core; Python only validates a small independent subset
(magic/CRC) as a cross-check.

### Kernel budget
The merged kernel is at `__stack_top ~0x3ed000`, only ~76 KiB below 4 MiB,
with a 2 MiB `.text` cap. FFS2's kernel portion is budgeted at **≤40-60 KiB**
and feature-gated. Before FFS2 write support, the embedded initrd must shrink
(move large userland assets to FerrumFS) to free at least ~256 KiB. Otherwise
the full design is not feasible. Enforce with `nm`/`size` and the linker
ASSERT.

## 5. On-disk format

Little-endian, CRC32C (SSE4.2 when available, software fallback). Superblock
CRC uses a fixed seed; the volume seed is stored in the superblock for
non-superblock blocks. Cryptographic hashes are a later feature.

### 5.1 Superblock ring

**Four** 4 KiB slots at blocks 0..3, plus a backup region at the last 1 MiB.
Each slot:

```
magic            8   exactly "FFS2\r\n\0\0"
version          4
block_size       4   4096
total_blocks     8
uuid             16
label            64
features_compat  8
features_ro      8
features_incompat 8
generation       8
sequence         8   monotonically increasing
oldest_live_gen  8   blocks younger than this may still be referenced
root_tree        8   tree of tree roots
backup_lba       8
checksum_seed    4
flags            4   clean, error, read_only
checksum         4
```

Commit protocol: write the next slot (never the only valid fallback), flush,
publish in memory. At least four slots must remain valid across a crash; the
backup is refreshed and reserved from allocation. A torn 4 KiB write is
detected by CRC; the previous slot remains valid. **There is no fallback to an
arbitrary old generation.** Mount selects the latest valid slot. If it is
corrupt, mount read-only and require host fsck; blocks from older generations
may already be reused. `oldest_live_gen` plus a generation-pinned allocator
prevents reuse of blocks needed by any retained generation; no retained
generation means no old-superblock fallback claim.

Unknown `features_incompat` bits cause a read-only mount or refusal; unknown
compatible bits are ignored. No journal. Orphan/quota cleanup is a COW commit;
the earlier `journal_head`/intent-log idea is removed.

### 5.2 Trees and variable-length keys

All metadata lives in 4 KiB B-tree nodes with a header (magic, tree_id, level,
generation, item count, checksum), a variable-length key encoding and values.
Every node records `tree_id`, `owner` (superblock/snapshot) and `generation`;
cross-tree reuse is detectable.

Key encoding:

```
key_len u16, key_type u8, tree_id u8, fields...
```

| Tree | Key | Value |
|---|---|---|
| inode | ino u64 | inode record |
| extent | ino u64, logical u64 | extent item |
| directory | dir_ino u64, hash64 u64, name_len u16, name bytes | ino u64, type u8 |
| xattr | ino u64, namespace u8, name_len u16, name bytes | value |
| free | group u32, length u32, start u64 | flags |
| checksum | physical u64, count u16, bitmap | packed CRC32C array |
| refcount | physical u64, length u32 | refcount u32 |
| snapshot | snapshot_id u64 | roots, generation, label, flags |
| orphan | ino u64 | open count / state |
| quota | type u8, id u64 | used/soft/hard/grace |
| root | tree_id u8 | root block, generation |

A **root tree** holds all tree roots, so adding a tree does not change the
superblock. The inode does **not** carry `extent_root`/`xattr_root`; those
fields are removed. Inode fields instead include `parent_ino`, `rdev`,
`project_id` and reserved space.

### 5.3 Inodes

256 bytes:

```
mode u32, uid u32, gid u32, nlink u32, project_id u32
size u64, blocks u64
atime_ns i64, mtime_ns i64, ctime_ns i64, btime_ns i64
generation u64
flags u32 (immutable, append-only, casefold, compressed, encrypted)
parent_ino u64, rdev u64
inline_len u16, inline_data[80]
checksum u32
```

Files ≤80 bytes live in the inode. The earlier "inline extent up to 4 KiB"
claim is removed: a 4 KiB leaf cannot hold a 4 KiB value plus key/headers.
Small files above 80 bytes use one normal data block.

### 5.4 Extents and refcounts

```
key: (ino, logical_block)
value: physical u64, length_blocks u32, flags u16, checksum u32 (single-block)
       + optional checksum-tree reference for multi-block extents
```

Flags: `unwritten`, `shared`, `compressed`, `encrypted` are **format-reserved
and rejected unless the corresponding incompat feature is set**. Compression
and encryption have no implementation in v1; do not set the flags. The
`shared` bit is advisory only; the **refcount tree is authoritative** and
covers data extents **and metadata tree blocks**.

* Refcount insert/split/free rules: allocate new extent, set refcount 1; share
  (reflink/snapshot pin) increments; free decrements; zero frees. Partial
  extent free splits the extent and adjusts refcounts for both halves.
* Default data is COW (`data=ordered-cow`): overwrite allocates a new extent,
  writes data/checksum, commits metadata, then drops the old ref. This keeps
  old-or-new semantics and is compatible with snapshots/reflink.
* `data=overwrite` is an explicit non-default mode for non-snapshotted scratch
  files; it is not crash-atomic for data.

### 5.5 Directories

* Seeded 64-bit hash (SipHash-1-3 or an in-tree equivalent with a per-FS seed)
  to avoid forced collisions. The seed is stored in the superblock.
* Names are UTF-8, ≤255 bytes. Case-sensitive by default; optional casefold is
  an incompat feature with a documented Unicode version, NFC/NFD policy and
  fold table. FAT32 interop is through the FAT driver, not a fake casefold.
* `.` and `..` are synthesized; the inode stores `parent_ino`. `nlink` is
  updated on mkdir/rmdir/rename.
* Directory entries are B-tree items; `readdir` uses a `(dir, last_key)`
  cursor, stable across mutations.
* Hash collisions compare the full name; lookup/insertion are O(log n).

### 5.6 Inode and block allocation

* Per-group free-block tree keyed `(group, length, start)` for best-fit;
  per-group first-fit rotor as a fallback. Coalesce adjacent free extents on
  free; split on allocate.
* Per-group **inode bitmap** or free-inode tree, plus `inode_count` and
  `free_inodes` in a COW group descriptor. Inode numbers are reused with a
  generation counter.
* Group free counts are **derived** from the free tree at mount or stored as
  COW hints; never separate in-place metadata.
* **Metadata reserve:** 1–4 MiB or ~0.5–1% of the volume, usable only by COW
  B-tree/free-tree/checksum/refcount updates. Reserve blocks at `write()` /
  `fallocate()`, not only at writeback, so ENOSPC is returned before data is
  accepted. Account allocated + reserved + metadata; expose `f_bavail`.
* Fill-then-delete/rename/snapshot tests are mandatory.

## 6. Core algorithms

### Read
Resolve inode, check permissions, map logical blocks through the extent tree,
return zeros for holes, verify packed checksums, populate the page cache,
readahead 128 KiB for sequential access.

### Write / commit
1. Reserve space for data + metadata.
2. Write new data extents and checksum items.
3. Flush data if needed (`fsync`/barrier).
4. COW the affected metadata nodes bottom-up; update refcounts.
5. Write the next superblock slot, flush, publish.
6. Only after the commit is durable may old blocks be decremented/freed.

`fsync` commits data + metadata and returns only after the flush. Torn data in
`data=ordered-cow` is never visible; in `data=overwrite` it is detected by
checksum and reported.

### Create/unlink/rename
* Create: allocate inode + directory item in one transaction.
* Unlink: remove entry, decrement nlink, add to orphan tree if open; last
  close frees extents.
* Rename: full POSIX state machine:
  * lookup source/destination, type checks, same-inode no-op;
  * replace destination atomically, orphaning it if open;
  * reject non-empty directory replacement;
  * update `..`/parent_ino and both parent nlinks when moving a directory;
  * support `RENAME_NOREPLACE`; `RENAME_EXCHANGE` is a later feature;
  * one transaction covers both directory trees, inode(s), orphan tree and
    superblock; old-or-new at every crash point.
* Tests: replace-open, replace-directory, cross-directory, self-rename,
  crash before/after commit.

### Snapshots and reflink
* Snapshot creation is **O(1)**: record `(id, parent, generation, label,
  roots)`; do not walk every extent. While any snapshot exists, data writes
  are COW (default anyway).
* Old extents/metadata blocks that may be referenced by a snapshot are pinned
  by generation (`born_generation <= snapshot_generation`) and tracked in a
  GC tree. Snapshot deletion starts a resumable mark-and-sweep; blocks with
  refcount zero and not reachable from any live/snapshot root are freed.
* Reflink copies the inode and shares extents; refcounts are incremented per
  extent (O(n) for reflink, acceptable; document it).
* Snapshots are read-only by default. A snapshot record supports a read-only
  mount namespace/option and a `snapshot create/delete/rollback` ABI.
  Rollback swaps live roots and marks the old tree for resumable deletion.
  No subvolumes.

### Compression, encryption, dedup
Not in v1. Flags and format-reserved fields exist, but a mount that sees them
without the corresponding feature refuses read/write. Compression (LZ4 units)
is phase 4; encryption (AES-XTS) and dedup are later. No false claims.

## 7. Checksums and scrub

* Pack checksums 16 per checksum item keyed by the first physical block, with
  a presence bitmap; avoids one B-tree item per 4 KiB.
* Order: data → checksum item → flush → superblock commit; `fsync` covers
  both.
* Scrub is a physical-order scan with a resume cursor; it detects and reports,
  repairs only derived metadata. It does not reconstruct unique corrupt data.

## 8. Caching, locking, writeback

* Page cache bounded to `min(64 MiB, RAM/16)`, LRU, dirty limit 16 MiB,
  background threshold 4 MiB, writeback in 4 MiB batches.
* Metadata cache 4–8 MiB, LRU + pin counts; never evict dirty/pinned nodes.
* **Do not hold an IRQ-disabled spinlock across block I/O.** Use a sleepable
  FS mutex/transaction queue, and run writeback from a kernel task/idle loop
  with a budget. For the single-BSP MVP, one global FS mutex + a transaction
  queue is simpler and safer than per-inode rwlocks.
* Lock order when SMP arrives: superblock → tree → inode → page; no lock held
  across I/O; debug assertions.

## 9. VFS/ABI prerequisites (phase 0.5)

FFS2 cannot be exercised end-to-end through the current VFS. Before write
support, add:

* `Filesystem` trait with u64 IDs, `statfs`, `lookup`, readdir cursor,
  `read_at`/`write_at`, `truncate`, `fsync`, `create`/`unlink`/`rename`/`link`/
  `symlink`, xattr.
* `Node`/`Stat` mode/uid/gid/timestamps; `Task` credentials; permission checks
  at open/read/write/unlink/rename; root override.
* Partial writes, `rename`, `truncate`, `fsync`, open flags, offset writes;
  `MAX_NODES` is a cache, not the directory size limit.
* Mount table with u64 IDs and snapshot/read-only options.

If this is too large, phase 1 is read-only plus whole-file replacement and
POSIX features are explicitly blocked on the VFS workstream.

## 10. Block layer prerequisites

The block layer must expose:

```
sector_size, max_transfer, flush, fua, discard, discard_granularity,
rotational
read_blocks, write_blocks, flush, discard
```

* AHCI: implement FLUSH CACHE (0xE7/0xEA), multi-sector PRDT, TRIM (DSM).
* NVMe: batch transfers, do not flush after every sector; implement Flush and
  Dataset Management; honor FUA.
* `flush` returns `Unsupported`, not `Ok(())`, when not implemented. FFS2
  refuses ordered mode if flush is unsupported.
* Discard only after the freeing transaction is durable and refcount zero,
  not reachable from snapshots; batch per group; failure is non-fatal.

## 11. FS check and repair

fsck is **host-only** and links `ffs2_core`.  The implemented read-only
checker (`fsck.ffs2 --check`) covers superblock/backup slots, tree
structure/checksums/keys/cycles, inode validity, directories/links, extents and
overlaps, refcounts, free-space/group accounting, snapshots, xattrs and ACL
payloads.  `--recover` ignores torn superblock slots and validates the highest
valid generation.

The implemented bounded repair (`fsck.ffs2 --repair`, `--dry-run`) repairs
only derived metadata: non-mirrored/invalid superblock pairs from the selected
generation, the free and refcount trees rebuilt from the live roots/extents,
redundant packed/inline data checksums when the other copy agrees with the
data, orphan extents whose inode does not exist, inode `blocks`/`nlink`/
`parent_ino`, and directory hash/type/missing-target entries.  It works on a
same-directory temporary copy, rewrites only existing tree node blocks (no
allocation or node-count change), flushes, runs the strict checker on the copy,
then atomically renames it over the original.  It refuses unique data or
B-tree-node corruption, snapshot volumes, xattr payload repair, orphan-inode
lost+found recovery and any repair that would change the tree node count.
There is no journal, intent log or kernel repair.  A read-only kernel mount
performs the structural tree scan; a writable mount additionally requires a
strict mirrored ring and cross-checks refcounts, checksums, free-space
accounting, directory targets and extent/inode coverage.  A writable mount
fails closed on inconsistency and never repairs on mount.

## 12. Mount options

| Option | Default | Notes |
|---|---|---|
| `ro`/`rw` | rw | |
| `data=ordered-cow` | yes | old-or-new data |
| `data=overwrite` | no | scratch only, weaker data contract |
| `sync`/`async` | async | |
| `relatime` | yes | noatime/strictatime available |
| `discard`/`nodiscard` | nodiscard | batched, after durable free |
| `errors=remount-ro` | yes | panic/continue available |
| `checksum=on/off` | on | off is diagnostic read-only |
| `snapshot=` | none | read-only snapshot mount |
| `commit=5` | 5 s | writeback interval |
| `quota/usrquota/grpquota/prjquota` | off | later phase |
| `compress=` | off | later phase |

Unknown options are rejected; unknown incompat features refuse rw mount.

## 13. Feature matrix

| Feature | Phase / status |
|---|---|
| mode/uid/gid, ns timestamps, btime | 1 (with VFS ABI) |
| hardlinks, symlinks, xattrs | 2 |
| rename replace, orphan, readdir cursor | 2 |
| ACLs (Linux xattr encoding), quotas, project IDs | 3 |
| snapshots, reflink, refcounts | 4 |
| TRIM, allocation groups, SSD hints | 4 |
| compression (LZ4) | 5, format reserved |
| encryption (AES-XTS), dedup | not planned in v1 |
| online grow | not planned in v1 |
| device nodes/FIFOs/sockets | not planned in v1 |
| metadata DUP / bad-block tree | not planned in v1 |
| subvolumes, send/receive, RAID, multi-device | not planned |

## 14. Verification

### Host-first core
* `ffs2_core` unit tests: B-tree split/merge, variable keys, CRC, refcounts,
  free space, directory hash/collisions.
* `mkfs.ffs2` deterministic and byte-identical across runs; independent Python
  superblock/CRC probe.
* Model: paths, inodes, links, extents, free set, refcounts, snapshots. Random
  ops compared after every op.

### Deterministic crash simulator
A host `CrashBlockDevice` with a write cache, 512-byte-sector atomic and
4 KiB-torn modes, flush barriers, reordering, error injection and discard
logging. For each transaction, record the write/flush trace and replay every
prefix at flush boundaries (plus seeded random prefixes) into a fresh image;
remount with the host core and fsck; compare to the model. QEMU is a final
smoke test, not the primary crash oracle.

### Corruption matrix
Bad magic/CRC, tree cycle, cross-link, duplicate extent, out-of-range extent,
free/alloc overlap, bad link count, directory entry to free inode, orphan
mismatch, refcount mismatch, dangling snapshot root, quota mismatch. For each:
detect, report, repair derived metadata or fail read-only.

### Performance
Workloads: 10k small-file create/delete, 4K random read/write, 1 GiB
sequential, metadata-heavy rename, snapshot/reflink, 64 MiB write burst.
Report IOPS/throughput, fsync p50/p99, CPU, write amplification, cache size,
queue depth, TCG vs KVM. No hard number is claimed until measured.

## 15. Minimum viable plan (review-driven)

0. **Size prerequisite:** move large userland assets out of the initrd; free
   ≥256 KiB; set a 40–60 KiB kernel FFS2 budget and enforce it.
1. **Format contract + host core:** `FORMAT.md`, `ffs2_core`, superblock ring,
   CRC32C, one B-tree, variable keys, one root inode, one 1-block file.
2. **Host mkfs/reader/model:** deterministic image, independent CRC probe,
   model tests. No kernel code yet.
3. **Phase 0.5:** block capabilities, multi-sector, AHCI/NVMe flush/discard,
   `CrashBlockDevice`, `Filesystem` trait/VFS u64 IDs/readdir cursor.
4. **Kernel read-only mount:** detect magic, validate superblock/root, read a
   file and list a directory at `/disk2`; malformed images rejected safely.
5. **Single-file write + COW commit + fsync:** extent allocation, inode/free/
   checksum roots, superblock ring; crash matrix at every write/flush.
   Exit: old-or-new metadata, clean fsck, ENOSPC clean, no leaks.
6. **Directory ops + orphan + free space:** create/unlink/rename-replace,
   100k-entry readdir cursor, coalescing, metadata reserve.
7. **Metadata maturity:** permissions, ACLs, quotas, timestamps, relatime.
8. **Refcounts/reflink/snapshots:** O(1) snapshots, generation-pinned GC,
   read-only snapshot mount, resumable delete/rollback.
9. **TRIM/compression/scrub, then host migration/default:** host FFS1→FFS2
   migration; full BIOS/UEFI and hostfs cross-check.

## 16. Top risks

1. **Kernel size:** 76 KiB free and a 2 MiB `.text` cap cannot absorb the full
   design. Mitigate with host tools, feature gates and shrinking the initrd
   first. This can invalidate the roadmap.
2. **COW crash correctness:** generation fallback, block reuse and in-place
   data can create use-after-free/torn-data windows. Mitigate with the
   superblock ring, generation pinning, COW-all-data default and the crash
   simulator.
3. **Refcounts/snapshots:** persistent refcounts, metadata node sharing,
   O(1) snapshot creation and resumable GC are subtle. Mitigate with the
   refcount tree, generation pinning and fsck rebuild.
4. **VFS/ABI and block layer:** no permissions/rename/truncate/fsync/readdir
   cursor; AHCI flush no-op, NVMe per-sector flush, no discard. Mitigate with
   phase 0.5 before write support.
5. **Scope/testability:** ACL/quota/compression/encryption/dedup/scrub plus no
   deterministic crash/model tests. Mitigate with the feature matrix, host-only
   mkfs/fsck and deleting features from the MVP.

## 17. Claims policy

Every performance number names the workload, cache state, queue depth and
date. Every reliability claim names the mechanism and the test that proves it.
“Faster”, “more efficient” and “overcomes all filesystems” are not used
without measurements and a stated baseline. FerrumFS2 targets FerrumOS; ext4
may still win some metadata benchmarks, ZFS may win RAID, FAT32 wins firmware
interoperability.

## 18. Immediate next steps

1. Finish the VFS mount framework, block layer and FAT32 (current workstream).
2. Shrink the initrd / move large userland assets to FerrumFS.
3. Write `FORMAT.md` and `ffs2_core` host tests; implement `mkfs.ffs2`.
4. The kernel read-only mount (A32) and read-write M1 (COW commit, crash
   matrix, `docs/FFS2_KERNEL.md`) now exist. Next: snapshots, permissions,
   rename/link/symlink, mmap/page cache and kernel fsck repair.
