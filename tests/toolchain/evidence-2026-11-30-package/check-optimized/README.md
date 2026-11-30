# `pkg check` read-path attempt — still blocked (not a PASS)

This directory records the `gcc-ddcb` attempt to make the full installed-tree
`run /bin/pkg check` finish on local TCG.  The package install and the
compile/run matrix are in `../install-compile/`; **this check is not a PASS**.

## Source under test

* Branch `gcc-ddcb`, kernel commit `78c471c4` ("ffs2: bound per-file tree
  scans and batch buffered page fills").
* Boot image `build/toolchain-boot.img` SHA-256
  `69141c1d7b2af71dfca90d8f71f795d4e69fde7c214b7ddc671f1c8a2b3d3c03`.
* `build/kernel.bin` SHA-256
  `fd1e94c3b71e1a9244c558320c1c3f64cf1eace8c42a04c8df67180b020a8230`.
* Data image: a sparse copy of `/dev/shm/rt/data.img` (the 26-package /
  5,296-file split toolchain tree).  Source image SHA-256
  `a0ff540d17419904bf6a8f440ef4165f2e9fd33304cc163b0377a5f91625d257`.
  The working copy after the run is
  `/tmp/opencode/tc-pkg/rt-check2.img`, SHA-256
  `df2b4d2126101766b694cd5118f6d961c08ba0fd1fca17e487583bae49201a58`
  (the guest mounted it rw and wrote metadata; the file tree itself was
  unchanged).

The source changes are table-driven CRC-32C in `user/programs/pkg.rs`
(commit `db4a9fac`), a pruned `btree::iterate_range` for each file's extent
slice and checksum ranges (`ffs2/core/src/btree.rs`,
`kernel/src/ffs2.rs`), and a batched page-cache fill for buffered reads
(`kernel/src/vfs.rs`).  Host `ffs2-core` tests pass, including read-count
assertions for refcount and checksum key ranges.  `make test-ffs2` was
rerun with its exit code preserved: **rc=0**, 80 `PASS` lines and no
failures, including 18/9/53-check suites and the fragmented-tree suite
(`test-ffs2.log`).

## Runs

QEMU (`tools/qemu-slots/qemu-system-x86_64`, TCG, `-m 3072 -smp 1`) booted the
boot image with the installed data image as virtio `vd0`; the probe sent
`mount`, then `run /bin/pkg check`, and waited for the shell prompt.

| Budget | Result | Last marker | Reads at last sample |
|---:|---|---|---|
| 3600 s | timeout, no exit | `run /bin/pkg check` / `run: pid 2 started` | 9.57 GB at 56 min (`rchar=9572164274`, `syscr=4860749`) |
| 5400 s | timeout, no exit | `run /bin/pkg check` / `run: pid 2 started` | 15.46 GB at 91 min (`rchar=15461931802`, `wchar=46088434`, `syscr=7841129`) |

Neither run printed a `pkg:` failure; the command was still reading when the
probe killed QEMU.  The 5400 s run used the pristine data copy and logged no
`ffs2: slow commit`; the 3600 s run on `rt-installed-clean.img` logged
`ffs2: slow commit gen=25282 ... ms=342`.  The installed file payload is
955,165,221 bytes in 5,296 files, so the check reads roughly 10–16× the
payload before the deadline.

## Files

* `pkg-check-5400s.out` — probe output (same final markers as the serial).
* `pkg-check-5400s-serial.log` — QEMU serial log.
* `pkg-check-3600s.out` — earlier 3600 s probe output; its serial path was
  reused by the later probe.
* `image-sha256.txt` — boot/kernel/working-copy/source image hashes.

## What this proves

The installed tree is readable for 15+ GB of sequential reads with no CRC or
I/O error, and the new range/page-fill path passes the FFS2 suites.  It does
**not** prove a completed `pkg check`, and no package PASS is claimed.  A
completion needs either a KVM host, a bulk in-kernel file-CRC verifier, or a
much larger TCG timeout; none was available here (no local `/dev/kvm`; the
remote KVM host was unreachable/key-denied).
