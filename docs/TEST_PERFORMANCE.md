# Test performance under TCG

FerrumOS tests are full QEMU boots.  This host has no `/dev/kvm`, so every guest
is emulated by TCG.  Correctness is unchanged by the controls below; they only
change **when** a guest is admitted and **where** its disposable image lives.

## Measured baseline problem

- 4 host vCPUs, 15 GiB RAM, QEMU 8.2.2 TCG.
- `/tmp` was 97% full (9.6 GiB free) and test workdirs copy 384-512 MiB images.
- 10+ concurrent single-vCPU guests were running; serial harnesses that echo
  each byte began timing out (the guest was starved, not wrong).

Removing 16 stale test workdirs older than two hours freed **5.4 GiB** on
`/tmp` (9.6 GiB → 15 GiB free).  They were disposable `ferrum-*-work-*` /
`-disk-*` directories, not git worktrees.

## Controls now in the tree

### 1. Bounded QEMU admission

`tools/qemu-slots/qemu-system-x86_64` is a launcher placed first on `PATH` by
the top-level `Makefile`.  It holds one of `QEMU_SLOTS` `flock` slots and then
`exec`s the real `/usr/bin/qemu-system-x86_64` with the lock fd inherited.

- Default: `min(4, nproc)` concurrent guests.
- Every test and every boot still runs; only the overlap changes.
- Override: `QEMU_SLOTS=2`, or bypass with `QEMU_NO_SLOT=1`.

### 2. Larger TCG translation cache

When the caller has not chosen an accelerator, the launcher adds
`-accel tcg,tb-size=256`.  This reduces re-translation for long FFS2 writes,
VMA/fork probes and Linux-ABI workloads.  `QEMU_NO_ACCEL=1` disables it.

### 3. Test workdirs on tmpfs

`TEST_TMPDIR ?= /dev/shm` is exported as `TMPDIR` by the `Makefile`.  Test
harnesses use `tempfile.mkdtemp`, so their images and copies live in the
7.8 GiB tmpfs instead of the nearly-full root filesystem.  Override for a
small-memory host:

```sh
make TEST_TMPDIR=/tmp test-linux
```

## What is not done

- No test is removed, skipped or given a weaker assertion.
- No KVM is assumed.
- The launcher does not change guest CPU model, SMP count or kernel code.
- A future improvement is boot-once/snapshot-restore and batching multiple
  probes per boot; those need per-suite work and are not part of this change.

## Reproduce

```sh
# One test, still booting the same image:
make test-ffs2

# Four guests at a time, tmpfs workdirs:
QEMU_SLOTS=4 make test-linux

# Debug one guest without admission:
QEMU_NO_SLOT=1 make test-desktop
```
