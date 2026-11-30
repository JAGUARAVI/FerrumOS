# Installable toolchain package evidence (2026-11-30)

This directory records the `ferrum-toolchain` `.fpkg` install proof: the
package is installed by the guest's own `/bin/pkg` into a fresh FFS2 image,
then the compilers and runtimes are used from the installed tree.  The
full compiler matrix on BIOS+UEFI is preserved separately in
`../evidence-2026-11-29-kvm/` (the jaguar KVM PASS).

## Artifact

| Property | Value |
|---|---|
| Package | `ferrum-toolchain-1.0.0-x86_64.fpkg` |
| Wire | `FERRPKG2`, format 2 |
| Package bytes | 1,176,021,550 |
| Payload bytes | 1,175,632,108 |
| Files / directories | 5,624 / 357 |
| SHA-256 | `c409b8f1b7f380d294e817974dd9ffd488a7b38acdbd20505c589cd5a6351017` |
| Repository volume | `build/toolchain-pkg-repo.img`, 1,342,177,280 bytes (raw FFS2, 1280 MiB) |
| Target volume | `build/toolchain-pkg-target.img`, 2,216,689,664 bytes apparent (fresh 2 GiB FFS2, MBR type 0x99 at LBA 135168) |

Build commands:

```sh
make toolchain-pkg-volumes    # make_pkg.py --volumes
make test-toolchain-package   # builds the boot image, then the package gate
```

Explicit gate invocation (used below):

```sh
python3 tests/toolchain/guest_toolchain_test.py \
  --image build/toolchain-boot.img \
  --package \
  --package-repo build/toolchain-pkg-repo.img \
  --package-target build/toolchain-pkg-target.img \
  --mode bios --mem 2048
```

The target is attached with QEMU `snapshot=on`, so `build/toolchain-pkg-target.img`
stays an empty pristine image and every run installs into a fresh filesystem
overlay.  A 128 MiB export FFS2 volume receives `/disk/tc/out`, the installed
`ferrum-toolchain.manifest` and `installed.db` for the host checks.

## Guest commands

```sh
run /bin/mkdir -p /mnt/repo
mount ffs2 ahci2:0 /mnt/repo ro
run /bin/pkg install /mnt/repo/ferrum-toolchain-1.0.0-x86_64.fpkg
run /bin/pkg info ferrum-toolchain
run /bin/pkg verify ferrum-toolchain
run /bin/cp -r /disk/usr/share/nodejs /usr/share
```

Then the installed wrappers are used directly (full list in the transcript):
Clang C/C++17, GCC C/C++17+pthreads, LLVM IR (`opt`/`llc`), GNU binutils,
CPython (including a C extension), Node (including an N-API addon), Rust
`hello` and Rust `std`, plus the native-ABI `ferrum-cc`/`ferrum-c++`,
pthread and TLS programs.

## Result

**Wire/install proof (PASS, small package):** `v2-demo-install.log` is a
guest transcript for a real `FERRPKG2` package with a 9,437,184-byte entry:

```
run /bin/pkg install /mnt/repo/demo-v2.fpkg
pkg: installed demo-v2 1.0.0 (2 files, 9437190 bytes)
run: pid 2 exited (0)
run /bin/pkg verify demo-v2
pkg: verify OK name=demo-v2 files=2 bytes=9437190
```

The package was built by `tools/mkpkg.py --format 2`; both files were read
back from the fresh FFS2 target.

**Full package (built, host-verified; guest install NOT completed on local
TCG):** `mkpkg --verify` accepts the 5,624-file / 1,175,632,108-byte package,
and `ferrum-toolchain-gcc` separately.  Two full guest attempts were stopped
because the local TCG guest had not finished reading the package after
20-70 minutes:

* `full-package-attempt-bios.log`: raw sparse 2 GiB FFS2 target, FFS2
  repository; after 1h10m the QEMU process had read 17.3 GB for a 1.18 GB
  package (≈15× FFS2 read amplification) and had not written the target.
* `full-package-attempt-fat32.log`: FAT32 repository to avoid FFS2 read
  amplification; still no install completion within 20 minutes.
* `gcc-split-attempt.log`: a split 50 MiB / 144-file GCC-C package also did
  not complete on local TCG before the 15-minute probe ceiling.

The kernel's own log shows the other half of the cost: FFS2 commits take
`ms=300` to `ms=2500` each (`ffs2: slow commit gen=... n=...`), and a
5,624-file install needs thousands of them.  The KVM host would amortise
this, but `jaguar` was unreachable for this run (`Tailscale SSH requires an
additional check` / then offline).  This is a measured blocker, not a
package-format failure: the same v2 parser/installer completed the 9 MiB
package above.

**Split-package install + compile (PASS for install and compilers; `pkg
check` blocked):** `install-compile/` preserves the 21-payload +
umbrella/resolver install (26 packages / 5,296 files) and the runtime-lane
serial logs for `check.sh`, C, C++17, LLVM IR, Python, Node, Rust and the
native ABI, all from the installed tree.  `run /bin/pkg check` did **not**
finish within the gate's 3600 s ceiling (last marker `run: pid 2 started`;
gate `TOOLCHAIN-PKG: FAIL: pkg-check-disk: non-zero or missing exit`), so a
package PASS is not claimed.  The measured cost is the guest CRC-32C pass
over the installed tree plus FFS2 read-path work.  This branch's table
CRC-32C, pruned `btree::iterate_range` extent/checksum scans and batched
page-cache fill were then built into `build/toolchain-boot.img`
(`69141c1d…`, commit `78c471c4`) and run against a pristine copy of the
same tree: 3600 s and 5400 s both ended with no exit marker and no `pkg:`
error (9.57 GB and 15.46 GB read).  See `check-optimized/README.md`; the
full check is still blocked, so the package PASS remains unclaimed.

**Compiler proof:** the full BIOS+UEFI compiler matrix (including GCC) is
the separate `../evidence-2026-11-29-kvm/gate2.log` PASS on the staged
toolchain payload.  The missing result is a full **package-installed**
run that includes GCC and a completed `pkg check`; it must not be claimed
until `pkg install` and `pkg check` exit 0 and every compile/run exits 0.

## Limits

* QEMU TCG on the shared 4-core workspace host; timings are emulator
  wall-clock under host load, not hardware performance.
* The target is a QEMU snapshot overlay of a fresh FFS2 image; the install
  and `pkg verify` execute inside the guest against that filesystem.
* Node's five externalized builtin JS files are installed by the package
  under `/disk/usr/share/nodejs` and copied to the absolute `/usr/share/nodejs`
  path once per boot.
* FERRPKG2 remains uncompressed, unsigned and local-only; the package is
  root-installed from a mounted repository image.
