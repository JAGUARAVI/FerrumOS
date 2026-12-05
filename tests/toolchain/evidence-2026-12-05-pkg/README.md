# Packaged toolchain closure — static deployment evidence, 2026-12-05

Evidence that the `.fpkg` closure can produce a fully static Linux-ABI
binary, compiled by the packages' own GCC and linked against the packages'
own static archives — no `/disk/lib` at run time and no interpreter.

## Setup

* `build/toolchain-repo` was built by `tools/toolchain/make_pkg.py`
  (21 packages, 1215.8 MiB).
* A 2048 MiB FFS2 target was installed by the guest `pkg` manager from
  `build/toolchain-guest-repo.img`.  Packages `base`, `sysroot-01..06`,
  `gcc-01`, `clang-01`, `clangrt-01`, `python-02`, `python-03` and
  `node-01` are installed on that target.
* The gates below ran `--reuse-target --skip-install --skip <the installed
  set>` so only the measurement steps ran.

## Result

| Step | Result |
|---|---|
| `gcc --version` (packaged GCC 13.3.0) | ok |
| `gcc-c11-compile` / `gcc-c11-run` | 541.3 s / 11.2 s, `C11 OK` |
| `gcc-cxx17-compile` / `gcc-cxx17-run` | 1084.9 s, `CXX17 OK` |
| `gcc-static-c-compile` | 1342.2 s |
| `gcc-static-c-run` | 17.9 s, `STATICC threads=1000 joined=2000 sorted=139 buf=static-7-1.41 sqrt=12.0 OK` |
| `gcc-static-cxx-compile` | 2854.5 s |
| `gcc-static-cxx-run` | 10.3 s, `STATIC OK` |

Host-side `readelf` on the fetched binaries confirms both `-static` outputs
have no `PT_INTERP` and no dynamic section.

The run then failed in the *host artifact fetch* because a focused `--only`
run does not build the Clang probes the unfiltered host checks expect.  That
is a harness bug fixed in "host checks tolerate a focused --only artifact
set"; the four static steps above all passed before it.

## Honest limits

* Package installation of `ferrum-toolchain-python-01` (the CPython stdlib
  tree, 400 files including three 9-14 MiB `.a` files) stalled the guest
  twice within a long closure run: no serial output, no disk writes for
  17+ minutes, QEMU spinning.  A focused re-test then installed the *same
  package* on a clean target in **318.9 s**, so the package itself is fine;
  the stall is a property of the long run (accumulated FFS2 state / host
  load), not of this package.  CPython-from-the-package is therefore still
  **not** claimed here; CPython from the staged volume is proven separately
  (`tests/toolchain/evidence-2026-12-05-full/`).
* `native-*`, `llvm-01`, `rust-01` and `meta-01` are not installed on this
  target for the same reason (the run was bounded), so the native/LLVM/Rust
  packaged paths are not claimed by this evidence.
* Wall-clock numbers are QEMU TCG with the host at load 25-40 on 4 cores;
  they are not a performance claim.
