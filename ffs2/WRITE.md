# FerrumFS2 host write path: allocation, COW transactions, crash consistency

**Status: host tools tested; kernel M1 ports the same policy.** This document
describes allocation, write transactions, directory mutation, refcounts, the
superblock commit ring and deterministic crash replay. The kernel read-write
M1 (`kernel/src/ffs2_rw/`, `docs/FILESYSTEM.md`) ports the minimum correct
subset of this policy over the A14 block layer: write/truncate/create/mkdir/
rename/unlink/rmdir with the same three durability epochs and free/refcount fixed
point. Snapshots, permissions, rename/link/symlink and xattrs/ACLs are now
implemented in the kernel (see `docs/FILESYSTEM.md`); mmap writeback coherence
and kernel fsck repair remain absent. Every number below is host wall-clock time for the host tools,
not kernel or hardware performance.

The byte-level contract remains `FORMAT.md`. `ffs2_core` is still `no_std`,
`forbid(unsafe_code)` and allocation-free; the write policy lives in the `std`
crates `ffs2-writer` and `ffs2-crashdev`.

## 1. Components

| Crate | Role |
|---|---|
| `ffs2-core` | On-disk codecs, CRC32C, superblock ring scan, variable-key B-tree, read-only `Volume`, in-memory test device |
| `ffs2-mkfs` | Deterministic reference image builder (library + CLI) |
| `ffs2-reader` | Read-only inspector (`super`, `ls`, `cat`, `stat`, `extents`, `tree`, `hash`) |
| `ffs2-fsck` | Strict checker, `--recover` crash mode, library entry points |
| `ffs2-writer` | Free-space allocator, COW B-tree updates, transactions, directories, refcounts, reflink, CLI |
| `ffs2-crashdev` | Volatile write cache, flush epochs, sector-atomic/4 KiB-torn replay, reordering, I/O errors, discard log |

## 2. Allocation

### 2.1 Free-space tree

The on-disk free tree is the format's `(group u32, length u32, start u64)`
tree. The writer loads it into a `BTreeMap<start, length>` for O(log n)
allocation, while the *encoded* items are sorted by `(group, length, start)` as
the format requires.

* **Best-fit** (default) finds the smallest free extent that satisfies the
  request; ties go to the lower start. **First-fit** takes the lowest-address
  extent that fits. `--alloc best|first` selects one for a CLI run.
* Allocation splits an extent; freeing inserts a range and coalesces with the
  immediate predecessor/successor in the same allocation group.
* Free ranges never cross a 32768-block (128 MiB) group boundary. `free()` splits
  on the boundary; `alloc_run` can only take from an extent that is already
  inside one group.
* Best-fit data runs are preferred. If no contiguous run of the requested size
  exists, the data path falls back to one-block allocations and emits multiple
  extents; it never fabricates a non-contiguous "extent".

### 2.2 Metadata reserve and ENOSPC

`metadata_reserve = clamp(total_blocks / 200, 128, 1024)` blocks: 512 KiB
minimum, 4 MiB maximum, roughly 0.5% of the volume. Data allocation
(`write`/`fallocate`) requires

```
free_live - data_blocks_requested >= metadata_reserve
```

before it writes or reserves anything. Metadata COW may consume the reserve.
`write()` checks the whole request first and returns `ENOSPC` without accepting
data; `fallocate()` counts only the holes it would materialize. If a
transaction nevertheless runs out of metadata blocks during commit, the commit
aborts before the superblock write and the previous generation remains
authoritative.

A fill-then-unlink test confirms that metadata operations (create, mkdir,
rename) still work while only the reserve remains, and that freeing a file makes
the previously rejected data write succeed.

### 2.3 Inode allocation

Inode numbers are allocated from an in-memory bitmap/free-list rebuilt by
scanning the inode tree at mount. The inode tree is the authoritative on-disk
structure, so no extra allocator tree is needed and a crash cannot leak inode
numbers: an inode that was never committed is simply absent after remount.
Freed numbers are reused; `Inode.generation` is set to the commit generation so
reuse is distinguishable. Permissions/xattrs/ACLs/quotas remain reserved
format fields; this increment writes `uid=gid=0`, mode bits from `create`, and
all-zero timestamps so images stay deterministic.

## 3. COW write transaction

### 3.1 Operations

The host CLI implements:

* `create`, `mkdir`, `unlink`, `rmdir`, `link`, `rename` (replace and
  `noreplace`), `symlink` (inline target <= 80 bytes);
* `write` at arbitrary offsets, including inline -> extents and extents ->
  inline transitions; sparse holes read as zero;
* `truncate` shrink/grow, `fallocate` unwritten extents;
* `reflink` (shared extents + refcounts);
* `snapshot` is **refused** (`EOPNOTSUPP`): snapshots are format-reserved.

`rename` follows the POSIX state machine: same-inode no-op, type checks
(`EISDIR`/`ENOTDIR`), non-empty directory replacement refused, empty directory
replacement allowed, directory `parent_ino` and both parents' link counts
updated, and a directory cannot be moved into itself.

Data writes are copy-on-write even when the refcount is one. A write reads any
partial edge block from the old mapping, clears the affected logical range
(freeing the old physical blocks into the deferred set), allocates a new
physical run, writes the blocks, computes CRC32C for each block, and inserts the
new extents. Untouched extents are structurally unchanged.

### 3.2 Commit ordering

A commit is three durability epochs:

```
write data blocks (during the operation)
flush                                  <- data barrier
write new metadata nodes (bottom-up)   <- inode/extent/directory COW;
                                          checksum/free/refcount/root rebuilt
flush                                  <- metadata barrier
write next primary + backup superblock slot
flush                                  <- commit barrier
discard freed blocks (hint, non-fatal)
```

The old blocks are **not** reused in the transaction that frees them. They are
encoded into the *new* free tree in the same commit (so a crash cannot leak
them) but stay in a `pending_free` map until the commit barrier returns. The
allocator only draws from `live`, so a block reachable from the old generation
can never be overwritten by the new one before the new superblock lands.

The inode, extent and directory trees are path-copied: every node on a changed
path is reallocated, untouched child subtrees are reused, and replaced nodes go
to `pending_free`. The checksum, free, refcount and root trees are rebuilt from
their item maps each commit. This keeps their self-reference fixed point small:
free-tree node blocks are allocated (and therefore removed from the free map and
added to the refcount map) before the free tree is built; refcount-tree node
blocks are part of the refcount map; the root-tree block is reserved before the
free tree. The reservation converges in a few iterations and is verified
against the exact shape before any node is written.

### 3.3 Free/refcount self-reference and exact shape

`TreeShape` computes the exact number of 4 KiB nodes that the greedy 504-item /
4 KiB packing rule needs, before a block is reserved. `build_tree` then writes
exactly that many nodes. The writer reserves:

* checksum-tree nodes from the data-block checksum map;
* one root-tree node;
* refcount-tree nodes (their own blocks are refcount 1);
* free-tree nodes (their blocks are allocated and removed from the free map).

The free and refcount node counts are coupled: allocating a free-tree node adds
a refcount entry; allocating a refcount-tree node changes the free map.
`commit.rs` iterates the pair to a fixed point and rejects the commit if the
final item count does not match the reservations. No reservation is leaked.

### 3.4 Superblock ring and generations

Each commit increments `generation` and `sequence`, sets
`oldest_live_gen = generation` (no retained snapshots), and writes the same
4 KiB slot to primary slot `sequence % 4` and its backup at
`backup_lba + sequence % 4`, in one flush epoch. The previous generation's slot
and its backup remain valid, so a torn superblock write yields either the old or
the new generation, never a mix.

* A **writable mount** requires all four primary and all four backup slots to be
  valid, mirrored, identity-consistent, clean and not marked read-only or
  error, and it refuses unknown read-only feature bits. There is **no silent
  fallback** to an older generation: a torn newest slot is refused.
* `--repair-ring` is the explicit recovery: it selects the highest valid
  generation, copies it into every invalid or non-mirrored primary/backup pair,
  flushes, and re-checks 8/8 strict+mirrored. This is safe because the selected generation's metadata was flushed
  before its superblock. `oldest_live_gen` must not be above the selected
  generation; a future snapshot implementation uses it to pin retained
  generations.
* `fsck.ffs2 --check --recover` is the read-only crash analogue: it ignores
  CRC-invalid slots and does not require primary/backup pairs to be mirrored,
  selects the highest valid generation and validates that generation
  completely. Strict `--check` requires 8/8 valid, mirrored slots.
* `oldest_live_gen` is reserved and currently equals the generation of every
  commit. The writer reuses blocks freed by generation N only in transactions
  whose superblock is written after N's commit is durable. A fallback to N-1 is
  therefore safe: N's frees are not reachable from N-1 and are not reallocated
  until N+1 at the earliest.

## 4. Refcounts and sharing

The refcount tree is authoritative. The writer maintains a
`BTreeMap<block, count>` and rebuilds the on-disk ranges (coalescing adjacent
equal counts) each commit.

Rules:

* New data block: count 1, checksum entry inserted.
* New metadata tree block: count 1.
* Reflink: copy the extent with the advisory `shared` bit; increment the count
  of every physical block. No data is copied (O(extent length)).
* COW overwrite of a shared block: decrement the old block; if the count reaches
  zero, remove its checksum and add it to `pending_free`; if it remains
  referenced, keep both the block and its checksum. The new block starts at 1.
* Truncate/unlink/replace: decrement every extent block; free only at zero.
* Metadata tree blocks are never shared in this increment (no metadata DUP).

fsck validates the exact reference count for every block:
`refcount == extent references + tree references`, and every allocated block
has exactly one refcount entry. A duplicate extent that is not accompanied by a
refcount bump is detected as a refcount mismatch. `repair-refcounts` recomputes
the map from the current roots (tree walk + all extents) and commits a rebuilt
refcount tree; strict fsck passes afterward.

## 5. Crash simulator and replay

`ffs2-crashdev::CrashBlockDevice` stores writes in a volatile cache and records
the trace. A flush applies the cached writes in a recorded order and creates an
`Epoch`; reads see the cache. It supports:

* `TearMode::SectorAtomic` (a write either lands or does not);
* `TearMode::Torn4K` (any non-empty, non-full subset of the eight 512-byte
  sectors may land; at least one old and one new sector for a partial write);
* deterministic within-epoch reordering (`reorder_seed`);
* injected write/flush/discard errors by ordinal;
* a discard log (never changes image bytes).

For each transaction the tests record the base image and the epoch trace, then
replay:

1. every durable flush prefix (0..N epochs applied);
2. every write prefix inside every epoch, with 4 KiB tearing;
3. a whole-epoch sector-atomic variant;
4. seeded random partial prefixes/orders.

Every replayed image is checked with `fsck --recover` and compared to the **old
and new reference models**. The model contains every path, inode record
(generation, nlink, size, blocks, parent, mode, inline hash), extent
`(ino, logical, physical, length, flags, checksum)`, the complete free set,
refcount `block -> count`, and checksum `block -> crc`. A replayed image must
match one of the two models exactly. The test then runs the explicit ring
repair and requires strict 8/8 fsck to pass without changing which model the
image represents.

## 6. Test evidence

Run everything:

```sh
cd /tmp/ferrum-a27
export PATH=$HOME/.cargo/bin:$PATH
tests/ffs2/run.sh
```

The run performs:

* `cargo test` in `ffs2/core`: 14 tests (2 CRC unit tests plus 12 integration
  tests covering superblock, keys, codecs, B-tree splits, ring selection and
  cycles);
* `cargo test` in `ffs2/crashdev`: 5 tests (barrier, replay, tearing, errors,
  reordering);
* `cargo test` in `ffs2/writer`: 22 tests total: 4 allocator/tree unit tests,
  13 operation/ENOSPC/refcount/determinism tests and 5 crash tests; the crash test prints one line per scenario with the epoch,
  write and crash-image counts (229 crash images across 10 scenarios at the
  time of writing, plus 7 injected write-error ordinals and a failed
  commit-barrier flush);
* the original Python read-only suite: 21 checks, including the deterministic
  mkfs SHA-256 and the original corruption matrix;
* the new Python write suite: 18 checks (deterministic writer bytes, basic
  operations, a short aligned partial-block overwrite, ENOSPC matrix, bad CRC,
  torn node, free/alloc overlap, directory-to-free-inode, duplicate extent,
  refcount mismatch, orphan, refcount repair, torn/mismatched superblock
  recovery, ring repair, read-only-feature and read-only-flag mount refusal,
  250-image fsck fuzz);
* the kernel M1 suite (`tests/fs/ffs2_rw_test.py`, `make test-ffs2-rw`):
  16 checks covering write/offset/truncate/create/mkdir/rename/unlink/rmdir,
  remount, read-only immutability, a read-only-flagged image (EROFS on rw,
  readable on ro) and five power-cut stages, each followed by host strict
  fsck, exact read-back and a further host writer commit;
* `tests/ffs2/perf.py`: the host performance sanity below.

The original `tests/ffs2/test_ffs2.py` still passes unchanged. Deterministic
mkfs remains byte-identical:
`110c72b18b16e927ccd878e1df3630e3ad6eafa0c6f68a51ed103c671abaa721`.

## 7. Host performance sanity (measured 2026-11-21)

Workload and command: `python3 tests/ffs2/perf.py` on the host, release build,
three runs, 128 MiB images, no QEMU, no KVM, no kernel. The table is the median;
the range is in parentheses. These are wall-clock host numbers and are not
claims about kernel or hardware performance. The host filesystem and page
cache are part of every number.

| Workload | Measured |
|---|---|
| `mkfs` 128 MiB | 0.021 s (0.020–0.022) |
| Write 64 MiB file (16,384 blocks, one transaction) | 1.03 s, 61.9 MiB/s (0.90–1.10 s, 58–71 MiB/s) |
| Read + verify 64 MiB (CRC32C per block) | 1.06 s, 60.7 MiB/s (0.90–1.16 s, 55–72 MiB/s) |
| `fsck` 64 MiB image | 0.695 s (0.689–0.718) |
| Create + write 10,000 files (512 B each, batch 256) | 4.91 s, 2,038 files/s (4.55–5.74 s, 1,742–2,196 files/s) |
| `readdir` 10,000 entries | 1.32 s (1.17–1.58) |
| `fsck` 10k-file image | 0.644 s (0.468–0.721) |
| 64 MiB image size | 134,217,728 B logical, ≈67.3 MB allocated (`du`) |
| 10k-file image size | 134,217,728 B logical, ≈50.6 MB allocated (`du`) |

The table reports the median of three host runs; the range is in parentheses.
The 64 MiB write includes the CLI process, image mount/load and commit; the read
includes reader startup and CRC verification of every block.

A later warm-cache run of the same release binaries measured 0.43 s
(150 MiB/s) for the 64 MiB write, 0.45 s (142 MiB/s) read+verify, 0.27 s fsck
and 2.48 s (4,031 files/s) for the 10k-file create+write workload.

Across all host runs collected during development (including cold- and
warm-cache runs), the observed ranges were: 64 MiB write 0.43–1.10 s, 64 MiB
read+verify 0.45–1.16 s, 64 MiB fsck 0.27–0.83 s, 10k-file create+write
2.48–6.40 s, 10k readdir 0.79–2.09 s and 10k fsck 0.26–0.83 s. Host state
dominates; no kernel or hardware claim is made.

A separate `verify` pass (the writer's `verify` command) reads and
CRC-checks all 10,000 written data blocks in one process; a later run measured
0.43 s for that pass.

The 64 MiB file content was verified by `ffs2-read cat` (which checks every
packed checksum) with SHA-256
`601fc533f64b11042a9ae821c272064871306a99496652afb5758c8979d8834d`.

## 8. Honest scope and known limits

* **Host tools are still the reference.** The kernel M1 write path covers
  write/truncate/create/mkdir/rename/unlink/rmdir; reflink, link, symlink,
  fallocate and snapshot remain host-tool-only or format-reserved.
* **Snapshots are not implemented.** The `snapshot` command returns
  `EOPNOTSUPP`; snapshot records, generation-pinned GC and rollback remain
  format-reserved. `oldest_live_gen` is written but no snapshot can pin it.
* **Reflink is minimal but real:** shared data extents and refcounts, COW on
  write, refcount-aware free. There is no reflink of metadata or directories.
* **No permissions/xattrs/ACLs/quotas.** Inode fields are reserved; the writer
  writes uid/gid 0, zero timestamps and no xattrs.
* **B-tree deletion removes empty nodes; it does not rebalance/merge
  underfull nodes.** The tree stays valid and fsck-clean; a long alternating
  insert/delete pattern can leave sparse nodes until they become empty.
* **Checksums are CRC32C**, not cryptographic. Data checksums are per 4 KiB
  block; inline data is covered by the inode checksum.
* **Repair is bounded.** `fsck.ffs2 --repair` repairs derived metadata
  (superblock pairs, free/refcount trees, redundant checksums, orphan extents,
  inode/directory derivation) on an atomic host image copy.  The writer also
  has `--repair-ring` and `repair-refcounts`.  There is no general lost+found
  repair pass, data reconstruction or kernel repair.
* **Host writer is single-threaded and not a POSIX syscall implementation.**
  The CLI returns POSIX-shaped errors (`ENOSPC`, `EEXIST`, `ENOTEMPTY`, ...),
  but there is no permission model, open-file table, page cache, mmap or
  writeback.
* **Performance is host-only.** No IOPS or throughput claim is made for the
  kernel's polled ATA/AHCI/NVMe path or a future kernel FFS2 mount.
* **Metadata reserve is a floor, not a reservation ledger.** Data allocation
  respects it; a pathological metadata-only workload can consume it. The
  fill tests verify the intended ENOSPC behaviour, not a hard per-group quota.
