# FerrumFS2 as the default `/disk` filesystem

Status: **default build, mount, large-file and snapshot COW tested**.  The
normal BIOS/UEFI images carry FerrumFS2 in the type-0x99 data partition and
`vfs::mount_boot` auto-mounts it read-write at `/disk`.  FerrumFS1 images in
the same partition are still detected and mounted, and explicit
`mount ... -t ferrumfs` / `-t ffs2` / FAT32 mounts are unchanged.

## Default image and partition layout

| Item | Value |
|---|---|
| Hybrid disk image | `build/ferrum-bios.img` / `build/ferrum-uefi.img`, 512 MiB sparse |
| ESP | 64 MiB FAT32 at LBA 2048 (type 0xEF), `BOOTX64.EFI` + `kernel.bin` |
| Kernel | flat binary at the stage2-declared LBA (relocated past the ESP/data partition when needed) |
| Data partition | type 0x99, LBA 135168 (66 MiB), 786432 sectors = **384 MiB** |
| Data filesystem | FerrumFS2, format version 2, 98304 x 4096-byte blocks |
| Label | `FERRUM` |
| Builder | `tools/mkffs2.py` -> deterministic `ffs2-mkfs` image + `ffs2-write` transaction for `/bin/js` |
| Host read/write/check | `ffs2-read`, `ffs2-write`, `fsck.ffs2` under `ffs2/target/release` |

`make` still produces `build/ferrumfs.img` as a **384 MiB FerrumFS1 fixture**.
`hostfs` (which embeds `kernel/src/ferrumfs.rs`) and the explicit FerrumFS1
tests use that raw image; it is not placed in `build/ferrum-*.img` by default.
Tests that need a FerrumFS1 boot disk rebuild one with
`tools/mkdisk.py --fs build/ferrumfs.img` (`tests/fs/persistence_test.py`,
`links_test.py`, `rename_test.py`, `mount_fat_test.py`, most Linux-ABI tests).

Host inspection of the default FFS2 image:

```sh
make ffs2-inspect
ffs2/bin/ffs2-read --image build/ffs2.img ls /
ffs2/bin/ffs2-read --image build/ffs2.img cat /hello.txt
ffs2/bin/fsck.ffs2 --check --image build/ffs2.img
```

`tests/nativejs/prepare_image.py` detects the partition magic and injects
files with `ffs2-write` for FFS2 images or `hostfs` for FerrumFS1 images, so
`make test-nativejs`, `make test-dom` and `make test-shell` keep working.

## File-size limits

The 256 MiB cap belonged to FerrumFS1's direct + single-indirect +
double-indirect map.  For FFS2:

| Layer | Before | Now |
|---|---|---|
| VFS `Node.size` / `cap` | `u32` | `u64` |
| VFS `read_at` / `mount::read_at` offset | `u32` | `u64` |
| FFS2 inode size | `u64` | `u64` (unchanged) |
| FFS2 extent length | `u32` 4 KiB blocks | `u32` 4 KiB blocks; one extent addresses 16 TiB, larger files use more extents |
| Linux `read`/`write`/`lseek`/`ftruncate`/`fallocate` | `u32`/16 MiB/256 MiB checks | no file-size check; offsets are `u64` |
| Linux write buffering | whole-file read/modify/replace with a 16 MiB cap | direct `mount::write_file_at` -> FFS2 `write_at`; no whole-file kernel buffer |
| FFS2 write chunk | n/a | one syscall's data (the Linux file path accepts up to 8 MiB per `write(2)`) |
| `mmap` file offset | `u32` cast | `u64`; per-map size still capped at 256 MiB (`MMAP_MAX`) |

Remaining non-FFS2 caps, deliberately unchanged:

* **FerrumFS1** still has `MAX_FILE_SIZE = 256 MiB`, a 512-byte block map and
  only 4096 inodes.
* **memfs** (`/tmp`, initrd writes) keeps a 64 MiB per-file heap cap.
* **FAT32** follows its 32-bit file-size/4 GiB format limits.
* **`mmap`** keeps `MMAP_MAX = 256 MiB` per mapping; this is an address-space
  design limit, not a filesystem file-size limit.
* **ELF/proc loading** keeps an 8-16 MiB whole-file read cap because images
  are copied into kernel heap before spawn; regular file I/O does not use it.

The writable FFS2 mount still has bounded metadata caps in
`kernel/src/ffs2_rw/mod.rs` (`MAX_INODES=131072`, `MAX_EXTENTS=524288`,
`MAX_CHECKSUM_BLOCKS=524288`, ...).  A 384 MiB volume with a single 300 MiB
file is far below them.

## Streaming write behaviour

Linux `write(2)` copies at most 8 MiB per call into a transient kernel buffer,
then calls `vfs::write_node_at_result`.  For FFS2 that dispatches directly to
`Fs2::write_at`, which:

1. reads only the partially covered edge blocks (at most two);
2. allocates one physical run for the new data (falling back to per-block
   allocation when the free tree cannot satisfy a run);
3. writes the interior full data blocks as one device-level
   `write_block_range` run (one ATA PIO transfer per up-to-128-sector chunk,
   not one command per 4 KiB block), writes at most two partial edge blocks
   separately, and updates the checksum tree;
4. inserts/merges extents;
5. commits one COW metadata transaction (data barrier, metadata barrier,
   primary+backup superblock).

No kernel allocation is proportional to the file size; each 8 MiB chunk uses
an 8 MiB user-copy buffer plus 4 KiB blocks and extent/checksum entries.
Consequently each `write(2)` is one commit; many tiny writes are durable but
slow.  `make test-largefile` deliberately uses 8 MiB chunks (38 commits for
300 MiB), not 4 KiB writes.

## Test evidence

A 300 MiB file does fit in the default 384 MiB partition (leaving roughly
80 MiB for metadata and COW), but the test deliberately uses a larger sparse
disk so snapshot COW and reclamation have comfortable headroom and so the
volume-size path above the default image is exercised too.

`make test-largefile` builds a **1 GiB sparse** BIOS disk with a **768 MiB**
FFS2 partition (the default 512 MiB image stays small), injects
`tests/fs/largefile.c` with `tools/mkffs2.py`, and runs:

1. boot 1: `/disk` is FerrumFS2; `ffs2stat /disk` records the free count;
2. `linux /disk/bin/largefile write /disk/large.bin 300`: create/truncate,
   stream 300 MiB in 8 MiB chunks, `fsync`, close, reopen and compare every
   byte; prints `LARGEFILE WRITE ok size=314572800 fnv=...`;
3. host extract + `fsck.ffs2 --check`, `ffs2-read stat` and `ffs2-read cat`
   of the written file; SHA-256 must match the deterministic pattern;
4. boot 2: `stat /disk/large.bin` still reports 314572800 bytes, create
   snapshot `big`, then overwrite the first 4 KiB through a `lseek`+`write`
   COW path;
5. host extract + clean fsck; `ffs2-read cat` of the live file matches the
   modified-prefix pattern and `ffs2-read --snapshot big cat` matches the
   original pattern; `ffs2-read snapshots` lists `big`;
6. boot 3: delete snapshot `big`, delete the file, and `ffs2stat` must show
   free blocks back at the pre-write count;
7. host extract + clean fsck, `/large.bin` absent, snapshot absent, free
   blocks equal to the initial count.

Build/structural evidence (this branch):

* `make test` / BIOS: `12 passed, 0 failed, 0 skipped`; UEFI: the same
  12/12, both booting the default FFS2 `/disk` image.
* `make verify` on both hybrid images: `verify: 21 passed, 0 failed` each,
  including `FerrumFS2 superblock magic at LBA 135168`.
* `make test-ffs2`: read-only mount matrix PASS, kernel RW/crash matrix
  `17 PASS, 0 FAIL`, persistent snapshots `53 PASS, 0 FAIL`.
* `make test-fs`: hostfs 8 MiB, FerrumFS1 8 MiB reboot, links (including
  FFS2), multi-FS/FAT32, AHCI/NVMe, FFS2 read-only and negative FAT32 suites
  all `RESULT: PASS`.
* `make test-linux`: 15 ABI PASS lines and 7 IPC PASS lines,
  `RESULT: PASS` both; the ABI includes FFS2 COW timestamp persistence.
* `make ffs2-inspect` on the default 384 MiB image: `magic: FFS2`,
  `version: 2`, `block_size: 4096`, `total_blocks: 98304`, label `FERRUM`,
  and `fsck.ffs2: ... clean`.

Observed large-file result (this branch):

```
FerrumFS2 >256 MiB file + snapshot COW test
  host: 768 MiB FFS2, free=196134 blocks
  host: fsck before boot: fsck.ffs2: clean
  guest: free before write=196134
  guest: WRITE size=314572800 fnv=86781771fbcd0383
  host: fsck after write: fsck.ffs2: clean
  host: ffs2-read stat size=314572800
  host: written sha256=fede8cd67766fb33dbe7e5f390549f875e3eefea4bc8a0aaa152e18ed0c75f25
  guest reboot: stat reports 314572800 bytes
  guest: snapshot create output: ... created id=1 gen=48 name=big
  guest: snapshot big created
  guest: first 4 KiB overwritten (COW)
  guest: free after snapshot+COW=119112
  host: fsck after snapshot/COW: fsck.ffs2: clean
  host: live sha256=8a5a7bd99924c745213153c1053f45d843361313a59198d9468a60a993339e62
  host: snapshot(big) sha256=fede8cd67766fb33dbe7e5f390549f875e3eefea4bc8a0aaa152e18ed0c75f25
  guest: snapshot deleted
  guest: large file deleted
  guest: free after snapshot+file delete=196134
  host: final fsck: fsck.ffs2: clean
  host: /large.bin is gone
  host: no snapshot big
  host: free after delete=196134 (initial 196134)
  PASS 300 MiB streaming write/read/fsync on FFS2
  PASS host fsck + ffs2-read live/snapshot SHA-256
  PASS reboot persistence, snapshot delete, file delete, reclamation
  RESULT: PASS
```

`python3 tests/fs/largefile_test.py` (the command behind `make test-largefile`) completed in 1562.59 s on this host (TCG, no KVM, with other
builds sharing four cores).  The 300 MiB file consumed 76,800 data blocks;
after COW of the first 4 KiB, free space dropped from 196134 to 119112 blocks
(76,800 data blocks + 222 COW/metadata blocks).  Deleting the snapshot and
file returned the count to exactly 196134.

Exact numbers, hashes and command timings are in
`build/fs-ffs2-largefile.log` after a run; the test is not part of
`make test`/`make test-fs` because TCG spends minutes on 300 MiB of I/O.

## Honest gaps

* **No journal and no kernel fsck repair.** FFS2 crash safety is COW metadata,
  refcounts, checksums and the primary/backup superblock ring.  A torn
  superblock slot can be recovered with `fsck.ffs2 --recover` /
  `ffs2-write --repair-ring`; there is no in-kernel repair.
* **Fallocation is sparse.** `ftruncate`/`fallocate(0)` grow the inode size
  without preallocating data blocks; FFS2 has no `EXTENT_UNWRITTEN` prealloc
  path in the kernel writer yet.
* **One transaction per write syscall.** Throughput is bounded by commit
  latency and metadata rebuilds; there is no write-back cache, write
  coalescing or journal batching.  Streaming code should use large writes.
* **mmap** still has the 256 MiB per-map cap and no page cache; file-backed
  mappings are eagerly populated.  They read through `u64` offsets now but are
  not a substitute for demand paging.
* **Snapshot pinning is conservative.** Every block reachable from the
  captured tree is retained; deletion is one mark-and-sweep transaction.
  Rollback, writable snapshots, parent chains and host-side snapshot creation
  are absent.
* **Image sizes.** A 300 MiB file fits in the default 384 MiB partition, but
  the focused test uses a 1 GiB sparse disk with a 768 MiB partition so
  snapshot metadata/COW (and the volume-size path) have comfortable headroom.
  Snapshots share unchanged data; the test's snapshot allocates only new COW
  metadata.
* **Host writer snapshots.** `ffs2-write` refuses snapshot volumes; the host
  reader and fsck can read them.
* **Optional tree 4 (xattrs).** FFS2 remains format version 2; existing
  images (bit-identical mkfs fixture included) mount unchanged.  The first
  xattr commit adds a tree-4 root and `FFX1` value records; `fsck.ffs2`
  validates them.  Values are limited to 2048 bytes.  Access ACLs are enforced
  by the VFS permission path (including directory search) through a per-node
  cache; quotas and LSM labels remain absent (see `docs/FFS2_KERNEL.md`).
