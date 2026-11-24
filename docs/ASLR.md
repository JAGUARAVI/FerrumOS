# Linux ABI ASLR M1

Status: **implemented and tested on the BIOS image under QEMU TCG**. This is
bounded per-exec address randomization for the live Linux ABI, not a claim of
Linux parity or of physical-hardware validation. Native FerrumOS ELFs are
untouched: this policy applies only to the Linux exec paths in
`kernel/src/linux.rs`.

## What is randomized

All offsets come from the kernel CSPRNG (`kernel/src/random.rs`, ChaCha20,
`random::fill`). The picker helpers fall back to the exact pre-ASLR constants
when `ADDR_NO_RANDOMIZE` is set, when an image leaves no room, or when a caller
passes a zero span.

| Region | Pre-ASLR | M1 range | Granularity |
| --- | --- | --- | --- |
| Initial stack mapping base | `0x7fff_ffe0_0000` | last 1 GiB below `STACK_TOP` (`0x7fff_ffff_f000`), 2 MiB mapping | 4 KiB |
| High mmap arena cursor | `HIGH_END` = `0x7f00_0000_0000` | up to 8 GiB below `HIGH_END` | 4 KiB |
| PIE / `ET_DYN` main image bias | `0x400000` | `0x400000 + [0, 4 MiB)`, clamped so the image and heap stay below the interpreter | 4 KiB |
| Dynamic interpreter (`ld.so`) base | `0xE00000` | up to 1 MiB below `LD_BASE`, always above the main image plus a guard page | 4 KiB |
| Static `ET_EXEC` main image | `0x400000` | **not randomized** (Linux semantics) | — |

The bounds preserve the load-bearing invariants: the Linux low window
`4..16 MiB`, the kernel at `16 MiB`, `HIGH_START..HIGH_END`, and PML4[255].
`brk` starts at the loaded image end and is capped by a per-task `brk_limit`
(the page below the selected interpreter base for dynamic images, or the fixed
`0xDFF000` for static images), so a randomized PIE base cannot overlap ld.so.

The 2 MiB initial stack mapping is page-granular; `STACK_TOP` itself remains
the invariant upper bound used by `clone` validation. `build_stack` keeps the
process-entry `%rsp` 16-byte aligned and retains the `argc`/`argv`/`envp`/auxv
layout.

## personality(ADDR_NO_RANDOMIZE)

`personality(2)` was already live (number 135) with a per-task side table.
M1 adds two pieces without weakening the existing syscall:

* `ADDR_NO_RANDOMIZE` (`0x00040000`) is honored by every exec entry point:
  `execve`, the native-shell `linux`/`linux-dyn` spawn bridges, and
  `spawn_ex_io`. The flag is preserved by `execve` (same task slot) and copied
  by `fork`, `vfork` and thread clone.
* With the flag set, the stack base, mmap cursor, PIE base and interpreter base
  all use the deterministic pre-ASLR values.

`tests/linux/aslr_probe.c` sets the flag, queries it back, and execs itself.
Three fixed children must print byte-identical layouts, both inside one probe
run and across independent shell execs.

## Live paths changed

* `build_stack` takes the per-exec `stack_top`; `map_stack` takes a base and
  records a `VMA_STACK` so `/proc/self/maps` prints the real randomized
  `[stack]` range (glibc `pthread_getattr_np` still finds it; `make
  test-threads` passes).
* `spawn`, `spawn_dynamic_ex`, `build_exec_image` (used by `execve` and
  `spawn_ex_io`) select the stack base, mmap cursor, PIE bias and interpreter
  base. `spawn` now also gives a static PIE (`ET_DYN` without `PT_INTERP`) the
  same load bias instead of rejecting it.
* `sys_execve` installs `NewImage::{brk_limit, mmap_next}`; `sys_brk` uses the
  per-task limit.
* `destroy_low_address_space` frees the whole randomized stack window rather
  than only PD[511] of PML4[255].
* `mm_user_window` accepts the bounded stack window for
  `munmap`/`mremap`/`mprotect` validation.

## Evidence

`make test-aslr` boots the BIOS image (TCG), runs each probe five times, and
checks that addresses vary while every layout stays in bounds. Excerpts from
`build/linux-aslr.log` (one run per shape):

```
ASLR-RUN stack=0x7fffe9312740 mmap=0x7efeb0a60000 code=0x401b30 pie=0 ld=0
ASLR-FIXED stack=0x7fffffffe730 mmap=0x7efffffff000 code=0x401b30 pie=0 ld=0

ASLR-RUN stack=0x7fffe1cce740 mmap=0x7eff25db8000 code=0x489cb0 pie=0x482000 ld=0
ASLR-FIXED stack=0x7fffffffe720 mmap=0x7efffffff000 code=0x407cb0 pie=0x400000 ld=0

ASLR-RUN stack=0x7fffc7cb96e0 mmap=0x7efe8d2e6000 code=0x4015e0 pie=0 ld=0xda0000
ASLR-FIXED stack=0x7fffffffe6e0 mmap=0x7effffde7000 code=0x4015e0 pie=0 ld=0xe00000

ASLR-RUN stack=0x7fffd9e056b0 mmap=0x7eff5ecc5000 code=0x41e5d0 pie=0x41d000 ld=0xd38000
ASLR-FIXED stack=0x7fffffffe6b0 mmap=0x7effffde7000 code=0x401610 pie=0x400000 ld=0xe00000
```

Across the five runs the observed distinct-address counts were:

```
static:    stack 5 mmap 5 code 1 pie 1 ld 1 fixed 1
staticpie: stack 5 mmap 5 code 5 pie 5 ld 1 fixed 1
dyn:       stack 5 mmap 5 code 1 pie 1 ld 5 fixed 1
pie:       stack 5 mmap 5 code 5 pie 5 ld 5 fixed 1
```

`code 1` for static/dynamic ET_EXEC is the required non-randomization of
`0x400000` images. For static PIE the `code` value moves with the load bias.
Fixed lines are one distinct tuple per shape across all 15 fixed execs.

Gates run on this branch (all QEMU TCG, no KVM):

```
python3 tests/linux/aslr_test.py   PASS
make test-linux                    PASS (ABI + IPC; matrix summary unchanged at 332 live / 47 ENOSYS)
make test-threads                  PASS
make test-exec                     PASS (BIOS + UEFI)
make test-bios                     36/36 PASS
make verify                        21/21 PASS on both images
```

## Known gaps

* The ranges are deliberately bounded (`1 GiB` stack, `8 GiB` mmap, `4 MiB`
  PIE, `1 MiB` ld.so). They are not Linux's `mmap_rnd_bits`/`stack_maxrandom`
  scales.
* Static `ET_EXEC` stays at `0x400000`; `brk` itself has no independent bias
  beyond the PIE image bias. The initial stack mapping is fixed at 2 MiB.
* Fork/vfork inherit the parent layout (Linux behavior); only exec
  re-randomizes.
* No kernel-stack, vDSO (`AT_SYSINFO_EHDR` is still 0), or vvar randomization.
  No entropy accounting or per-architecture `mmap_rnd_bits` controls.
* `make test-aslr` uses host glibc/ld.so and the BIOS image. UEFI only
  inherits the same kernel code; `make test-exec` exercised UEFI for native
  exec, not this probe.
* No physical-hardware claim: QEMU TCG is the test bench.
