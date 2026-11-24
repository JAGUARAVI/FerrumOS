# A14 filesystem merge: conflict log and evidence

**Historical note:** this merge log predates the removal of the FerrumFS1
format.  FerrumFS1 references below are archived history; FFS2 is now the only
on-disk data format.

Source: `/tmp/ferrum-a14` (tested mount table, FAT32, block layer, ATA/AHCI/NVMe
adapters, syscalls 39-41, shell commands and tests).
Target: `/tmp/ferrum-a29`, a copy of main with A12 native Boa, A16/A28 FFS2 host
core, A17 vDSO, A19 64 GiB memory, A20 compressed initrd and the K-01/K-02/
K-03/K-04/K-12 security fixes.

Baseline commit: `c53f215` (`baseline: main FerrumOS tree before A14 filesystem
merge`).  The A14 snapshot is on branch `a14-merge` as commit `7787be4`.
The merge was done file by file (manual three-way against the baseline), then
committed with the A14 branch as second parent.

## Deliberate resolutions

| File | A14 side | Main side that was kept | Resolution |
|---|---|---|---|
| `kernel/src/vfs.rs` | mount-aware rewrite, heap node cache | `crate::initrd::image()` (A20 FINITRD2/LZ4), 1024 nodes, tooling for `/disk` | Kept the mount-aware rewrite and 1024-node heap cache; replaced A14's `include_bytes!(initrd.img)` with `crate::initrd::image()`, so both v1 and compressed v2 archives work.  `mount_disk()` remains only as a compatibility shim; `diskfs` is now a VFS facade. |
| `kernel/src/main.rs` | `block`/`fat32`/`mount` modules and `diskfs::init()` | A19 PMM/vmm init + stats, A20 `initrd::stats()` log, USB/NVMe/AHCI order | Kept the A19/A20 boot sequence and logs; added the three modules and the `diskfs::init()` auto-mount call after `nvme::init()`/`ahci::init()`. |
| `kernel/src/shell.rs` | `mount`/`umount`/`mounts`/`blk`, help text | A12 quote tokenizer, USB/NVMe/AHCI commands, `memtest`, `free` with high memory | Kept the main command set and tokenizer; added the four commands, `mount_cmd`, `print_mounts` and help lines. |
| `kernel/src/syscall.rs` | syscalls 39-41, `MountInfo`, `open_ref`/`release_ref`, Linux-numbered fs errors | A17 `dispatch_native`, v2 `syscall` dispatch, K-03 ABI gates, A13 fd table and `MaybeUninit` scratch buffers | Kept every main path; added 39-41 (`r8` flags), mount refs on `SYS_OPEN`/`SYS_CLOSE`, and `mount::errno` for `mkdir`/`unlink`/`write_file` so `EROFS`/`EBUSY` are reported correctly.  Native `SYS_OPEN` remains path-in-rdi/len-in-rsi. |
| `user/userlib.rs` | mount/umount/mounts wrappers and `MountInfo` | ABI v2 wrappers, vDSO fast paths, existing errno set | Appended the mount API; left the v2 entry points and vDSO accessors untouched. |
| `Makefile` | `test-fs-ahci` and the three FS suites | Boa/JS/DOM/native targets | Kept all main targets; added the mount/FAT32, AHCI/NVMe and negative-FAT32 suites to `test-fs` plus a `test-fs-ahci` shortcut. |
| `kernel/src/ferrumfs.rs` | `lookup_child`/`is_empty_dir` | FFS1 double-indirect and the current on-disk format | Only the two generic helpers were added.  The format code is byte-identical to main. |
| `kernel/src/diskfs.rs` | VFS facade | main `/disk` shell commands | Used A14's facade; `disk`/`dls`/`dcat`/`dwrite`/`dmkdir`/`drm` now route through the mount table. |
| `ata.rs`, `ahci.rs`, `nvme.rs` | four IDE positions, block-layer adapters | main drivers | Took the additive A14 changes (secondary-channel probe, sector adapters, NVMe accessors); no main driver behavior was removed. |
| `block.rs`, `fat32.rs`, `mount.rs`, `docs/FILESYSTEM.md` | new files | — | Added. |
| `tests/fs/*` | mount/FAT32/AHCI/negative suites, 180 s boot timeouts | current 8 MiB large-file test, reboot test, hostfs extraction | Kept the main large-file and persistence tests; added the new suites and the longer timeout.  A14's `large_reader.rs` was **not** used: it calls `SYS_OPEN` with the pre-fix `rsi/rdx` argument order and would fail on the current dispatcher. |
| `linux.rs`, `isr.s`, `idt.rs`, `pmm.rs`, `vmm.rs`, `user.rs`, `virtio_input.rs`, `sched.rs` | older variants | current security and A17/A19 work | **Not merged.**  A14 predates K-01 `user_pa` USER checks, the FMASK SMAP bit, the current `int 0x80` entry, the vDSO and the 64 GiB PMM/vmm.  A14's extra sched change (8-fd table) was rejected; only the fd-cleanup fix below touches `sched.rs`. |

## Latent main-tree bugs found by the merge verification

1. **vDSO address mismatch.**  `kernel/src/user.rs` maps `USER_VDSO_BASE =
   USER_BASE + 64 MiB - 4 KiB`, but `user/userlib.rs` read
   `USER_BASE + 16 MiB`.  `apitest` page-faulted at the first `getpid()`.
   The userlib constant and `docs/SYSCALL_ABI.md` were corrected to the
   kernel's 64 MiB - 4 KiB layout.
2. **Redirected stdout pipe leaked.**  `sched::close_task_fds()` started at fd
   3, but `sys_spawn` installs the child's stdout pipe in fds 1 and 2.  A
   parent reading the pipe never saw EOF.  The scan now starts at fd 0;
   console fds remain implicit (`used == false`).

Both fixes are outside A14's filesystem code but were required for the
existing test suite to pass; they do not change the merged mount ABI.

## Verification (exact results)

- `make`: PASS; kernel image 957,352 bytes; BIOS and UEFI 512 MiB images built.
- `nm`: `__stack_top = 0x290000`; margin to `0x400000` is `0x170000` =
  1,507,328 bytes = 1472 KiB.
- `make test`: BIOS 12 passed / 0 failed; UEFI 12 passed / 0 failed.
- `make test-fs`: hostfs large-file/reboot PASS; mount/FAT32
  `MOUNTTEST 18 passed, 0 failed` and `RESULT: PASS`; AHCI/NVMe scratch mounts
  PASS with unchanged boot-disk sha256; negative FAT32 PASS.
- `make test-linux`: 6/6 PASS.
- `make test-threads`: 7/7 PASS.
- `make test-browser`: 28 PASS, 0 FAIL, `RESULT: PASS`.
- `make test-nativejs`: PASS (M0/M1/M2).
- `make test-dom`: DOM PASS and browser render PASS.

Raw logs are under `build/` (`test-bios.log`, `test-uefi.log`, `fs-*.log`,
`linux-abi.log`, `linux-threads.log`, `browser-test.log`) and the copies of the
merge-run logs under `build/merge-logs/`.
