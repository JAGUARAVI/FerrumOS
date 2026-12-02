# Main `f40e49b6` verification of the 26-package corpus

**Result: PASS.** Main's verifier checked the same corpus image used by
`pkg-bulk` and exited 0:

```
run /bin/pkg check
pkg: check OK packages=26 files=5295 bytes=1003025388 ms=354568 reads=11425
run: pid 2 exited (0)
```

Every manifest and every payload byte were checked; `reads=11425` is main's
own O_DIRECT read counter.

## Build / inputs

* Main commit `f40e49b6b75d2f326004d56ab55eb16c4bd76190` (no merge of the
  pkg-bulk volume MetaIndex).
* Main kernel SHA-256
  `f9f6e43db02e5cdf44c39078aba8246a99703f4e2b1e3a3e03439a80d4942328`.
* Boot image SHA-256
  `64f6a729fafdd3fed35fb7095d55a4aef1bd7b3fa472898a4ccb823d10d89bce`.
* Corpus image SHA-256
  `10057aad81d4940dfd12f65c2f4ffdab9b3e5e49755a91d138c14aea93e34b97`
  (raw FFS2 partition `a61c3901…`), 26 packages / 5,295 files /
  1,003,025,388 payload bytes.  It is the same corpus as
  `../evidence-2026-12-02-bulk-check/`, materialised from the 26 split
  `.fpkg` packages without a guest reinstall.
* Guest: `-accel tcg,tb-size=256 -M q35 -cpu max -m 2048 -smp 1`; boot 60 s;
  host load ~7.

## Main run metrics

| Metric | Main `f40e49b6` |
|---|---:|
| Guest `ms=` | 354,568 ms |
| Probe wall | 358.5 s |
| Host reads (`rchar`) | 2,682,365,924 B |
| Host read syscalls (`syscr`) | 1,268,885 |
| QEMU `VmHWM` | 176,084 KiB |
| Guest exit | 0 |

## Comparison with `pkg-bulk` (same corpus, similar host load)

| Verifier | Guest `ms=` | Wall | Host reads | Host read syscalls | Peak RSS |
|---|---:|---:|---:|---:|---:|
| `pkg-bulk` (volume MetaIndex) | 332,363 | 330.3 s | 2,368,480,213 | 1,039,883 | 187,572 KiB |
| main `f40e49b6` (iterate_range) | 354,568 | 358.5 s | 2,682,365,924 | 1,268,885 | 176,084 KiB |

Under comparable (but not identical) load, the `pkg-bulk` volume MetaIndex is
~7% faster in wall/guest time and reads ~12% fewer bytes / ~18% fewer host
read syscalls; main peaks ~11 MiB lower in QEMU RSS.  Both are real PASSes;
this is a corpus cross-check, not a hardware benchmark.  The MetaIndex code
is deliberately **not** merged into main.

## Reproduce

The corpus can be rebuilt from the durable 26 split packages with
`../evidence-2026-12-02-bulk-check/materialize.py` (package repo paths are
documented there).  The probe is `check_probe.py`; run it from a main
worktree with `maincheck-boot.img` and the corpus image.

No guest output is claimed beyond the transcript in `pkg-check-pass.out`.
