# In-guest toolchain KVM evidence (2026-11-29)

This directory preserves the full BIOS + UEFI **in-guest toolchain gate**
PASS from the 16-core KVM host `jaguar@100.116.115.73`.  It is the compiler
evidence for the Linux-ABI path; the installable `.fpkg` proof is separate
(`tests/toolchain/evidence-2026-11-30-package/`).

## Artifact provenance

| Item | Value |
|---|---|
| Host | `jaguar@100.116.115.73`, 16 cores, `/dev/kvm`, QEMU 11.1.2 |
| Toolchain tarball | `ferrum-0.1.3-toolchain.tar.xz`, 288,425,972 bytes |
| Tarball SHA-256 | `834dd13d82065703e028c3e94027290a02b1e00210744b14ca3c097abd93a28a` |
| Tarball contents | `toolchain/{boot.img,ffs2.img,node.img,README.md}` |
| Boot image | 268,435,456 bytes, SHA-256 `36c9a84a450c43f72a93b223a02b81908dac07ef3a1aaefe331644bd52a87909` |
| Toolchain FFS2 | 1,679,818,752 bytes, post-run SHA-256 `8e0f58c94a0b26c7851bb11e96fe12400b0eb56c057ea0ed9363e4d74fcff15f` |
| Node support FFS2 | 16,777,216 bytes, SHA-256 `5599325edbe306c4de170a44e0f10538b7d0b9ad685e3d6e59fa31ff7609c961` |
| Gate script | `tests/toolchain/guest_toolchain_test.py` at this commit (`be26b857`), SHA-256 `57d491c3bcabd1af09144f44b88373d841cf37dd46bbaaa61848c320f69f4e6c` |
| Runner | `/tmp/ferrum-tc-run/run-gate.sh`, SHA-256 `c3283ca56e69ef28992d4e2fb82daad67215c4cbc9ace13a19544557be6ad41a` |
| Gate log | `gate2.log`, 14,935 bytes, SHA-256 `c4b5797e23c1f8b025ef7be6b3b41275e121a78df2856d79b19a1c58eed1d895` |

The runner was:

```sh
#!/bin/bash
set -e
cd /tmp/ferrum-tc-run
rm -rf toolchain
mkdir toolchain
tar xJf toolchain.tar.xz -C .
mkdir -p /tmp/tc-gate
export FERRUM_QEMU_ACCEL=kvm
export QEMU_SLOTS=1
export QEMU_SLOT_DIR=/tmp/tc-gate/slots
export TMPDIR=/tmp/tc-gate
exec python3 -u tests/toolchain/guest_toolchain_test.py \
  --image toolchain/boot.img --toolchain-fs toolchain/ffs2.img \
  --node-fs toolchain/node.img --timeout 1800
```

## What matched this branch

* The tarball SHA-256 is exactly the SHA named by the lane owner.
* The gate script SHA-256 is byte-identical to
  `git show be26b857:tests/toolchain/guest_toolchain_test.py`.
* The Node support volume is byte-identical to the local
  `build/toolchain-node.img` (`5599325e…`).
* `boot.img` and `ffs2.img` are **not** byte-identical to this worktree's
  local images: the tarball was assembled at the release commit with a
  different kernel build, and the extracted `ffs2.img` was then written by
  the gate itself (`/tc/out` artifacts; the post-run hash above).  The log is
  therefore evidence for the same toolchain payload and the same gate script,
  not a hash claim about the local boot/FFS2 bytes.  The local package proof
  below rebuilds the boot image with this branch's kernel.

## PASS excerpt

```
== toolchain gate: BIOS ==
>>> toolchain volume already mounted at /disk
>>> node-support mount: ahci2:0 -> /usr/share/nodejs (ro)
...
toolchain: host artifact check: llvm.bc parses with host llvm-dis
toolchain: host artifact check: native-cxx is a static native ET_EXEC with no interpreter
toolchain: host artifact check: native_from_py is a static native ET_EXEC with no interpreter
toolchain: host artifact check: native_from_node is a static native ET_EXEC with no interpreter
toolchain: host artifact check: pyext.so is a shared object built by the in-guest Clang
toolchain: host artifact check: nodeaddon.node is a shared object built by the in-guest Clang
TOOLCHAIN: PASS (BIOS + UEFI: GCC C/C++, Clang C/C++17, LLVM IR, GNU binutils, Python, Node and Rust compiled and run inside FerrumOS; native-ABI C/C++/TLS/pthread images built and run on the OS itself)
```

The full transcript is `gate2.log` in this directory.  It contains 98
command steps for each firmware and per-step wall-clock timings.

## Timings (KVM, serial included)

BIOS / UEFI selected steps (seconds):

| Step | BIOS | UEFI |
|---|---:|---:|
| `clang --version` | 23.8 | 34.5 |
| Clang C compile | 22.7 | 30.2 |
| Clang C++17 compile | 21.4 | 34.1 |
| LLVM IR emit/opt/llc/link | 4.1/2.4/2.3/4.9 | 4.3/2.5/2.4/4.9 |
| GCC C compile | 12.0 | 13.3 |
| GCC C++17 + pthreads compile | 21.1 | 23.1 |
| CPython probe | 37.7 | 37.7 |
| Node probe | 21.7 | 21.7 |
| rustc `hello.rs` | 62.8 | 62.8 |
| rustc std program | 33.7 | 33.7 |
| native C++ (`ferrum-c++`) | 73.9 | 73.9 |

## Limits

* This is QEMU/KVM on x86_64, not physical hardware.
* The produced binaries are Linux-ABI dynamic ELF; the `ferrum-cc`/
  `ferrum-c++` path produces static native `ET_EXEC`.
* Python/Node are Ubuntu glibc builds; package managers, npm and the full
  language test suites are not claimed.
* The BIOS run under **local TCG** still hits the large `libclang-cpp`/
  `libLLVM` first-load blocker documented in `docs/TOOLCHAIN.md`; this PASS
  is the KVM evidence.  The package gate attempts the same commands on BIOS
  and does not claim a BIOS Clang pass unless the compile+run exits 0.
