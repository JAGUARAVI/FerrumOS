> **Status (current tree):** L0, L1 and the dynamic ET_EXEC/PIE path have
> passed on FerrumOS via `make test-linux` (freestanding fixture, static glibc,
> non-PIE dynamic glibc, default-PIE glibc through the in-tree ld.so). The same
> target now also runs `tests/linux/fdtable.c` (200 fds, dup/dup2/dup3,
> close_range, CLOEXEC, EMFILE, pthread fd sharing; `docs/FDTABLE.md`),
> `tests/linux/demand_mmap.c` (PMM-proven lazy anonymous mmap, zero faults,
> mincore/mprotect/mremap/madvise and `/proc/self/maps`),
> `tests/linux/cow_fork.c` (COW isolation, memfd/shared-anon isolation,
> leak-free fork cycles; `docs/DEMAND_PAGING.md`),
> `tests/linux/vma_fork.c` (7200 live VMAs, mprotect splits, COW fork,
> unmap and 12 leak-free fork cycles past the retired 4096-entry table) and
> `tests/linux/ipc_test.py` (129 IPC checks: AF_UNIX, SCM_RIGHTS, memfd,
> MAP_SHARED, PTY/termios, pipe2/poll; `docs/IPC_ABI.md`).
>
> Process gates (run directly; QEMU TCG is the machine booting FerrumOS):
>
> * `python3 tests/linux/process_test.py` — static C fork/wait4/WNOHANG,
>   memfd-fork sharing, pipe2+dup2, static execve, close-on-exec, `#!`,
>   SIGUSR1/SIGCHLD/SIGPIPE/SIGTERM, eventfd/epoll/timerfd/poll, plus a
>   BusyBox `sh` pipeline, `>`/`>>` redirection and external applet.
> * `python3 tests/linux/dash_test.py` — a static launcher execve()s the host
>   PIE `/usr/bin/dash` through the in-tree `ld.so`; dash runs a pipeline,
>   redirection and an external BusyBox applet.
>
> The "Pending" markers below are the original gate plan and are kept for the
> remaining work. Firefox/Zen still do not run; see `docs/LINUX_ABI.md` and
> `docs/PROCESS_ABI.md`.
>
> The linuxabi3 audit added `tests/linux/abi_gap_probe.c` (rseq,
> epoll_pwait2, faccessat2, fchmodat2, sched_getparam/getscheduler/
> setparam/setscheduler) to `make test-linux`, plus
> `tests/linux/syscall-matrix.tsv`, generated from `numbers.rs` + the live
> dispatch by `python3 tests/linux/syscall_matrix.py`. `make test-linux`
> runs the generator with `--check`, so the matrix cannot silently go stale.
>
> The namespace milestone adds `tests/linux/ns_probe.c`, also run by
> `make test-linux`: mount/UTS/PID/IPC `unshare`, `setns` through
> `/proc/<pid>/ns/*`, a private FFS2 mount that the parent cannot see, UTS
> nodename isolation/inheritance, local PID 1/2 translation, and negative
> `EINVAL`/`EBADF`/`ENODEV` cases.  It uses the free `ata1m` scratch FFS2
> volume before the timestamp probe mounts it, and unmounts before exiting.
>
> The sysfs milestone adds `tests/linux/sysfs_probe.c`, also run by
> `make test-linux`: synthetic `/sys` directory traversal, live network,
> block, character-device and DRM discovery, `/sys/dev/{char,block}` links,
> `stat`/`lstat`/`statx` follow/no-follow, `lseek`/short reads, and
> `ENOENT`/`EISDIR`/`ENOTDIR` plus read-only permission checks.

# Linux ABI integration test plan

This directory contains the **kernel-side** Linux-ABI integration gates. The
host-only ABI models live in `compat/`; these probes boot FerrumOS and execute
real glibc/static/dynamic Linux binaries as Linux tasks. The status block above
is current: `make test-linux` runs them under QEMU TCG, not a Linux kernel or
VM. A non-QEMU hardware run still requires the physical-machine validation
described in `docs/ROADMAP.md` P7.

## Preconditions

1. `compat/run-all.sh` passes (379 syscall numbers, 137 specs, 28 host tests,
   fixture valid, no_std compile, layout projection).
2. `python3 compat/kernel_layout_check.py` reports current `fits below 4 MiB:
   True` (8 GiB bitmap + 8 GiB PDS, 460 KiB spare) and
   `physical_hole_4_16m_reserved_in_pmm: True`.
3. `mod linux_abi;` is in `main.rs` and the real kernel build includes it.
   **Done during the foundation run.** Add `src/linux_abi/*.rs` to
   `KERNEL_SRCS` in the Makefile so `make` rebuilds when the module changes
   (the current wildcard is `src/*` only).
4. The Linux PML4 self-check passes at boot. **Pending.**
5. `Task.abi == Linux` is distinguishable from native tasks. **Pending.**

## Gate L0: fixture on FerrumOS (no libc)

Command/expected (serial):

```
run /bin/linux-hello
FerrumOS linux ABI fixture: hello from a static Linux ELF at 0x400000
fixture: write/exit syscall path complete
[exit 0]
```

Checks:

* the task uses the Linux `syscall` entry, not `int 0x80`;
* `%rsp` at entry points at `argc`, 16-byte aligned;
* `write(1, ...)` copies from user memory at 0x401000 (the string) and
  `exit(0)`/`exit_group(0)` terminates;
* a timer interrupt during the task does not fault (Linux CR3 has kernel
  text/bss/stack and PML4[256]);
* the parent observes exit status 0;
* no `[user fault]`/panic on serial.

This gate is deliberately before glibc: it proves the low window, auxv/stack,
user copies at 0x400000, and CR3 switching without the confounder of TLS.

## Gate L1: static glibc hello

Build a `-static -no-pie` glibc hello (no `PT_INTERP`) and install it in the
rootfs. Expected output and exit 0. Required syscalls:

```
arch_prctl set_tid_address set_robust_list rseq(-ENOSYS ok)
brk mmap mprotect munmap
openat read write close fstat
uname getrandom clock_gettime
rt_sigaction rt_sigprocmask
exit_group
```

Proof points: FS base/TLS, glibc startup, `brk`/`mmap`, RELRO `mprotect`, and
errno signs. If this fails, do not attempt the dynamic loader.

## Gate L2: static pthreads

A 4-thread join test, static glibc. Required:

```
clone(CLONE_VM|...|CLONE_SETTLS|CLONE_CHILD_CLEARTID)
futex WAIT/WAKE/WAIT_BITSET
arch_prctl(ARCH_SET_FS)
set_robust_list / get_robust_list
rt_sigprocmask / rt_sigaction
```

Proof points: per-thread FS base, futex blocking/wakeup, tid clear + futex
wake on exit, no corruption of the shared counter, exit 0.

## Gate L3: dynamic glibc hello

A normal dynamic hello with `PT_INTERP=/lib64/ld-linux-x86-64.so.2`.
Required additionally:

```
mmap file-backed (MAP_PRIVATE) of ld.so/libc
mprotect RELRO/segment permissions
AT_BASE/AT_PHDR/AT_ENTRY correctness
dlopen(libm.so) or a second shared library
munmap madvise mremap
```

Proof points: loader maps the interpreter and libc, relocates, jumps to
`AT_ENTRY`, program exits 0. This is the first real `ld.so` gate.

## Gate L4: profile/filesystem

Create a directory, SQLite DB, lock file, rename, symlink, fsync, truncate,
list. Required:

```
mkdir rename rmdir unlink symlink readlink
openat statx newfstatat getdents64
fcntl(F_SETLK/F_GETLK/F_DUPFD/F_GETFD/F_SETFD)
fsync fdatasync ftruncate fallocate
memfd_create mmap(MAP_SHARED) ftruncate
```

Proof points: a profile-like tree can be created, locked and reopened after
`fsync`; no 4 KiB write cap.

## Gate L5: IPC/event loop

A socketpair test with fd passing, epoll timeout, eventfd wakeup, timerfd
expiry, signalfd delivery. Required:

```
socketpair(AF_UNIX, SOCK_STREAM)
sendmsg/recvmsg with SCM_RIGHTS
epoll_create1/epoll_ctl/epoll_wait
eventfd2 timerfd_create/settime signalfd4
pipe2 poll close_range
```

Proof points: an fd sent over a socket is usable by the receiver; epoll
returns the right event; no busy loop.

## Gate L6: display

A minimal X11 client (`xeyes`/`xclock`) or GTK3 demo window on the FerrumOS
framebuffer. Required: an X11 server or Wayland compositor, AF_UNIX,
shared memory, input, software Cairo. Proof: window renders and responds to
PS/2 input; screenshot captured from FerrumOS.

## Gate L7: Firefox headless

```
HOME=/tmp/home XDG_RUNTIME_DIR=/tmp/run MOZ_HEADLESS=1 \
  firefox --headless --screenshot /tmp/ff.png about:blank
```

Expected: a valid PNG. Required: all of L0–L5, GTK3/fonts/NSS/profile,
`getrandom` CSPRNG, `statx`, `memfd`, `epoll`, `futex`, `clone`, `execve`,
`wait4`, `prctl`, `seccomp` (strict + classic-BPF filters), POSIX timers.
This is still **not** a browser UI
and not proof of Firefox on FerrumOS until the transcript exists.

## Gate L8: Firefox windowed / Zen

Local HTML page in a window, then navigation; Zen with the same stack. Do not
claim success before the screenshot and serial transcript exist.

## Test data

`required-syscalls.txt` is the 100-syscall set observed in the host headless
run (a lower bound; the display path adds X11/Wayland/shm calls). Use it as a
checklist, not as an exact trace of FerrumOS.

`fixture-expected.txt` records the host fixture's exact ELF facts and output.
