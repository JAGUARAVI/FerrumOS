# FerrumFS2 kernel read-only mount (A32)

Status: **implemented and tested read-only**.  No kernel write path, COW,
snapshots, permissions, fsck/repair, or mmap of FFS2 exists yet.  This document
describes exactly what is wired and what is deliberately absent.

## What is in the kernel

| Layer | Location | Notes |
|-------|----------|-------|
| Format core | `ffs2/core/src/*.rs` | Shared with host tools; `#![no_std]`, no allocation, no third-party crates |
| Kernel wrapper | `kernel/ffs2_core/` | Thin crate that `#[path]`-includes the core modules; host-only `host`/`mem` modules are excluded |
| Kernel glue | `kernel/src/ffs2.rs` | 4 KiB block adapter, mount validation, stat/lookup/readdir/extent+inline reads |
| Mount table | `kernel/src/mount.rs` | `FsKind::FerrumFs2`, `FsImpl::Ffs2`, read-only flag, longest-prefix VFS dispatch |
| Shell | `kernel/src/shell.rs` | `mount ffs2 <source> <target>`, `mount ... -t ffs2`, `stat <path>` |
| Test | `tests/fs/ffs2_mount_test.py` | Real ATA/AHCI/NVMe images, read bytes, EROFS, corrupt-image matrix |

The wrapper is a path dependency in `kernel/Cargo.toml`:

```toml
ffs2_core = { path = "ffs2_core", package = "ferrum-ffs2-core" }
```

It is not a crates.io dependency and does not duplicate the format source.  The
Makefile tracks `ffs2/core/src/*.rs` and `kernel/ffs2_core` as kernel inputs.

## Block adapter

`Ffs2Dev` implements `ffs2_core::BlockDevice` over one A14 `VolumeDevice`:

* `block_count = volume_sectors / 8`; one 4 KiB block is exactly eight
  512-byte sectors at the volume start.
* `read_block` issues one eight-sector transfer and maps the A14 error to
  `IoError` with the Linux-style code (`EIO`, `ERANGE`, `EROFS`, `ENODEV`,
  `EOPNOTSUPP`).
* `write_block` returns `EROFS` when the pinned volume is read-only.  FFS2
  mounts always pin it read-only, so the read path is the only path used.
* `flush` is forwarded but never needed by the current read-only mount.

Source names are the A14 names: `ata0m`, `ata0s`, `ata1m`, `ata1s`, `ahciN`,
`nvme0`, plus the optional `:partition` suffix.  `ata1s:1` resolves the MBR
partition first, then the adapter addresses FFS2 block 0 at that volume LBA.

Non-4K volumes are refused: the volume must contain a whole number of 8-sector
blocks (`EINVAL`), and the superblock itself must declare `block_size = 4096`.

## Mount validation

`Fs2::mount` opens the volume through `ffs2_core::volume::Volume`, then walks all
six required trees once before publishing a mount entry:

1. **Superblock ring** — all four primary and four backup slots are read.
   Selection is the highest valid `sequence`; equal sequences must agree on
   UUID, geometry, generation and root.  Bad magic, version, CRC, geometry and
   unknown incompatible feature bits are rejected, so a torn ring with no valid
   committed slot returns `EIO`.
2. **Root tree and required tree roots** — the core verifies root-node owner,
   generation, level, block range, required tree presence and rejects unknown
   tree ids.
3. **Inode tree** — every record must decode with a valid seeded CRC and pass
   `Inode::validate_local` (type, nlink, inline-size and inline-tail rules).
4. **Extent tree** — keys must decode, values must be 24-byte extents, physical
   ranges must stay below `total_blocks - 256`, and logical ranges must not
   overflow.  Read-time checks additionally require extents to stay inside the
   inode's block count and not overlap.
5. **Directory tree** — keys names are validated by the core (non-empty,
   no NUL/slash, UTF-8, not `.`/`..`), values decode to 16-byte entries with a
   non-zero inode.
6. **Free tree** — every extent must be inside the data area, belong to its
   group, not cross a group boundary, and not overlap another free extent.  The
   sum feeds the read-only mount's free/total report.
7. **Checksum tree** — every covered physical block must be inside the data
   area; data reads require a stored CRC and compare it with
   `crc32c_seeded(volume_seed, block)`.
8. **Refcount tree** — every range must decode and stay inside the data area.

The core B-tree walkers validate node magic, CRCs, item packing, value sizes,
key ordering and cycle freedom at every level.  This mount-time scan is a
**structural validator, not fsck**: it does not cross-check every directory
entry against the inode tree, every refcount against every extent, free-space
accounting against live metadata, or orphan state.  A deep consistency checker
remains future work.

On any failure `mount::create` publishes nothing; `vfs::mount_volume` also
removes an auto-created mount-point directory.  The shell reports `Corrupt`
(EIO), `Invalid` (EINVAL) or `Unsupported`, and the generic panic paths are not
reached.

## Read path

* **Inline files**: `inode.inline_len` bytes are served directly from the
  inode record.
* **Extent files**: the extent tree is filtered by inode on first read and
  cached for the most recent file.  Logical blocks are mapped to physical
  blocks; holes and `EXTENT_UNWRITTEN` extents read as zeros.
* **Data integrity**: each written data block is checked against its packed
  checksum-tree entry; single-block extents additionally check the extent's
  inline CRC.  A missing or mismatched checksum returns `EIO`.
* **Directories**: `readdir` iterates directory keys in `(hash64, name)` order;
  `.`/`..` are synthesized by the VFS and are not returned by FFS2.  `lookup`
  verifies that the directory entry type matches the target inode type.
* **stat**: mode (including type bits), size, allocated blocks, nlink and
  mtime are exposed through the existing `StatInfo`.  FFS2 nanosecond
  timestamps are truncated to seconds for the legacy VFS stat structure.
* **VFS keys**: nodes are keyed by `(mount_id, inode)`, so inode 1 on `/disk`
  and inode 1 on `/mnt/ffs2` remain distinct.  The test mounts two byte-identical
  images on AHCI and NVMe and reads the same inode number from both.

The legacy VFS is still `u32`-sized for file size and read offset, so offsets
above 4 GiB are not addressable even though the on-disk inode size is `u64`.
Directory names longer than the VFS `NAME_MAX` (64 bytes) are truncated by the
node cache; FFS2 itself allows 255 bytes.

## Write semantics

Mount accepts `rw` in the shell but forces `rw = false` for FFS2.  The mount
line and `mounts` show `ro`.  Every mutation entry point in `mount.rs`
(`write_file`, `create_entry`, `remove_entry`) checks the mount flag and returns
`Error::ReadOnly` (`EROFS`) before touching the filesystem.  `touch`, `mkdir`,
`rm` and `write` print `ReadOnly` for an FFS2 mount.

There is no FFS2 write path, no COW commit, no snapshot, no refcount update and
no crash-consistency claim.  The host tools (`ffs2/bin/ffs2-write`) and host
COW/crash tests are unchanged.

## Using it

Build and create a host image:

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
make
cargo build --release --manifest-path ffs2/Cargo.toml
ffs2/bin/mkfs.ffs2 --size-mb 64 --label FFS2KERN --out /tmp/ffs2.img
printf 'create /hello.txt\nwrite /hello.txt 0 16 42\n' \
    | ffs2/bin/ffs2-write --image /tmp/ffs2.img
```

Attach it as a scratch ATA disk and mount it in the guest:

```sh
qemu-system-x86_64 -M pc -m 1024 \
    -drive file=build/ferrum-bios.img,format=raw,if=ide,index=0 \
    -drive file=/tmp/ffs2.img,format=raw,if=ide,index=3 \
    -nic none -nographic
# guest:
mount ffs2 ata1s /mnt/ffs2
ls /mnt/ffs2
cat /mnt/ffs2/hello.txt
stat /mnt/ffs2/hello.txt
```

`mount ffs2 <source> <target>` is the direct form.  The A14 option form also
works: `mount ata1s /mnt/ffs2 -t ffs2`.

## Test

```sh
make test-ffs2
# or the full filesystem regression:
make test-fs
```

`tests/fs/ffs2_mount_test.py` builds a 64 MiB FFS2 image with mkfs + the host
writer, then checks:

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

Current evidence (TCG, `build/fs-ffs2.log`): `RESULT: PASS`.

## Honest gaps

* Read-only only.  No kernel write, COW, snapshot, delete, rename, mkdir,
  unlink, permission/ACL/xattr/quota enforcement or orphan cleanup.
* No kernel fsck or repair.  The mount scan is structural validation; the host
  `ffs2/bin/fsck.ffs2 --check` remains the deep checker.
* No mmap, page cache, readahead, direct I/O or large-file (>4 GiB) reads.
* No symlink traversal or hard-link semantics; non-regular, non-directory
  inodes are reported as `Unsupported` at lookup/stat.
* FFS2 is not auto-mounted at boot.  It is mounted explicitly by the shell or a
  future fstab policy.
* Unmounting a non-empty FFS2 root returns `EBUSY` because the shared VFS
  unmount policy only permits empty roots; this is a VFS policy, not an FFS2
  read error.
* The legacy VFS limits names to 64 bytes and file offsets to 32 bits.
* Only whole 4 KiB blocks are supported (both FFS2 and the adapter).
