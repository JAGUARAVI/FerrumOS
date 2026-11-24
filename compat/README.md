# Linux ABI host fixtures

This directory contains the host-testable part of the Linux x86_64
compatibility layer: syscall-number tables, wire formats, validators, fixtures
and scripts used to build or inspect Linux test inputs. The live kernel
dispatcher is `kernel/src/linux.rs`; the live loader is in the same file and
`kernel/src/linux_abi/elf.rs` provides ELF validation.

`compat/docs/` contains **historical design and feasibility notes**, not the
current feature contract. Current behavior is described by
[docs/LINUX_ABI.md](../docs/LINUX_ABI.md), [docs/COMPAT.md](../docs/COMPAT.md)
and the integration probes in `tests/linux/`.

## Host checks

```sh
compat/run-all.sh
```

Individual checks:

```sh
compat/check-no-std.sh        # compile the ABI module for x86_64-unknown-none
compat/run-hosttest.sh        # std unit tests over the tables, formats and ELF checks
compat/build-fixture.sh       # static Linux ELF at 0x400000; host-validated
python3 compat/kernel_layout_check.py --json compat/artifacts/kernel-layout.json
python3 compat/firefox_deps.py --json compat/artifacts/firefox-deps.json \
    /tmp/opencode/firefox/firefox
```

These are host checks. The fixture is executed by the host Linux kernel only
as a validity check; it is not evidence that FerrumOS runs it. QEMU evidence
comes from `make test-linux` and the other gates in `tests/`.

## Layout

| Path | Purpose |
|---|---|
| `kernel/src/linux_abi/numbers.rs` | 379-entry x86_64 syscall number table |
| `kernel/src/linux_abi/errno.rs` | Linux errno values and conversion |
| `kernel/src/linux_abi/abi.rs` | Wire structs: stat, statx, epoll, clone3, rseq, sockets, futex, mmap, signals, rlimits |
| `kernel/src/linux_abi/elf.rs` | ELF64 validation (ET_EXEC/ET_DYN, PT_LOAD, PT_INTERP, PT_PHDR, GNU_STACK) |
| `kernel/src/linux_abi/auxv.rs` | Auxv keys and initial stack builder |
| `kernel/src/linux_abi/layout.rs` | Low-window/PML4/stack/mmap/vDSO layout constants |
| `kernel/src/linux_abi/signal.rs` | Signal numbers, sigaction, masks, frame offsets |
| `kernel/src/linux_abi/fd.rs` | Host-only fd-table model (the live table is `kernel/src/fdtable.rs`) |
| `kernel/src/linux_abi/proc.rs` | Synthetic `/proc`, `/sys`, `/dev` policy |
| `kernel/src/linux_abi/caps.rs`, `keys.rs`, `namespace.rs`, `admin.rs` | Capability, keyring, namespace and admin wire rules |
| `kernel/src/linux_abi/dispatcher.rs` | Validated syscall-signature models (host-only) |
| `compat/hosttest.rs` | `std` test harness for the tables and formats |
| `compat/syscall_names_reference.txt` | Linux 6.13 syscall names used to check the 379-row table |
| `compat/linux_hello.S`, `compat/linux_hello.ld` | Freestanding static Linux fixture at 0x400000 |
| `compat/kernel_layout_check.py` | Projects PMM/page-table sizes from the built kernel symbols |
| `compat/firefox_deps.py` | Firefox bundle analyser: ELF spans, DT_NEEDED, ldd closure, symbol versions |
| `compat/docs/` | Historical design, loader and Firefox feasibility notes |
| `compat/artifacts/` | Generated logs and JSON evidence |

## Current status

- `compat/run-all.sh` is a host test of the models, not a boot test.
- The live dispatcher is `kernel/src/linux.rs`; `linux_abi::dispatcher` is a
  validation model and does not execute syscalls.
- `make test-linux` proves static and dynamic/PIE glibc, `ld.so`, high mmap,
  fdtable, IPC, demand paging, COW, procfs/sysfs, seccomp, credentials and the
  syscall matrix on FerrumOS.
- Firefox 160.0.1 `firefox-bin --version` runs. A real page, window and guest
  NSS-open are not proven; Zen has not run. See
  [docs/COMPAT.md](../docs/COMPAT.md) and
  `compat/docs/FIREFOX_FEASIBILITY.md`.
- The current syscall matrix is `tests/linux/syscall-matrix.tsv`; run
  `python3 tests/linux/syscall_matrix.py --check` after changing the table.
