# FerrumFS2 host prototype (first increment)

This directory is a host-only FerrumFS2 prototype. It implements the v2
design's smallest testable slice: the byte-level format contract, a `no_std`
core, deterministic mkfs, a read-only reader, a read-only checker, and host
tests. It also contains a **host-only metadata/snapshot layer** (permissions,
xattrs/ACLs, quotas, snapshot records and refcount/GC models), documented in
`METADATA.md` and `SNAPSHOTS.md`. **It does not mount in the FerrumOS kernel and
has no write path.** The metadata layer does not persist its trees; it is
codec/policy/model code for the COW transaction workstream.

Nothing outside `ffs2/` and `tests/ffs2/` is modified. The kernel, Makefile,
README, AGENTS.md and existing tests are untouched.

## What is implemented

| Piece | Status |
|---|---|
| `FORMAT.md` byte-level contract | complete for the original seven-tree increment |
| `ffs2_core` (`no_std`, `core` only, no allocation) | CRC32C, superblock ring, variable-key 4 KiB B-tree, inode/extent/directory/free/checksum/refcount/root codecs, read-only volume view |
| B-tree | insert/get/iterate/`iterate_from`, leaf and internal splits, root growth, cycle detection; delete/merge absent |
| `mkfs.ffs2` | deterministic 4 KiB image, four primary + four backup superblock slots, root tree, root dir, inline file, one 1-block file, empty subdirectory, free tree, refcount tree, packed checksum tree |
| `ffs2-read` | `super`, `ls`, `cat`, `stat`, `extents`, `tree`, `hash`; verifies data checksums |
| `fsck.ffs2 --check` | all superblock slots, tree CRC/structure/cycles/duplicates, inode/extent/directory/free/refcount/checksum consistency; fail-fast, no repair |
| Metadata layer (host model) | inode POSIX metadata, DAC/sticky/immutable/append-only policy, relatime, xattr keys, Linux POSIX ACL encoding/evaluation/inheritance, quota bytes/inodes/grace accounting, orphan value, optional-tree read-only view |
| Snapshot layer (host model) | 320-byte snapshot record, O(1) capture, catalog/list, resumable delete state, read-only snapshot view, refcount sharing model, generation-pinned GC plan |
| Tests | `cargo test` in core (25 Rust tests), independent Python superblock/CRC probe, determinism, reader round-trip, corruption matrix (21 Python checks) |

The metadata/snapshot modules are additive and merge-friendly: the existing
`Volume`, `ffs2-read` and `fsck.ffs2` paths still refuse the optional trees.
`metadata::MetadataRoots`/`MetadataView` is the opt-in read-only loader for
trees 4, 8, 9 and 10. See `METADATA.md` for the feature matrix and
`SNAPSHOTS.md` for the snapshot/refcount/GC model.

The core crate is `#![no_std]` and `#![forbid(unsafe_code)]`; it has no
dependencies and never uses the heap. The optional `std` feature only adds a
`std::fs::File` block device for host tools.

## What is deliberately not implemented

No kernel mount, VFS/block-layer integration, write transaction/COW commit,
B-tree delete/merge, directory mutation, rename, orphan cleanup, persistent
snapshots/reflink, compression, encryption, repair, scrub or TRIM. The
metadata layer *encodes and evaluates* xattrs/ACLs/quotas/snapshot records, but
mkfs does not create those trees, the reader/fsck do not persist or validate
them, and there are no xattr/ACL/quota/snapshot syscalls. Refcounts are
initialized to 1 and validated; the refcount sharing and COW operations are an
in-memory model, not a tree mutation path. No crash-consistency claim is made
for this increment: there is no commit path, only the documented ring protocol.

## Build

```sh
export PATH=$HOME/.cargo/bin:$PATH
# from the repository root
cargo build --release --manifest-path ffs2/Cargo.toml
```

This builds:

* `ffs2/target/release/ffs2-mkfs`
* `ffs2/target/release/ffs2-read`
* `ffs2/target/release/ffs2-fsck`

The wrappers with the user-facing names are `ffs2/bin/mkfs.ffs2`,
`ffs2/bin/ffs2-read`, `ffs2/bin/fsck.ffs2` and simply `exec` the Cargo
binaries. They require a prior release build.

## Deterministic mkfs

```sh
ffs2/bin/mkfs.ffs2 \
  --size-mb 32 \
  --label probe \
  --uuid 00112233-4455-6677-8899-aabbccddeeff \
  --out /tmp/ffs2.img
```

Output from this workspace:

```text
mkfs.ffs2: image /tmp/ffs2.img
mkfs.ffs2: size 32 MiB, 8192 blocks of 4096 bytes
mkfs.ffs2: uuid 00112233-4455-6677-8899-aabbccddeeff
mkfs.ffs2: label "probe"
mkfs.ffs2: format 2 generation 4, sequences 0..3 (primary + backup)
mkfs.ffs2: roots root=8 inode=9 extent=10 dir=11 free=12 refcount=13 checksum=14 data=15
mkfs.ffs2: fixtures hello.txt (inline 18 B), data.bin (1 block), sub/ (empty)
mkfs.ffs2: done
```

The file is exactly 33554432 bytes / 8192 blocks. Two runs with identical
arguments are byte-identical:

```text
110c72b18b16e927ccd878e1df3630e3ad6eafa0c6f68a51ed103c671abaa721  /tmp/ffs2.img
```

Without `--uuid`, mkfs derives a stable UUID from `(size_mb, label)`; there is
no randomness or timestamp input. All inode timestamps are 0. `--size-mb` must
be at least 8.

## Reader

```sh
ffs2/bin/ffs2-read --image /tmp/ffs2.img super
ffs2/bin/ffs2-read --image /tmp/ffs2.img ls /
ffs2/bin/ffs2-read --image /tmp/ffs2.img cat hello.txt
ffs2/bin/ffs2-read --image /tmp/ffs2.img cat data.bin
ffs2/bin/ffs2-read --image /tmp/ffs2.img stat data.bin
ffs2/bin/ffs2-read --image /tmp/ffs2.img extents data.bin
ffs2/bin/ffs2-read --image /tmp/ffs2.img tree
ffs2/bin/ffs2-read --image /tmp/ffs2.img hash hello.txt
```

`ls` prints `name<TAB>ino<TAB>type<TAB>size`, with `.` and `..` synthesized.
`cat` verifies the packed data checksum (and the single-block extent checksum)
before writing bytes. `super` prints all eight slot CRCs, the selected slot,
geometry, UUID, label, features, seed, roots and flags.

## Checker

```sh
ffs2/bin/fsck.ffs2 --check --image /tmp/ffs2.img
```

Valid image output:

```text
fsck.ffs2: image /tmp/ffs2.img (33554432 bytes, 8192 blocks)
fsck.ffs2: superblock: 8/8 slots valid, selected slot 3 (primary) sequence 3 generation 4
fsck.ffs2: trees: root inode extent directory free checksum refcount (7 tree blocks)
fsck.ffs2: inodes 4, directories 2, extents 1, data blocks 1, free blocks 7920, refcounts 8, checksums 1
fsck.ffs2: clean
```

Exit 0 means clean. Any inconsistency prints `fsck.ffs2: ERROR: ...` with
tree/block/inode context and exits 1. There is no repair mode.

## Tests

```sh
cd ffs2/core && cargo test
```

or the full host suite:

```sh
# from the repository root
tests/ffs2/run.sh
```

`tests/ffs2/run.sh` runs:

1. `cargo test` for the core: 25 Rust tests total (2 CRC unit tests, 12
   original core tests, 11 metadata/snapshot tests). The original 12 cover CRC,
   superblock, key ordering, hash vector, codecs, node CRC, B-tree splits with
   600 entries, variable-length directory keys, cycle rejection, ring selection
   and invalid keys. The 11 metadata tests cover inode layout/relatime,
   0755/0644/root/group/sticky permissions, immutable/append-only and ACL
   override, xattr key/namespace/node support, the exact Linux ACL binary
   vector/evaluation/default inheritance, quota bytes+inodes+grace accounting,
   snapshot record layout/CRC/catalog/delete state, refcount split/merge/COW,
   generation-pinned GC, and a read-only in-memory image with live
   xattr/snapshot/quota/refcount trees plus `SnapshotView` lookup.
2. `cargo build --release` for the three host tools.
3. `tests/ffs2/test_ffs2.py`: independent superblock/magic/CRC probe,
   deterministic mkfs SHA-256 equality, reader round-trip, independent
   SipHash-1-3 agreement, and the corruption matrix (bad magic, bad superblock
   CRC, tree cycle, out-of-range extent, duplicate key, directory entry to a
   missing inode, data checksum mismatch, free/metadata overlap, unknown
   incompat feature). The current suite prints 21 PASS checks, unchanged by the
   metadata layer.

The independent probe is `tests/ffs2/probe.py`; it parses the documented
offsets directly and cross-checks the Rust reader's `super` output.

## Reference image layout

See `FORMAT.md` section 12. For the 32 MiB fixture:

* blocks 0..3 primary superblocks; 4..7 reserved; 8 root tree; 9 inode tree;
  10 extent tree; 11 directory tree; 12 free tree; 13 refcount tree;
  14 checksum tree; 15 data; 16..7935 free; 7936..8191 the final 1 MiB
  reserve containing backup slots 8188..8191.
* Inodes: 1 root dir, 2 `hello.txt` (inline 18 bytes), 3 `data.bin`
  (4096 bytes), 4 `sub/` (empty dir).
* `data.bin` content is `byte[i] = (i*31 + 7) & 0xff`; its SHA-256 is
  `d41d438c379110c7f7b2c561b1f04f26c1b4549110791f8e022f48974280c13e`.

## Metadata and snapshot layer

`METADATA.md` and `SNAPSHOTS.md` define the host-only extensions:

* `ffs2_core::posix` / `perm`: mode/uid/gid/project_id accessors, nanosecond
  timestamps, relatime, DAC/sticky/immutable/append-only checks, setgid
  inheritance.
* `ffs2_core::xattr` / `acl`: tree-4 keys and namespaces, Linux version-2
  POSIX ACL encoding, evaluation and default ACL inheritance.
* `ffs2_core::quota`: 64-byte quota records and pure byte/inode/grace
  accounting with a `QuotaStore` interface.
* `ffs2_core::snapshot` / `refshare` / `gc`: 320-byte snapshot records, O(1)
  capture, catalog/list, resumable delete state, read-only snapshot view,
  reflink/COW refcount ranges and generation-pinned GC plans.
* `ffs2_core::metadata`: opt-in read-only loader/view for trees 4, 8, 9, 10.

The existing volume/fsck paths deliberately do not read those trees, so the
21-check Python suite and reference image stay byte-identical. These modules do
**not** claim a mounted snapshot, a reflink syscall, quota enforcement in the
allocator, or ACL/xattr persistence. The write/COW agent owns commit order,
tree mutation, refcount-tree persistence and crash testing.

## Next milestone

The design's phase 1 host core and the metadata/snapshot codecs/models end
here. The next host milestone is a model-based write/COW transaction layer on
top of `ffs2_core` (allocate data + checksum items, COW metadata bottom-up,
write the next superblock slot, then free old blocks) plus a
`CrashBlockDevice` and deterministic crash replay. That layer must consume the
quota hooks, snapshot capture, refcount and GC interfaces documented here.
Kernel work still waits on the VFS/block-layer prerequisites and the initrd
size budget; none of that is claimed.
