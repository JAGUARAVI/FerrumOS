# musl for the FerrumOS native ABI

This directory ports musl 1.2.5 (complete ISO C11 + POSIX.1-2008 surface) to
FerrumOS's native system-call table.  It is not a subset wrapper: the
unmodified musl sources under `../src` and `../include` provide the C library,
and only the syscall transport is replaced.

## What replaces what

| musl expectation | FerrumOS implementation |
|---|---|
| `arch/x86_64/syscall_arch.h` issuing Linux numbers | `ferrum/syscall_arch.h` issuing **native ABI v2** numbers (0..=109) through `syscall` |
| `arch/x86_64/crt_arch.h` `_start` | `ferrum/crt_arch.h` native entry (RSP -> argc/argv/envp) |
| Linux `struct stat` / `dirent` wire layout | `ferrum/kstat.h` + `ferrum/stat.c` translate native `FsStat`/`FsMeta` |
| Linux `open` flags | translated in `ferrum/syscall_arch.h` (`O_*` remap) |
| `mmap(addr,len,prot,flags,fd,off)` | native `SYS_MMAP(length, prot)` + arena bias |
| `clone` + `pthread` | native `SYS_THREAD_CREATE` / `SYS_FUTEX` |
| `syscall(SYS_getrandom)`, etc. | per-number translation in `ferrum/translate.c` |

## Deliberate gaps

The native ABI has no `fork`+`exec` of a *native* image through a single
`execve`; `SYS_EXEC` exists but replaces the image in place.  musl's `fork`
uses native `SYS_FORK`; `execve` uses `SYS_EXEC`.  `system()` and `popen()`
work through native `SYS_SPAWN_EX`.

The native ABI has no POSIX shared-memory/semaphore/`mq_*` kernel objects.
Those musl functions return `ENOSYS` instead of pretending, and this is
listed as a non-claim in `docs/TOOLCHAIN.md`.
