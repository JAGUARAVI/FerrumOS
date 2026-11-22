# FerrumOS filesystems, block layer and mount table

Status: **implemented and tested** for the in-memory root, FerrumFS and FAT32;
AHCI and NVMe are wired through the same block layer.  This document describes
what exists, what does not, and which errors are deliberate.

FerrumOS is **not** POSIX and its filesystems are **not crash-consistent**.
There is no journal, no fsck in the kernel, no permissions model, no hard
links or symlinks, and no quota support.  The only durability guarantee is
that a successful mutating call has written the affected FAT/inode/directory
metadata and issued a device flush before returning.

Merged into the main tree from workstream A14 on 2026-11-21; the mount, FAT32,
block and adapter files are shared with the current kernel.  K-01/K-02/K-03/
K-04/K-12 security fixes, the compressed-initrd VFS entry point, the native
vDSO and the 64 GiB PMM/vmm work are preserved.

## Layer diagram

```text
 user shell / native syscalls / Linux ABI
               |
               v
        kernel/src/vfs.rs        namespace, node cache, path normalization
               |
               v
        kernel/src/mount.rs      mount table, filesystem-instance dispatch
          /          \
   ferrumfs.rs     fat32.rs     on-disk formats
          \          /
        kernel/src/block.rs     512-byte sector view + MBR volumes
               |
     +---------+----------+
     |         |          |
   ata.rs    ahci.rs    nvme.rs
```

`kernel/src/diskfs.rs` is only a compatibility facade for the historical
`dls`/`dcat`/`dwrite`/`dmkdir`/`drm` shell commands.  It routes them through
the VFS, so the old commands and `ls`/`cat` see the same tree.

## Block layer (`kernel/src/block.rs`)

* Uniform API: `read_sectors(volume, lba, count, buf)`, `write_sectors(...)`,
  `flush(volume)`, and `read_bytes(...)` for non-sector-aligned headers.
* Devices: all four legacy IDE positions (`ata0m`, `ata0s`, `ata1m`,
  `ata1s`), every AHCI port that reported a disk (`ahci0`, `ahci1`, ...), and
  NVMe namespace 1 (`nvme0`).  AHCI/NVMe disks are initialised by their
  existing drivers before `block::init()`.
* Filesystem mounting requires a 512-byte logical sector.  Devices with a
  larger logical block are listed by `blk` but mounting is refused with
  `Unsupported`; this keeps both on-disk formats unambiguous.
* NVMe DMA cannot read the high-half kernel stack, so single-sector NVMe
  transfers use a 64-byte-aligned heap bounce buffer.
* MBR scan: sector 0 must end in `55 AA` and a partition entry must have a
  nonzero type, a nonzero extent, and lie wholly inside the device.  A FAT
  boot sector also ends in `55 AA`, so the partition-table test is stricter
  than the signature alone.
* Partition types recognised by auto-mount and reporting: `0x99` FerrumFS,
  `0xEF` FAT/ESP, `0x83` Linux (reported, not mounted).  A disk with no MBR
  exposes its whole extent as partition 0, which is how a raw `mkfs.py` or
  `mkfs.vfat` image is mounted.
* Old ATA controllers expose only LBA28 here; requests beyond the probed
  device size or `0x0FFF_FFFF` return `OutOfRange`.

## Mount table (`kernel/src/mount.rs`)

* Eight fixed entries, index 0 is the in-memory root (`memfs` at `/`).
  The table itself is allocated from the kernel heap at `mount::init`; it does
  not consume `.bss` below the 4 MiB ceiling.
* Each entry stores: mount point, source string, filesystem kind, read/write
  flag, block device and partition extent, open-reference count, the VFS node
  that hosts the mount point, the underlying host filesystem object identity,
  and the mounted filesystem instance.
* **Longest-prefix resolution.**  `/disk/docs` selects `/disk`, while
  `/mnt/fs2` selects the second FerrumFS even though `/mnt` is in the memory
  root.  The root mount is the fallback.
* **Identity.**  A volume (device + start LBA + sector count) can be mounted
  at most once; mounting the same image twice returns `EBUSY`.  Mounting on
  an already-used mount point returns `EEXIST`.
* **Rollback.**  A mount only publishes its table entry after the filesystem
  probe succeeds.  `vfs::mount_volume` auto-creates a missing mount-point
  directory and removes it again if the mount fails, so a rejected mount
  leaves neither a table entry nor a stray directory.
* **umount.**  Returns `EBUSY` when any native file descriptor is open on the
  mount, when a mount is nested below it, or when its root directory is not
  empty.  A read-only mount is not synced during removal (it has no dirty
  state); read/write mounts sync before the entry is dropped.  A sync failure
  keeps the mount live.
* **Mounting over a directory** requires the directory to be empty.  A mount
  point inside another filesystem is allowed and the host directory identity
  is restored on unmount.

### Path rules

`vfs.rs` normalizes a path once, before lookup: empty components and `.` are
dropped, `..` pops the previous component, and `..` at `/` is rejected with
`EINVAL` rather than silently clamping.  Filesystem drivers receive only one
component at a time and never receive `..`, so they cannot be walked above
their own root.  A path of exactly a mount point resolves to that
filesystem's root node.

### Node cache

`Node` handles are a cache, not inodes.  The 1024-node array (~112 KiB) is a
heap allocation, so it does not shrink the kernel's boot-stack budget.  Memory
nodes have `mount_id == 0`.
Mounted nodes carry `(mount_id, file_id)`, where the file id is a FerrumFS
inode or a FAT directory-entry location.  Lookup first checks the cache by
this pair, so inode 7 on `/disk` and inode 7 on `/mnt/fs2` are different
nodes.  Directories are expanded lazily through `first_child`; entries are
kept in name order as returned by the filesystem (not sorted by the VFS).

## Native ABI additions

| number | name | arguments (rdi, rsi, rdx, r10, r8) | returns |
|---|---|---|---|
| 39 | `SYS_MOUNT` | source ptr/len, target ptr/len, flags | 0 or `-errno` |
| 40 | `SYS_UMOUNT` | target ptr/len | 0 or `-errno` |
| 41 | `SYS_MOUNTS` | `MountInfo` array ptr, max entries | count or `-errno` |

`flags & 1` selects read-only; other bits are rejected with `EINVAL`.  The
source syntax is `ata0m`, `ata0s`, `ata1m`, `ata1s`, `ahciN`, or `nvme0`,
optionally followed by `:N` for MBR or GPT partition N (`:0` means the whole
disk).  GPT uses the protective MBR and validates both header and entry CRCs;
a torn primary header falls back to the backup GPT at the last LBA.
Without a suffix the first recognised filesystem partition is chosen, then
the first partition, then the whole disk.  `user/userlib.rs` provides
`mount`, `umount`, `mounts` and the matching `MountInfo` layout.

`MountInfo` is 112 bytes: point[64], source[24], kind (0 memfs, 1 FerrumFS,
2 FAT32), rw, two pad bytes, refs, free_bytes, total_bytes.

Errno values used by the native filesystem path (Linux numbering):
`EPERM`-style gaps are unused; notable values are `ENOENT=-2`, `EIO=-5`,
`EBUSY=-16`, `EEXIST=-17`, `ENODEV=-19`, `ENOTDIR=-20`, `EISDIR=-21`,
`ENOSPC=-28`, `EROFS=-30`, `ENAMETOOLONG=-36`, `ENOTEMPTY=-39`, and
`EOPNOTSUPP=-95`.

## Shell commands

```text
mount                                   list mounts
mounts                                  list mounts
mount <source> <dir> [ro] [-t fat32|ferrumfs]
umount <dir>                            EBUSY when open/non-empty
blk                                     block devices and MBR volumes
disk                                    FerrumFS status for /disk
dls|dcat|dwrite|dmkdir|drm <path>       /disk-relative compatibility commands
```

At boot `vfs::mount_boot` probes the type-`0x99` data partition and
auto-mounts FerrumFS2 (the normal build) or FerrumFS1 at `/disk` read/write and the FAT32 ESP (type `0xEF`) at `/esp` read-only.  The
ESP is mounted through AHCI on q35 and through ATA PIO on i440fx (`-M pc`).

## FerrumFS

`kernel/src/ferrumfs.rs` is unchanged in format.  It provides a singleton-free
generic `Fs<D>` over the 4096-byte block trait, direct + single-indirect +
double-indirect maps (256 MiB per-file cap), 4096 inodes, and a directory
entry format with `.`/`..`.  The mount layer instantiates it over a
`VolumeDevice`; the old global `/disk` singleton is gone.  FerrumFS1 remains
available as an explicitly mounted format and as the `build/ferrumfs.img`
fixture used by `hostfs`; it is no longer the default `/disk`.

## FerrumFS2 (`kernel/src/ffs2.rs` + `ffs2_rw/`)

FerrumFS2 is the default data filesystem: 4 KiB blocks, checksummed COW
metadata, extents, inline files, `u64` inode sizes, directory B-trees,
refcounts, packed data checksums and persistent snapshots.  The VFS uses
`u64` sizes/offsets, so there is no 256 MiB per-file ceiling; the practical
bound is free space plus the writable-mount metadata caps.  See
[FFS2_DEFAULT.md](FFS2_DEFAULT.md) and [FFS2_KERNEL.md](FFS2_KERNEL.md).

Not implemented: journaling, crash consistency, fsck, permissions beyond the
stored mode word, hard links, symlinks, quotas, live resize.

## FAT32 (`kernel/src/fat32.rs`)

Read/write driver for FAT32 with VFAT long names:

* BPB validation: signature `55 AA`, 512-byte sectors, power-of-two cluster
  size, nonzero reserved/FAT geometry, FAT32 root cluster, the FAT32 minimum
  cluster count (65,525), FAT capacity for all clusters, and total size within
  the volume.  FAT12/FAT16 are rejected as `Unsupported`.
* FSInfo primary sector is validated (signature triple).  Free-cluster and
  next-free hints are kept live and written to both the primary and backup
  FSInfo when the geometry provides a backup.  If FSInfo is invalid the
  driver recomputes the free count from the FAT.
* Directory entries: 8.3 short names with NT lowercase flags, VFAT LFN runs
  with checksum/sequence validation, volume labels skipped, deleted `0xE5`
  and end `0x00` markers handled.  Lookup is ASCII case-insensitive and also
  accepts the 8.3 alias of a long-named file.
* File operations: read through the cluster chain, create, truncate/write,
  mkdir (with `.` and `..`; `..` of a root child is cluster 0), unlink
  (directories only when empty), free/allocate clusters, and update both FAT
  copies.  A failed write frees its newly allocated chain and leaves the old
  directory entry intact where possible.
* Long-name creation generates a collision-checked `NAME~N.EXT` short alias
  and the LFN run.  The run must fit inside one cluster; larger names return
  `ENAMETOOLONG`.  Non-ASCII names are rejected on create and decoded as `?`
  on read.
* End-of-chain is `>= 0x0FFFFFF8`; free is 0 and bad is `0x0FFFFFF7`.
  Out-of-range, cyclic, or prematurely terminated chains return `Corrupt`.
  Mount walks the complete root chain and validates every root entry, so a
  cyclic root chain or an out-of-range start cluster is rejected before the
  volume becomes visible; read/free/scan loops also stop on self/2-cycles.
* The driver supports same-directory and cross-directory rename, including
  LFN slot growth/shrink, directory `..` updates and non-directory destination
  replacement; it still has no FAT12/16, no exFAT, no UTF-16 names, no
  per-entry `fsync`, and no journal.  `fsck.vfat -n` is the external
  validation used by the tests.

## Host consistency checker

`hostfs --image IMG --check` is a read-only FerrumFS1 validator.  It walks the
directory tree, validates every inode and direct/indirect/double-indirect
block, and compares the referenced inodes and blocks with the on-disk inode
and block bitmaps.  It reports missing allocations, double references,
allocated-but-unreachable inodes, leaked blocks, holes in directories and
out-of-range pointers.  A corrupt root/bitmap that fails mount validation is
reported as a failed check rather than a tool crash.

It is check-only: there is no repair mode, file-data checksum (the format has
none), or journal replay.  `tests/fs/ferrumfs_fsck_test.py` covers a clean
image plus inode-bitmap, out-of-range-pointer, block-bitmap, double-block and
inode-leak corruption.

## Test coverage

`make test-fs` runs the original large-file/persistence tests plus
`tests/fs/mount_fat_test.py`:

1. Boots a temporary BIOS image whose FerrumFS partition is seeded with a
   native `mount_syscall` probe and a host file.
2. Auto-mounts `/disk` (FerrumFS, rw) and `/esp` (FAT32, ro).
3. Attaches a second FerrumFS image (secondary master) and two host-created
   FAT32 images (primary slave for the read-only syscall probe, secondary
   slave for read/write).
4. Mounts four filesystems at once, exercises `mount`/`umount`/`mounts`,
   reads 8.3, LFN and subdirectory files, creates a file, a long-named file,
   and a directory, and checks `EBUSY` for non-empty unmounts and duplicate
   volumes.
5. Runs the native syscall probe: 18 checks including `SYS_MOUNTS`,
   `SYS_MOUNT`, `SYS_UMOUNT`, `EROFS`, duplicate rejection, and mount-point
   rollback.
6. Reboots and reads every FerrumFS/FAT32 file back, then validates the FAT
   image with `fsck.vfat -n`, `mdir`, `mtype`, and extracts the FerrumFS file
   with `hostfs` (which embeds `ferrumfs.rs`).

`tests/fs/ahci_nvme_mount_test.py` boots q35, keeps the boot disk untouched,
and mounts a host FAT32 scratch disk through AHCI (`ahci1`) and, when the
emulated controller initialises, through NVMe (`nvme0`).  `blk` reports the
same devices/volumes.

`tests/fs/fat_negative_test.py` boots q35 with three deliberately broken FAT32
images and proves the kernel rejects them: a cleared `55 AA` signature, a root
cluster beyond the volume, and a cyclic root chain.

## Error summary

| condition | result |
|---|---|
| path `..` above `/` | `EINVAL` |
| name longer than the VFS/FAT limit | `ENAMETOOLONG` |
| mount point missing with no parent | `ENOENT` |
| mount point not a directory | `ENOTDIR` |
| mount point already mounted | `EEXIST` |
| same volume mounted elsewhere | `EBUSY` |
| mount point/root not empty | `EBUSY` |
| unmount of root `memfs` | `EBUSY` |
| unknown block device | `ENODEV` |
| malformed/unsupported filesystem | `EOPNOTSUPP` or `EIO` |
| write on a `ro` mount | `EROFS` |
| disk full | `ENOSPC` |
| directory not empty on unlink | `ENOTEMPTY` |
| cluster chain loop / bad FAT entry | `EIO` (mapped from `Corrupt`) |

## Remaining maturity gaps

* No journal, no ordered metadata writes, no crash consistency; a power loss
  in the middle of a multi-block operation can leak clusters or lose the
  in-progress operation.  FAT32 has duplicate FATs but they are written
  sequentially, so a crash between the copies leaves them divergent.
* No in-kernel fsck.  Do not run FerrumFS or FAT32 images that were not
  cleanly unmounted without an external check.
* No permissions/ownership enforcement, no `chmod`/`chown`, no ACLs.  The
  mode word in FerrumFS is stored and reported but not enforced.
* No symlinks, hard links, special files, sparse files (FAT), quotas,
  extended attributes, case-preserving non-ASCII names, or file locking.
* FerrumFS timestamps are zero in this build; FAT timestamps come from the
  RTC at create/write time and have 2-second resolution.
* VFS node names are capped at 63 bytes even though the on-disk formats allow
  longer; longer FAT LFNs are truncated for cache display.  Path components
  longer than 255 bytes are rejected.
* Open-file tracking is per native `SYS_OPEN` descriptor.  Linux ABI file
  descriptors are not counted, so a Linux task holding a file does not by
  itself make `umount` return `EBUSY`; the mount table's own reference count
  still protects native opens.
* The mount table is fixed at eight entries.  There is no automounter, no
  `/etc/fstab`, no UUID/LABEL lookup, and no partition-table rescan.  Only MBR
  primary partitions are parsed; GPT, extended/logical partitions, and 4Kn
  devices are not supported.
* `ext2` is not implemented.  A raw ext2 volume is detected by the superblock
  magic and reported as unsupported instead of being misidentified.
* Kernel budget: with the node cache and mount table moved to the heap,
  `nm` reports `__stack_top = 0x290000` in this merged tree (kernel
  text/rodata/data plus a 512 KiB boot stack), leaving 1,507,328 bytes
  (1472 KiB) below the `0x400000` link-base limit.  The embedded initrd is the
  compressed FINITRD2/LZ4 container from `kernel/src/initrd.rs`, so the VFS
  decompresses it once at boot and keeps the resulting `&'static [u8]`.  No
  large sector/FAT-chain cache was added; any future write-back cache must
  live on the heap as well.
