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

The current matrix reports **379 table entries, 332 live, 47 `ENOSYS`, 276 with
a direct probe reference, 100 required-headless calls**. The matrix is a
contract check, not a claim of Linux completeness.

## Probe coverage

`abi_test.py` builds and runs: static and glibc fixtures, static/dynamic/PIE
hellos, `brk`, high `mmap`, `mm_probe`, `demand_mmap`, `cow_fork`,
`vma_fork`, `pagecache_probe`, `pidfd_probe`, `time_probe`, `at_probe`,
`statx_probe`, `select_probe`, `inotify_probe`, `cwd_probe`, `lock_probe`,
`statfs_probe`, `random_probe`, `unlink_open_probe`, `fdtable`, `perm_probe`,
`link_probe`, `utime_probe`, `passwd_probe`, `modern_probe`,
`seccomp_probe`, `sec_probe`, `timer_probe`, `admin_probe`, `proc_probe`,
`sysfs_probe`, `abi_gap_probe`, `ns_probe`, `data_movement_probe`,
`fileabi_probe`, `io_uring_probe` and `procabi_probe`.

Related gates that are not part of `make test-linux`:

| Gate | Command |
|---|---|
| glibc pthreads, clone/futex/TLS | `make test-threads` |
| fork/exec/wait4/signals/epoll/eventfd/timerfd | `python3 tests/linux/process_test.py` |
| user fault → Linux signal (incl. `#PF` → SIGSEGV) | `python3 tests/linux/fault_signal_test.py` |
| PIE dash pipelines/redirection/external applets | `python3 tests/linux/dash_test.py` |
| controlling PTY + job control | `make test-ptyjob`, `make test-dash-job` |
| native parent -> Linux child bridge | `make test-native-linux` |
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

- The ABI is a bounded subset. The 47 `ENOSYS` entries include BPF, perf,
  userfaultfd, pkeys, Landlock, fanotify, ptrace and the new mount API; see
  `docs/ROADMAP.md`.
- No X11 or Firefox window is proven. Firefox `firefox-bin --version` runs;
  page/window/NSS-open remain open (see `docs/COMPAT.md`).
- Tests run under QEMU TCG. They do not validate physical hardware or a
  complete Linux userspace.
