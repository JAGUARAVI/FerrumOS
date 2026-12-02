# Linux ABI tests

These probes boot FerrumOS and execute real Linux x86_64 binaries as Linux
tasks. They run under QEMU TCG, not on a Linux kernel or VM.

## Main gate

```sh
make test-linux
```

runs, in order:

1. `python3 tests/linux/syscall_matrix.py --check` — verifies that
   `syscall-matrix.tsv` is current for `kernel/src/linux_abi/numbers.rs` and
   the live dispatch in `kernel/src/linux.rs`.
2. `python3 tests/linux/abi_test.py` — builds the C probes with the host gcc,
   injects them and the required libc/loader files into a scratch FFS2 image,
   boots it and checks each probe's markers.
3. `python3 tests/linux/ipc_test.py` — AF_UNIX, `SCM_RIGHTS`, memfd,
   `MAP_SHARED`, PTY/termios, `pipe2` and `poll`.

The current matrix reports **386 table entries, 368 live, 18 dispatch
`ENOSYS`, 386 with a direct probe reference, 100 required-headless calls**.
Every live dispatch arm now has a semantic probe; `syscall_matrix.py --check`
fails if a live row loses one.  The matrix is a contract check, not a claim of
Linux completeness.

## Probe coverage

`abi_test.py` builds and runs: static and glibc fixtures, static/dynamic/PIE
hellos, `brk`, high `mmap`, `mm_probe`, `demand_mmap`, `cow_fork`,
`vma_fork`, `pagecache_probe`, `pidfd_probe`, `time_probe`, `at_probe`,
`statx_probe`, `select_probe`, `inotify_probe`, `cwd_probe`, `lock_probe`,
`statfs_probe`, `random_probe`, `unlink_open_probe`, `fdtable`, `perm_probe`,
`link_probe`, `utime_probe`, `passwd_probe`, `modern_probe`,
`seccomp_probe`, `sec_probe`, `timer_probe`, `admin_probe`, `proc_probe`,
`sysfs_probe`, `abi_gap_probe`, `ns_probe`, `data_movement_probe`,
`fileabi_probe`, `io_uring_probe`, `procabi_probe`, `procsys_gate`,
`numa_probe`, `mountapi_probe`, `fanotify_probe`, `enosys_probe`,
`perf_probe`, `syscall_next_probe`, `abi_matrix_probe`,
`avx512_probe` and `glibc_modern_probe`.  `procsys_gate` is also available as
the focused `make test-procsys` gate, which now runs the NUMA, mount-API and
ENOSYS probes alongside it.  `proc_consumer.js` is the optional real-runtime
consumer check for the same surface: it runs under the pinned Node 22 artifact
from `tests/cli-agents/artifacts.py` and cross-checks `os.cpus()`,
`os.availableParallelism()`, `os.totalmem()/uptime()` against
`/proc/{stat,cpuinfo,meminfo,uptime}` and the sysfs CPU class.  It is not part
of `make test-linux` because the Node artifact is fetched, not in-tree.
`abi_matrix_probe` is the focused `make test-abi-matrix` gate (BIOS + UEFI): it
exercises every live row that had no direct probe, asserts the exact
386/368/18 counts and runs the ENOSYS classification probe.
`syscall_next_probe` is the focused
`make test-syscall-next` gate (BIOS + UEFI, with a scratch FFS2 volume): it
covers openat2 resolve restrictions, mseal, membarrier registration,
fsopen/fsconfig/fsmount/move_mount, file_getattr/file_setattr, listns,
rseq_slice_yield, fchroot and open_tree_attr.  `kexec_probe.c` is the focused
`make test-kexec` gate: dcookie current-path lookup after a rename, the
`sysfs(2)` filesystem list, both kexec loaders and a real
`reboot(LINUX_REBOOT_CMD_KEXEC)` into a second four-CPU kernel boot.

Related gates that are not part of `make test-linux`:

| Gate | Command |
|---|---|
| glibc pthreads, clone/futex/TLS | `make test-threads` |
| fork/exec/wait4/signals/epoll/eventfd/timerfd | `python3 tests/linux/process_test.py` |
| user fault → Linux signal (incl. `#PF` → SIGSEGV) | `python3 tests/linux/fault_signal_test.py` |
| userfaultfd missing mode COPY/ZEROPAGE/signals (BIOS+UEFI) | `make test-uffd` |
| PIE dash pipelines/redirection/external applets | `python3 tests/linux/dash_test.py` |
| controlling PTY + job control | `make test-ptyjob`, `make test-dash-job` |
| native parent -> Linux child bridge | `make test-native-linux` |
| dcookie + sysfs + kexec handover | `make test-kexec` |
| bounded perf software counters/groups/inherit/no-PMU | `make test-perf` |
| `/dev` devtmpfs + evdev | `make test-evdev` |
| ring-3 security probes | `make test-security` |
| real bash builtins / zsh modules | `make test-bash-plugins`, `make test-zsh-module` |

## Inputs

- host `gcc` with both static and dynamic glibc development files;
- `ld-linux-x86-64.so.2` and `libc.so.6` (the test injects them);
- `python3`, `hostfs`, QEMU; OVMF only for the firmware modes that request it;
- a writable temporary directory (`TEST_TMPDIR`, default `/dev/shm`; use
  `/tmp` when the sparse FFS2 images do not fit).

The freestanding fixture is built by the kernel target itself. The probe
sources and their expected markers are the authority for what each gate
checks; `syscall-matrix.tsv` records which probe references which syscall.

## What is not proven

- The ABI is a bounded subset. The 18 dispatch-`ENOSYS` entries are the
  removed/config-out set; map_shadow_stack and the removed module numbers
  classify the absent facility, fanotify is a bounded live notification class,
  and perf/bpf/userfaultfd, protection keys, Landlock, memfd_secret and the LSM
  attribute calls have bounded live implementations (perf counting-only). See
  `docs/LINUX_ABI.md` §12.
- No X11 or Firefox window is proven. Firefox `firefox-bin --version` runs;
  page/window/NSS-open remain open (see `docs/COMPAT.md`).
- Tests run under QEMU TCG. They do not validate physical hardware or a
  complete Linux userspace.  QEMU 8.2 TCG does not advertise AVX-512, so
  `avx512_probe` reports `AVX512-SKIP` there; the x86-64-v4 static-glibc path
  is verified on an AVX-512 KVM host, where `glibc_modern_probe` must print
  `GLIBC-MODERN-OK static`.
