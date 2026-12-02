# Bulk `pkg check` PASS on the split toolchain tree

**Result: PASS.** On a 2048 MiB TCG guest, the native package manager verified
the installed split toolchain tree and exited 0:

```
run /bin/pkg check
pkg: check OK packages=26 files=5295 bytes=1003025388 ms=814995
run: pid 2 exited (0)
```

This is a real whole-tree audit: every manifest is parsed once into a flat
index, every payload is opened with `O_DIRECT`/`O_NO_SYMLINKS`, and every byte
is checked against the manifest's exact size and CRC-32C.  Nothing is skipped.

## Source

* Branch `pkg-bulk`, source commit `63efe716` (based on main `5ea61ec8`).
* Kernel: `build/kernel.bin` SHA-256
  `11e50f8201c55f71be8cb23fca13552c863c799a0067bfd2ade1f9e05799a8ff`.
* Boot image used for the run: `toolchain-pkg-boot.img` SHA-256
  `b30b497919f32fe020c60f7fef391a6f177404c453df4d2133dc14a3bf0bac59`
  (built from the kernel above with main's stage1/stage2/ESP).
* Installed data image SHA-256
  `10057aad81d4940dfd12f65c2f4ffdab9b3e5e49755a91d138c14aea93e34b97`.
  Raw FFS2 partition SHA-256
  `a61c3901248177180ee6123104d14d955e2d3a4eab5e3e924d3786d3562a053c`.

## What changed for the verifier

* `pkg check` builds one flat manifest index (fixed-size, collision-verified
  hash) instead of re-reading every earlier manifest for every file.
* Payloads are read through native `O_DIRECT` in 1 MiB chunks, bypassing the
  4 KiB page cache.  `O_NO_SYMLINKS` makes one atomic VFS walk reject every
  symlink component, replacing the per-file `readlink()` parent-prefix pass.
* FFS2 caches parsed extent/checksum metadata once per published generation
  and consumes the whole coalesced 16-block run, so 5,295 files do not rebuild
  or reread the volume-wide trees.
* v1 split-package bounds are the runtime lane's (512 entries, 192 KiB
  manifest, 256 MiB entry, 512 MiB payload, 640 MiB package); the wire grammar
  and package layout are unchanged.

## Measured run

| Metric | Value |
|---|---:|
| Guest `pkg check` time (`ms=`) | 814,995 ms (13.6 min) |
| Probe wall time for the command | 849.7 s |
| QEMU boot time | 60.4 s |
| Host reads (`rchar`) at end | 2,368,483,414 B (2.37 GB) |
| Host read syscalls (`syscr`) | 1,040,282 |
| Guest payload verified | 1,003,025,388 B / 5,295 files / 26 packages |
| QEMU peak RSS (`VmHWM`) | 187,048 KiB |
| QEMU command | `-accel tcg,tb-size=256 -M q35 -cpu max -m 2048 -smp 1` |

The budget was 3600 s; the check completed in 850 s wall.  Host load during
the run was ~13 on the 4-core workspace with four other TCG guests.

A controlled rerun at host load ~5 produced the same output in 332,363 ms
guest / 330.3 s wall, 2,368,480,213 host reads, 1,039,883 host read syscalls
and 187,572 KiB peak QEMU RSS (`pkg-check-rerun.out`,
`pkg-check-rerun-serial.log`).

Main `f40e49b6`’s independent verifier was then cross-checked on the exact
same corpus image: **PASS** in 354,568 ms guest / 358.5 s wall,
2,682,365,924 host reads, 1,268,885 host read syscalls and 176,084 KiB peak
RSS.  Under comparable load the `pkg-bulk` volume MetaIndex was ~7% faster
and read ~12% fewer bytes; main used ~11 MiB less peak RSS.  The main evidence
is in `../evidence-2026-12-02-maincheck/` on branch `pkg-bulk-maincheck`; the
MetaIndex code was not merged into main.  Both are real guest exits 0; this is
not a hardware benchmark.

## Regenerated package set (image-loss recovery)

The original `/tmp` installed image did not survive the outage.  The split
packages were regenerated from the durable staged toolchain FFS2
(`/home/ubuntu/toolchain-final/ffs2.img` plus `node.img`) with the runtime
branch's builder at `56298d11` in a detached worktree; that branch was **not
merged**.  The builder produced 26 packages / 1,003,392,749 package bytes.
The package payloads, manifests and `installed.db` were then materialised into
a fresh 2.5 GiB FFS2 on the host (`materialize.py`, `materialize.log`), so no
guest re-install was repeated.  This is why the checked payload is
1,003,025,388 B / 5,295 files rather than the lost image's
955,165,221 B / 5,296 files; the 26-package layout is the same.

The guest `pkg check` is the authority: it found no missing file, no size
mismatch, no CRC error and no duplicate manifest owner.

## Regression tests

* `python3 tests/pkg/pkg_host_test.py` — **111 checks, 0 failures**
  (`pkg-host-test.log`), including the compiled host bulk-index/streaming
  verifier with 5,314 internal checks.
* `make test-pkg` — **PASS (ffs2/bios, ffs2/uefi)** (`make-test-pkg.log`);
  this exercises `pkg check` success and corruption/failure paths on real
  BIOS and UEFI guests.
* `make test-ffs2` — **rc=0**, 53 snapshot checks plus fragmented derived
  trees (`make-test-ffs2.log`).

No merge into main was performed.  The previous real guest install and
compiler matrix remain the separate evidence in commit `adf02660` on
`gcc-ddcb`; this directory only adds the completed whole-tree check.
