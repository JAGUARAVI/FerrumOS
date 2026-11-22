# FerrumFS2 kernel mount and COW write path (A32 + M1)

Status: **read-only mount and kernel read-write M1 implemented and tested**.
The kernel can mount a host-created FFS2 image read-only or read-write, replace
and offset-write file data, truncate, create files, mkdir, rename files and
directories, unlink and rmdir empty directories through the VFS.  Every mutation is one COW transaction with
data/metadata/superblock barriers; power-cut tests produce only the old or the
new committed generation.

Still absent: snapshots, permissions/ACLs/xattrs/quotas, hard links, symlinks,
fallocate, mmap/page cache, fsck repair, orphan cleanup, and offsets or sizes
above the VFS `u32` limit.  A write mount refuses a volume it cannot
validate; it never downgrades silently to read-only.

## What is in the kernel

| Layer | Location | Notes |
|-------|----------|-------|
| Format core | `ffs2/core/src/*.rs` | Shared with host tools; `#![no_std]`, no allocation, no third-party crates |
| Kernel wrapper | `kernel/ffs2_core/` | Thin crate that `#[path]`-includes the core modules; host-only `host`/`mem` modules are excluded |
| Read/VFS glue | `kernel/src/ffs2.rs` | 4 KiB block adapter, mount validation, stat/lookup/readdir/extent+inline reads, mutation entry points |
| COW write engine | `kernel/src/ffs2_rw/` | Free-space map, path-copy B-trees, writable state load, operations, commit, strict ring |
| Mount table | `kernel/src/mount.rs` | `FsKind::FerrumFs2`, `FsImpl::Ffs2`, per-mount rw flag, `write_file`/`write_file_at`/`truncate_file`/`create_entry`/`remove_entry`/`rename` |
| Shell | `kernel/src/shell.rs` | `mount ... -t ffs2`, `ffs2write`, `ffs2trunc`, `ffs2stat`, `ffs2crash` test hook |
| Tests | `tests/fs/ffs2_mount_test.py`, `tests/fs/ffs2_rw_test.py` | A32 read-only matrix; M1 write + host cross-check + power-cut matrix |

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
   range, required tree presence; unknown tree ids are refused.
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
  rebuilt as `block -> count` and must equal the refcount tree exactly;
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
* The checksum, free, refcount and root trees are rebuilt from their item maps
  every commit.  The free/refcount node reservation is iterated to a fixed
  point, and `TreeShape` computes the exact node count before a block is
  reserved, so reservations and written nodes match.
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

The kernel logs one line per commit, for example:

```text
ffs2: commit gen=10 seq=9 slot=1 +meta=6 -freed=7 free=16108 ms=0
```

(`+meta` is newly allocated metadata blocks, `-freed` is the size of the
deferred-free set realized by this commit, `ms` is TSC-measured.)

The VFS calls one transaction per mutation.  A failed operation before commit
is discarded by reloading the published state; an I/O failure during commit
marks the mount write-failed and refuses further writes until remount.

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
```

Use `mount ffs2 ata1s /mnt/ffs2 ro` for a read-only mount; every mutation then
returns `EROFS`.  `mount ... -t ffs2` is the A14 option form.

## Tests

```sh
make test-ffs2       # read-only matrix + kernel read-write/crash test
make test-ffs2-rw    # only the write/crash test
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

`tests/fs/ffs2_rw_test.py` covers offset-0 replace, mid-extent offset writes,
truncate grow/shrink/shrink-to-inline, create, mkdir, file and directory
rename (including across parents), unlink, rmdir (including `ENOTEMPTY`),
remount, read-only immutability, a `FLAG_READ_ONLY` image whose
rw mount must return `EROFS` while an explicit ro mount reads, the five crash
stages, strict fsck after each image, exact host read-back, and host
`ffs2-write` acceptance.

Evidence (2026-11-22, TCG, no KVM):

* `make test`: 12/12 BIOS and 12/12 UEFI.
* `make test-ffs2`: read-only matrix 7/7 PASS; read-write/crash 16/16 PASS.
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
* Kernel bounds: `__kernel_start = 0x01000000`, `__kernel_end = 0x01195000`,
  `__stack_top = 0x01215000` (2.09 MiB above the base, far below the 64 MiB
  image+stack bound; `kernel.bin` 1,504,704 bytes).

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

* **Snapshots** are format-reserved; `oldest_live_gen` is written but no
  snapshot can pin a generation.
* **Permissions/ACLs/xattrs/quotas** are not enforced or written; uid/gid are
  zero, mode bits come from create.
* **No hard link, symlink, fallocate, mmap/page cache, direct I/O or
  readahead.** Rename is implemented for FFS2; the shared VFS rename path
  removes a non-directory destination before calling the filesystem, so
  replacement is not atomic across that edge. Hard links and symlinks present
  in a host image are readable, but the kernel write path refuses inode types
  it cannot maintain.
* **No kernel fsck/repair.** The host `fsck.ffs2 --check` remains the deep
  checker; only the superblock ring (host tool) and refcount reconstruction
  (host tool) have repair commands.
* **VFS limits:** names 64 bytes, file size/offset `u32`, 1024 cached nodes.
  FFS2 itself allows 255-byte names and `u64` sizes.
* **Writable-mount caps:** images whose metadata exceeds the caps in
  `kernel/src/ffs2_rw/mod.rs` mount read-only only.
* **Block layer:** whole 4 KiB blocks; polled ATA/AHCI/NVMe/USB drivers; FFS2
  commits are serialized by the global mount lock.  No discard forwarding
  beyond the `BlockDevice` default.
* FFS2 is not auto-mounted at boot.  Unmounting a non-empty mount point
  returns `EBUSY` due to the shared VFS policy.
* FFS2 remains unjournaled; crash safety comes from COW metadata and the
  superblock ring, not intent logging.
