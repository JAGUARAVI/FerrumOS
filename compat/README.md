# FerrumOS Linux ABI foundation

This directory is the host-testable half of the Linux x86_64 compatibility
layer. The module is compiled into the real kernel, the 4..16 MiB low window
is reserved, and `make test-linux` runs the freestanding fixture, a static
glibc program, and dynamic ET_EXEC/PIE glibc programs through the in-tree
ld.so natively on FerrumOS. **Firefox and Zen still do
not run:** the remaining blockers are dynamic ELF/`PT_INTERP`, file-backed and
high `mmap`, threads/futex/signals, and the GTK/X11 userspace stack. See
`docs/LINUX_ABI.md` for evidence and the honest boundary.

## Run everything

```sh
compat/run-all.sh
```

Individual checks:

```sh
compat/check-no-std.sh        # compile the new module for x86_64-unknown-none
compat/run-hosttest.sh        # 28 std tests, including real Firefox ELFs
compat/build-fixture.sh       # static Linux ELF at 0x400000; host-validated
python3 compat/kernel_layout_check.py --json compat/artifacts/kernel-layout.json
python3 compat/firefox_deps.py --json compat/artifacts/firefox-deps.json \
    /tmp/opencode/firefox/firefox
```

No QEMU, VM, emulator or virtualization is used anywhere in this directory.
The fixture is executed by the **host Linux kernel** only as a validity check;
that is not evidence that FerrumOS can run it.

## Files

| Path | Purpose |
|------|---------|
| `kernel/src/linux_abi/numbers.rs` | 379-entry x86_64 syscall number table, snapshot through Linux 6.13. |
| `kernel/src/linux_abi/errno.rs` | Linux errno enum and the single `Result -> -errno` conversion. |
| `kernel/src/linux_abi/dispatcher.rs` | `LinuxSyscall`, `UserMemory`, 137 validated signatures, pointer/length/fd checks, `LinuxRegs`. |
| `kernel/src/linux_abi/abi.rs` | Wire-format structs and constants: stat, statx, epoll_event, clone_args, rseq, sockets, futex, mmap, signals, rlimits. Compile-time size asserts. |
| `kernel/src/linux_abi/elf.rs` | Linux ELF64 validation: ET_EXEC/ET_DYN, PT_LOAD congruence, PT_INTERP, PT_PHDR, GNU_STACK, AT_PHDR derivation. |
| `kernel/src/linux_abi/auxv.rs` | AT_* keys, auxv builder, initial argc/argv/envp/auxv stack builder with 16-byte alignment. |
| `kernel/src/linux_abi/layout.rs` | Concrete 4..16 MiB low-window PML4 plan, PMM bitmap arithmetic, stack/mmap/vDSO addresses, SYSCALL MSR/STAR/FMASK contract, FS-base rules. |
| `kernel/src/linux_abi/signal.rs` | Signal numbers, 32-byte kernel sigaction, mask/how/altstack validation, x86_64 signal-frame offsets. |
| `kernel/src/linux_abi/fd.rs` | Process-wide fd table model: lowest-free allocation, dup/dup2/dup3, CLOEXEC, close_range. |
| `kernel/src/linux_abi/proc.rs` | Synthetic `/proc`, `/sys`, `/dev` policy and the required path lists. |
| `compat/hosttest.rs` | `std` test harness; compiles the module by path. |
| `compat/syscall_names_reference.txt` | Linux 6.13 `syscall_64.tbl` common+64 names, used by a host test to prove the 379-row table is exact. |
| `compat/no_std_check.rs` | Compile-only check for the real kernel target. |
| `compat/linux_hello.S`, `linux_hello.ld` | Tiny freestanding static Linux ELF, first PT_LOAD at 0x400000, FILEHDR PHDRS so AT_PHDR is mapped. |
| `compat/kernel_layout_check.py` | Reads the built kernel's `nm` symbols and projects 8/16 GiB PMM bitmap and PDS scenarios. |
| `compat/firefox_deps.py` | Real Firefox tarball/directory analyser: ELF spans, DT_NEEDED, ldd closure, symbol versions. |
| `compat/collect_firefox_evidence.sh` | Re-runs the host version/headless/strace/ldd evidence (host only, not FerrumOS). |
| `compat/docs/LINUX_ABI_DESIGN.md` | Full ABI design. |
| `compat/docs/LOW_ADDRESS_LOADER.md` | The concrete 4..16 MiB / 8-16 GiB-bitmap loader and PML4 plan. |
| `compat/docs/FIREFOX_FEASIBILITY.md` | Evidence-based Firefox/Zen feasibility report and staged gates. |
| `compat/docs/FOUNDATION_REPORT.md` | Final foundation report: deliverables, test output, evidence, blockers. |
| `tests/linux/` | Integration test plan, syscall expectations, stage gates for the lead. |
| `compat/artifacts/` | Generated logs and JSON. Not source, but included as evidence. |

## Current host test result

`compat/artifacts/hosttest.log` (this tree, rustc 1.100.0):

```
running 28 tests
...
test result: ok. 28 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
linux_abi host tests: 379 syscall numbers, 137 validated specs, 34 proc paths, 14 dev nodes
real fixture: 4856 bytes, entry=0x4000b0, load=[0x400000,0x401070), phdr=0x400040
real Firefox: firefox-bin 655016 bytes, 4 loads; libxul 189717568 bytes, span 181.6 MiB
```

`compat/artifacts/no-std-check.log`:

```
no_std compile: OK (compat/artifacts/liblinux_abi_check.rlib)
```

`compat/artifacts/kernel-layout-check.log` (actual symbols from the current
kernel ELF):

```
current __bss_end:            0x312000
current __stack_top:          0x392000
current fits below 4 MiB:     True
spare below 4 MiB:            440 KiB
PMM MAX_PHYS:                 8 GiB; BITMAP 256 KiB
vmm PDS:                      32 KiB (8 GiB identity map)
4..16 MiB reserved in pmm.rs: True
```

`compat/artifacts/fixture-build.log`: the fixture is an ELF64 `ET_EXEC`,
statically linked, no dynamic section, one real PT_LOAD at 0x400000 (plus an
empty RW PT_LOAD emitted by `ld`), and the host kernel ran it to exit 0.

## Status and ownership

* This subagent created new files only: `compat/**`,
  `kernel/src/linux_abi/**`, `tests/linux/**`; it did not modify existing
  kernel/user/boot/docs/Makefile files.
* The lead concurrently added `mod linux_abi;` to `kernel/src/main.rs` and
  applied the low-memory plan. The module compiles into the real kernel; the
  Linux task entry/loader/dispatcher is still the next integration step.
* **Makefile gap for the lead**: `KERNEL_SRCS` matches `src/*` only, not
  `src/linux_abi/*`; add the subdirectory so `make` rebuilds on changes.
  `cargo build --release` in `kernel/` succeeds today.
* See `compat/docs/LOW_ADDRESS_LOADER.md` for the mapping plan,
  `compat/docs/FOUNDATION_REPORT.md` for the report, and
  `tests/linux/README.md` for the staged test gates.
