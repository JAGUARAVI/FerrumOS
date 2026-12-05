# Split-package install + compile-from-installed evidence

This is the package-install proof for the **split `ferrum-toolchain` package
set** (the runtimes-lane layout: 21 leaf payloads + group/meta/umbrella,
v1 wire with the enlarged 512-entry / 512 MiB resource bounds).  It is not
the one-package `FERRPKG2` artifact in the parent directory; that artifact's
full 1.18 GiB install is still blocked (see the parent README).

## What ran

`tests/toolchain/toolchain_pkg_test.py --no-build --data-image /dev/shm/rt/data.img`
booted a 256 MiB BIOS/ESP image, a **fresh** 2.5 GiB FFS2 data volume and a
raw FFS2 repository image.  It installed every dependency-free payload by
path, then the umbrella through the repository resolver:

```
run /bin/pkg install ferrum-toolchain --repo /repo
pkg: installed ferrum-toolchain-c 1.0.0 (1 files, 144 bytes)
pkg: installed ferrum-toolchain-meta 1.0.0 (21 files, 1343586 bytes)
pkg: installed ferrum-toolchain-node-group 1.0.0 (1 files, 171 bytes)
pkg: installed ferrum-toolchain-python 1.0.0 (1 files, 96 bytes)
pkg: installed ferrum-toolchain-rust 1.0.0 (1 files, 94 bytes)
pkg: installed ferrum-toolchain 1.0.0 (1 files, 229 bytes)
pkg: resolved 6 package(s) from the repository
run: pid 2 exited (0)
```

The 21 leaf installs each exited 0 (timings are in
`../runtimes-install-21-packages.log`): libs-01..04, llvm, native-01..03,
node, nodejs-builtins, python-runtime-01..03, rustc, sysroot-01..05,
binutils.  The installed database has **26 packages / 5,296 files**
(`installed.db`, 399,186 bytes; `packages 026`).

The data image used for the compile checks is preserved as
`/tmp/opencode/tc-pkg/rt-installed-final.img` (2,753,560,576 bytes,
SHA-256 `afa3d3c58e006946b4a2fc8e5cc4967368176eb8152f8fa517a7351552090226`).
The installed FFS2 partition was also extracted and inspected with
`ffs2-read`/`hostfs`; `/tc` contains binutils, rust, python, node, native,
sysroot, lib, wrap, src and `pkg`.

## Compile/run from the installed tree (PASS)

Each command ran in its own guest boot against the installed data image
(no rebuild, no host compiler).  Logs are the runtime-lane serial logs from
`/tmp/opencode/rt-b2/logs`:

| Command | Key marker | Guest seconds |
|---|---|---:|
| `check.sh` | `ferrum-toolchain check OK` (Clang 18.1.3, LLD, GNU as 2.42, rustc 1.100.0, Python 3.12.3, Node v18.19.1) | 496.0 |
| C compile/run | `PKGC OK` (2072-byte structured file, FNV, sorted records) | 669.5 + 15.1 |
| C++17 compile/run | `PKGCXX OK` (STL, exceptions, RTTI) | 1169.8 + 32.3 |
| LLVM IR | `LLVM-OK fib20=6765 sum0..19=10945` via `clang -emit-llvm`/`lli`/`opt`/`llc`/link | 125–532 per stage |
| Python | `PKGPY OK True` (3.12.3, JSON/hashlib/stdlib, extension build) | 87.7 |
| Node | `PKGNODE OK true` (`fs`/http/os, N-API addon, event loop) | 166.9 |
| Rust | `PKGRUST OK` (std HashMap/Vec/threads/fs/math) | 1143.1 + 4.5 |
| native ABI | `NATIVE-BUILD ok sorted=12345 str=native-5` | 599.8 + 0.8 |

An independent probe against a copy of the same installed image also
confirmed `check.sh` (all six versions + `ferrum-toolchain check OK`) and
the Clang C compile; its `pkgc` C run failed only because it overwrote the
pre-existing `/disk/tc/out/pkgc.bin` from the earlier run (see
`our-compile-probe.out`); the runtime-lane fresh-output run above is the
authoritative `PKGC OK`.

## `pkg check` (BLOCKED, not claimed)

The gate's `pkg-check-disk` step has a 3600 s ceiling.  It did not finish:

```
>>> pkg-check-disk: run /bin/pkg check
run: pid 2 started
TOOLCHAIN-PKG: FAIL: pkg-check-disk: non-zero or missing exit
```

The guest was still running `pkg check` (QEMU CPU ~72 %, 71.7 GB read after
one hour, growing) when the 3600 s limit expired; the gate exited 1 after
~4 h 49 m total, with the last marker `run /bin/pkg check` /
`run: pid 2 started`.  The measured cost is the guest CRC-32C pass over the
installed tree; this is the same shared blocker the runtimes lane is
optimizing.  **No package PASS is claimed while `pkg check` is unfinished.**

The `gcc-ddcb` branch already has a table-driven CRC-32C in
`user/programs/pkg.rs` (commit `db4a9fac`) and a 256 KiB payload/check
buffer; a boot image built from this branch is the candidate fix for this
step.  It has not been run against this installed tree, so it is not
evidence yet.

## What is still missing

* A completed `pkg check` (CRC cost) on this installed tree.
* A package-installed GCC compile: the split set above has Clang/LLVM,
  binutils, Python, Node and Rust, but no GCC package.  The branch's
  `ferrum-toolchain-gcc` package is built and host-verified
  (`4478238d…`); its guest install was not completed on TCG.
* A full `FERRPKG2` 1.18 GiB install (parent README).

The BIOS+UEFI compiler matrix on the staged toolchain (including GCC C/C++)
is the separate KVM PASS in `../evidence-2026-11-29-kvm/`.
