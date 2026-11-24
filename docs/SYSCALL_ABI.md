# Native system-call ABI

FerrumOS native user code has its own syscall table; Linux tasks use the
separate table in [LINUX_ABI.md](LINUX_ABI.md). The kernel dispatches by
`Task.abi`, and neither entry can reach the other table. The canonical
definitions are `kernel/src/syscall.rs` (numbers and dispatch) and
`user/userlib.rs` (wire structures and wrappers).

**Status:** stable within the current native ABI; numbers are append-only,
except 66, which is retired and never dispatched. Native ABI v2 (`syscall`) is
the preferred entry; v1 (`int 0x80`) remains supported for old binaries and
ABI comparisons.

## Entry paths

| Entry | Registers | Notes |
|---|---|---|
| ABI v2: `syscall` | `rax` = number, args `rdi/rsi/rdx/r10/r8/r9`, result `rax` | CPU switches to `TSS.rsp0`; `MSR_FMASK` clears `IF`; returns with `sysretq`. `rcx`/`r11` are clobbered by the architecture; all other registers are preserved. |
| ABI v1: `int 0x80` | same number/argument/return registers | Lean interrupt gate; `IF` is clear in the kernel and restored by `iretq`; only `rax` changes. |

Both paths call the same `dispatch_raw` body. The Linux entry (`LSTAR`) checks
`Task.abi == 1`; the native entry checks `Task.abi == 0`. A native task that
tries the Linux entry gets `ENOSYS`, and a Linux task that tries `int 0x80`
gets `ENOSYS`.

Entry state for a native process: `RDI` = `argc`, `RSI` = `&argv[0]`, `RSP`
is 16-byte aligned and points at `argc`, then `argv[]`, a NULL, `envp[]`, and a
final NULL. `SYS_SPAWN_EX`, `SYS_EXEC` and `SYS_SPAWN_LINUX` fill `envp`;
legacy `SYS_SPAWN` and the kernel shell pass an empty environment.

## Error numbers

The native ABI has a compact errno space, not the Linux numbering:

| Value | Meaning |
|---:|---|
| `-1` | `EINVAL` |
| `-2` | `ENOMEM` |
| `-3` | `ENOENT` |
| `-4` | `EBADF` |
| `-5` | `EFAULT` |
| `-6` | `EAGAIN` |
| `-7` | `EINTR` |
| `-8` | `ENOSYS` |
| `-13` | `EACCES` |
| `-19` | `ENODEV` |
| `-20` | `ENOTDIR` |
| `-21` | `EISDIR` |
| `-25` | `ENOTTY` |
| `-29` | `ESPIPE` |
| `-40` | `ELOOP` |

Filesystem/mount calls also return the Linux-style codes used by the shared
VFS: `-5 EIO`, `-16 EBUSY`, `-17 EEXIST`, `-28 ENOSPC`, `-30 EROFS`,
`-36 ENAMETOOLONG`, `-39 ENOTEMPTY`, `-95 EOPNOTSUPP`.

## User address space

`USER_BASE = 0x0000_0100_0000_0000` (1 TiB). Native images are static
`ET_EXEC` linked at `USER_BASE + 4 MiB`; they must use the large code model.

| Range | Use |
|---|---|
| `USER_BASE + 4 MiB` | ELF image (`p_vaddr` is absolute) |
| `USER_BASE + 28 MiB .. +30 MiB` | initial stack (2 MiB, guard below); `USER_STACK_TOP = USER_BASE + 30 MiB` |
| image end .. `USER_BASE + 28 MiB - 4 KiB` | `brk` heap |
| `USER_BASE + 32 MiB - 4 KiB` .. vDSO | anonymous `mmap` window |
| `USER_BASE + 64 MiB - 4 KiB` | read-only vDSO page |
| `USER_BASE + 64 MiB` | hard user-VA limit (`USER_LIMIT`) |
| `0x2000_0000_0000` (2 TiB) | framebuffer mapping from `fb_map` |

`munmap` rejects addresses below the mmap base, and `brk`/`mmap` stop below the
vDSO, so the vDSO page cannot be unmapped through the native ABI. User pages
are NX except executable image pages; SMEP/SMAP/NX are enabled when the CPU
advertises them.

## vDSO page (version 3)

Every native task gets one read-only page at `USER_VDSO_BASE`. It is filled at
spawn/exec and refreshed on context switches and time/identity syscalls. The
layout is a `repr(C)` `NativeVdso` (160 bytes used of the page):

```c
struct NativeVdso {
    u64 magic_version;        /* 0x0000_0003_4653_5246 ("FRSF", v3) */
    u32 pid, ppid, uid, gid;
    u64 uptime_ms;            /* PIT milliseconds at refresh */
    u64 ticks;                /* PIT ticks, HZ = 1000 */
    u64 tsc_hz;
    u64 tsc_at_update;
    u64 mono_ns_at_update;
    u64 real_ns_at_update;
    u64 pit_ns_at_update;
    u64 ns_per_tsc_q32;
    u64 slew_q32;
    i64 slew_ppm;
    u64 extrap_max_ns;        /* 100 ms */
    u64 lead_max_ns;          /* 100 ms */
    u64 seq;                  /* seqlock, odd while refreshing */
    u64 _reserved[4];
};
```

Ring-3 code computes `mono_ns`/`real_ns` from the anchors plus a Q32 TSC rate
and a bounded slew correction. `seq` must be stable across the read. Versions 1
and 2 remain readable; v3 is what `user/userlib.rs` emits. `pid`/`ppid`/`uid`/
`gid` are fixed for the task lifetime and republished by `exec`.

Evidence: `kernel/src/user.rs` (`Vdso`, publish/refresh), `user/userlib.rs`
(`NativeVdso`, `clock_*_ns`), `make test-abi-perf`.

## Syscall table

| nr | name | arguments (`rdi, rsi, rdx, r10, r8, r9`) | result |
|---:|---|---|---|
| 0 | `exit` | code | does not return |
| 1 | `write` | fd, buf, len | bytes written |
| 2 | `read` | fd, buf, len | bytes read (blocks for console/pipe) |
| 3 | `getpid` | — | pid |
| 4 | `yield` | — | 0 |
| 5 | `sleep` | milliseconds | 0 |
| 6 | `uptime` | — | PIT milliseconds |
| 7 | `brk` | new break (0 = query) | current break |
| 8 | `open` | path, len, flags | fd >= 3 |
| 9 | `close` | fd | 0 |
| 10 | `ticks` | — | raw TSC |
| 11 | `getppid` | — | ppid |
| 12 | `uname` | buf, len | bytes copied |
| 13 | `kill` | pid, signal/code | 0 / `-ENOENT` |
| 14 | `wait` | pid | exit code; reaps child |
| 15 | `spawn` | path, len, stdout fd (`-1` = console) | pid |
| 16 | `readdir` | path, len, out, max | entry count |
| 17 | `stat` | path, len, `FsStat*` | 0 |
| 18 | `time` | buf, len | bytes of `YYYY-MM-DD HH:MM:SS\n` |
| 19 | `info` | `SysInfo*` | 0 |
| 20 | `fb_info` | `FbInfo*` | 0 |
| 21 | `fb_map` | — | user VA (2 TiB) |
| 22 | `input` | buf, max, timeout ms | event count |
| 23 | `mmap` | len, prot (1=write, 2=exec) | address |
| 24 | `munmap` | addr, len | 0 |
| 25 | `pipe` | `[i32; 2]*` | 0 |
| 26 | `random` | buf, len | bytes |
| 27 | `gui` | enable (0/1) | 0 |
| 28 | `ps` | out, max entries | entry count |
| 29 | `mkdir` | path, len | 0 |
| 30 | `unlink` | path, len | 0 |
| 31 | `write_file` | path, len, data, data_len | bytes (bounded whole-file helper) |
| 32 | `shutdown` | mode (0=poweroff, 1=reboot) | does not return |
| 33 | `socket` | domain (2=AF_INET, 1=AF_UNIX), type (1=TCP, 2=UDP), proto | fd >= 3 |
| 34 | `connect` | fd, sockaddr, len (16) | 0 |
| 35 | `send` | fd, buf, len, flags | bytes |
| 36 | `recv` | fd, buf, len, flags | bytes / 0 at EOF |
| 37 | `resolve` | host, len, out4 | 0 |
| 38 | `netinfo` | `NetInfo*` (64 bytes) | 0 |
| 39 | `mount` | source ptr/len, target ptr/len, flags (`bit0` = read-only) | 0 / negative errno |
| 40 | `umount` | target ptr/len | 0 / negative errno |
| 41 | `mounts` | `MountInfo*`, max entries | entry count |
| 42 | `rename` | old ptr/len, new ptr/len | 0 / negative errno |
| 43 | `clipboard_set` | data, len (max 4096) | bytes |
| 44 | `clipboard_get` | buffer, max | bytes copied |
| 45 | `lseek` | fd, offset `i64`, whence (0=SET, 1=CUR, 2=END) | new offset |
| 46 | `fstat` | fd, `FsStat*` | 0 |
| 47 | `ftruncate` | fd, size `u64` | 0 |
| 48 | `rmdir` | path, len | 0 |
| 49 | `chmod` | path, len, mode (low 12 bits) | 0 |
| 50 | `chown` | path, len, uid, gid (`-1` = unchanged) | 0 |
| 51 | `link` | old path/len, new path/len | 0 |
| 52 | `symlink` | target path/len, link path/len | 0 |
| 53 | `readlink` | path/len, buffer, size | bytes copied (no NUL) |
| 54 | `dup2` | oldfd, newfd | newfd |
| 55 | `spawn_ex` | `SpawnReq*` | pid |
| 56 | `exec` | `ExecReq*` | does not return on success |
| 57 | `spawn_linux` | `SpawnLinuxReq*` | Linux-ABI child pid |
| 58 | `ioctl` | fd, request, arg | driver result |
| 59 | `setsid` | — | session id |
| 60 | `getpgrp` | — | process group id |
| 61 | `getsid` | pid (0 = caller) | session id |
| 62 | `sigaction` | signal, `ferrum_sigaction*`, old* (0 = none) | 0 |
| 63 | `sigreturn` | — (handler restorer only) | restores context |
| 64 | `sigprocmask` | how (0/1/2), set, old | 0 |
| 65 | `wait_status` | pid (>0 or -1), flags, `u32*` | child pid / 0 |
| 66 | *(retired)* | — | was a duplicate `dup2`; use 54 |
| 67 | `setpgid` | pid (0 = caller), pgid (0 = pid) | 0 |
| 68 | `socketpair` | domain (1=AF_UNIX), type, proto, `[i32; 2]*` | 0 |
| 69 | `bind` | fd, `sockaddr_un*`, len | 0 |
| 70 | `listen` | fd, backlog | 0 |
| 71 | `accept` | fd, addr (0 = ignore), lenptr (0 = ignore) | fd >= 3 |
| 72 | `sendmsg` | fd, `msghdr*`, flags | bytes |
| 73 | `recvmsg` | fd, `msghdr*`, flags | bytes |
| 74 | `memfd_create` | name, name_len, flags | fd >= 3 |
| 75 | `mmap_fd` | fd, len, prot, flags, offset | user VA |
| 76 | `poll` | `pollfd*`, nfds, timeout ms | ready count |
| 77 | `clock_gettime` | clockid (0=realtime, 1=monotonic), `timespec*` | 0 |
| 78 | `readv` | fd, `iovec*`, count (max 8) | bytes |
| 79 | `writev` | fd, `iovec*`, count (max 8) | bytes |
| 80 | `pollset_register` | `pollfd*`, count (1..64), flags (0) | handle >= 0 |
| 81 | `pollset_wait` | handle, `u16*` revents, count, timeout ms | ready count |
| 82 | `pollset_free` | handle | 0 |
| 83 | `fork` | — | child pid in parent, 0 in child |
| 84 | `thread_create` | entry, arg, stack_top (16-aligned), tls_base | tid |
| 85 | `thread_join` | tid, `i32*` status (0 = none) | 0 |
| 86 | `thread_detach` | tid | 0 |
| 87 | `gettid` | — | unique tid (== pid when single-threaded) |
| 88 | `set_tls` | base | 0 |
| 89 | `get_tls` | — | FS base |
| 90 | `mmap_lazy` | len, prot | demand-zero user VA |
| 91 | `thread_exit` | code | worker-only; leader returns EINVAL |
| 92 | `futex` | addr, op (0 WAIT/1 WAKE/2 REQUEUE), val, timeout_ms, addr2, nr | op-specific |
| 93 | *(reserved for `mmap_at`)* | — | — |
| 94 | `mprotect` | addr, len, prot (M1: PROT_NONE on demand-zero pages only) | 0 / ENOTSUP |
| 95-96 | *(reserved for pread/msync)* | — | — |
| 97 | `thread_join_timeout` | tid, `i32*` status, timeout ms | 0 / ETIMEDOUT / ESRCH / EDEADLK |
| 98-127 | *(reserved)* | — | — |

`ioctl` (58) dispatches on descriptor kind: PTY termios/job control, `EVIOC*`
for `/dev/input/event*`, the bounded DRM command set for `/dev/dri/card0`,
console `TIOCGWINSZ`, and `FIONREAD` for sockets/pipes/memfds. There is no
separate device-ioctl syscall.

`readv`/`writev` use native 16-byte `iovec { u64 base; u64 len; }`, validate
each range against the user window, accept at most eight vectors and 1 MiB per
vector. `writev` writes each vector to completion unless an error occurs;
`readv` stops after a short read.

## Native fork, threads and futex

`fork` clones the calling process into a new PML4 with copy-on-write private
pages (writable leaves become COW, read-only private leaves COW_RO, object
pages stay shared, the vDSO gets a fresh identity page).  The descriptor table
is copied with `FD_CLOEXEC` flags, and brk/mmap/cwd/credentials/pgid/session,
signal dispositions and the blocked mask are inherited; pending signals are
cleared.  A worker may fork (the child contains only the calling thread and its
parent is the process's `tgid`).  Fork refuses a live DRM mapping (`ENODEV`).
Both native wait calls block on the child event; there is no polling delay.

`thread_create` shares the PML4, descriptor table and process-wide brk/mmap
cursor, and gives the child its own kernel stack, unique `tid`, FS base, FPU
state and signal pending/blocked state.  `getpid` returns `tgid`; `gettid`
returns `tid`.  `thread_exit` exits only the calling worker; `exit` (0) from
any thread terminates the whole process.  An unhandled fault also terminates
the process (exit code `0x80|vector`).  Join may be called by any thread of the
group, blocks with a per-target waiter, and `thread_join_timeout` adds a
relative timeout.  Unknown targets return ESRCH, self/leader join EDEADLK,
detached join EINVAL.  The userlib 64 KiB thread stacks carry a PROT_NONE guard
page and are cached after join.

`futex` is a native-only wait table keyed by `(pml4, address)`; it is separate
from the Linux futex implementation.  WAIT checks the expected value, blocks,
and returns 0/EAGAIN/ETIMEDOUT/EINTR; WAKE returns the number woken; REQUEUE
moves waiters.  The table is bounded at 256 waiters.  `mprotect` currently
supports only PROT_NONE on untouched demand-zero pages (guard pages); other
transitions return ENOTSUP.  Native ring-3 tasks remain BSP-pinned: no SMP
thread-speed claim is made.

## File descriptors and open flags

The live descriptor table is dynamic: `kernel/src/fdtable.rs` defines
`FD_SOFT_DEFAULT = 1024` and `FD_HARD_MAX = 65536`. Descriptors reference a
refcounted `OpenFile` description, so `dup2`/`fork` share offsets and flags.
The descriptor table is per address space, and `CLONE_FILES` shares it for
Linux threads.

`open` flags: `O_RDONLY=0`, `O_WRONLY=1`, `O_RDWR=2`, `O_CREAT=0x40`,
`O_NOCTTY=0x100`, `O_TRUNC=0x200`, `O_APPEND=0x400`, `O_NONBLOCK=0x800`,
`O_DIRECTORY=0x10000`, `O_NOFOLLOW=0x20000`, `O_CLOEXEC=0x80000`.
`O_CREAT` uses mode `0666` filtered by umask. `O_TRUNC` requires write access.
`O_NOFOLLOW` returns `ELOOP` for a symlink. `O_DIRECTORY` returns `ENOTDIR`
for a non-directory; opening a directory without it returns `EISDIR`.

`read`/`write` serve stdio, pipes, AF_INET/AF_UNIX sockets, regular files,
memfds, devfs descriptors (evdev, DRM, console) and PTYs. `lseek` on a
pipe/socket returns `ESPIPE`. `write_file` remains the bounded whole-file
helper; `write` on a file descriptor is the streaming path.

Native `mmap` is anonymous. Shared memfd/file and DRM dumb-buffer mappings use
`mmap_fd`; `munmap` never frees pages owned by a shared object.

## Spawn, exec and Linux children

```c
struct SpawnReq {              /* SYS_SPAWN_EX */
    u64 path_ptr, path_len;
    u64 argv_ptr, argc;
    u64 envp_ptr, envc;
    i32 stdin_fd, stdout_fd, stderr_fd;  /* -1 = inherited */
    u32 flags;                            /* must be 0 */
};

struct ExecReq {               /* SYS_EXEC, 56 bytes with padding */
    u64 path_ptr, path_len, argv_ptr, argc, envp_ptr, envc;
    u32 flags;                 /* padding ignored */
};

struct SpawnLinuxReq {         /* SYS_SPAWN_LINUX, 64 bytes */
    u64 path_ptr, path_len, argv_ptr, argc, envp_ptr, envc;
    i32 stdin_fd, stdout_fd, stderr_fd;
    u32 flags;
};
```

The kernel accepts up to 64 argv/envp strings of 4096 bytes each; the
`userlib` helper builds at most 32. The child inherits the caller's
non-`CLOEXEC` descriptors; the three stdio slots are then replaced with the
named caller descriptors. `spawn` and `spawn_ex` load only native static
`ET_EXEC` images. `SYS_EXEC` replaces the calling native task in place
(preserving pid/tgid/parent/pgrp/session/credentials/CPU) and closes
`FD_CLOEXEC` descriptors before returning to the new image. `spawn_linux`
creates a Linux-ABI child, including static, dynamic and PIE ELFs through the
in-tree ld.so. There is no native `fork`/`vfork`.

`SYS_KILL` accepts signal numbers `0..=64`; larger values retain the historical
`kill(pid, exit_code)` behavior.

## Registered poll sets

`pollset_register` snapshots up to 64 `pollfd` entries, resolves each
descriptor once, pins its `OpenFile`, and returns a per-address-space handle.
`pollset_wait` evaluates the pinned descriptions without a per-descriptor
fd-table lookup; `pollset_free` drops the pins. `close` and the replacing half
of `dup2` invalidate matching entries immediately (they report `POLLNVAL` and
drop their pin). Handles are not inherited by `spawn`; `exec` and task exit
destroy them. Four sets per process is the current bound. The native poll path
is independent of Linux `poll`/`epoll`.

## Structures

All are `repr(C)` and little-endian.

```c
struct FbInfo {                 /* 48 bytes */
    u64 addr; u32 width, height, pitch, bpp;
    u32 red_mask, green_mask, blue_mask, present;
    u64 _pad;
};
struct SysInfo {                /* 72 bytes */
    u64 uptime_ms, total_mem, free_mem, used_mem, tsc_hz;
    u32 cpu_count, tasks, fb_width, fb_height, fb_pitch, fb_bpp, gui, _pad;
};
struct Dirent {                 /* 80 bytes */
    char name[64]; u8 kind; u8 _pad[7]; u64 size;
};
struct FsStat { u64 size; u32 kind; u32 _pad; };          /* 16 bytes, kind 1=dir */
struct PsEntry {                /* 64 bytes */
    u32 pid, ppid; u64 cpu_ticks;
    u8 state, user, prio, _pad; char name[32]; u8 _pad2[8];
};
struct InputEvent {             /* 12 bytes */
    u8 kind; u8 code; u8 scancode; u8 pressed;
    u8 buttons; u8 _pad; i16 dx; i16 dy;
};
struct MountInfo {              /* 112 bytes */
    char point[64]; char source[24];
    u8 kind;                    /* 0 memfs, 1 FerrumFS, 2 FAT32, 3 FerrumFS2 */
    u8 rw; u8 _pad[2]; u32 refs;
    u64 free_bytes, total_bytes;
};
```

`PsEntry.state`: 1 ready, 2 running, 3 blocked, 4 sleeping, 5 zombie.

`InputEvent.kind`: 1 key, 2 relative mouse, 3 absolute mouse. For keys,
`code` is ASCII for printable keys or `0x80` up, `0x81` down, `0x82` left,
`0x83` right, `0x0d` enter, `0x08` backspace, `0x09` tab, `0x1b` escape;
`scancode` is the raw make code; `pressed` is 1 for make and 0 for break.
Relative mouse `dy` is positive up. Buttons: bit 0 left, 1 right, 2 middle.
Absolute events use `dx`/`dy` as coordinates in the framebuffer.

`fb_info` returns the physical address, geometry, pitch and channel masks.
`fb_map` maps the live framebuffer read-write at 2 TiB and returns that VA.
The mapping is device memory and must not be unmapped; the kernel frees only
its page tables at process exit. The graphical path requires 32 bpp.

## Terminals and job control

`open` on `/dev/ptmx`, `/dev/pts/N`, `/dev/pts/ptmx` and `/dev/tty` returns a
native PTY descriptor that `read`, `write`, `close`, `dup2` and `ioctl`
understand. The terminal ABI, `ferrum_sigaction`, the signal frame and
wait-status encoding are described in [SHELL.md](SHELL.md). Native job control
uses `setsid`/`getpgrp`/`getsid`/`setpgid`, `TIOCSPGRP`/`TIOCGPGRP`,
`wait_status` flags and `SIGSTOP`/`SIGTSTP`/`SIGCONT`.

## Mount syntax

`mount` source is `ata0m`, `ata0s`, `ata1m`, `ata1s`, `ahciN` or `nvme0`,
optionally with `:N` for MBR/GPT partition `N` (`:0` = whole disk). Flags other
than bit 0 are rejected with `EINVAL`. The mount point is auto-created only
when its parent exists; a failed mount removes the directory it created.
`umount` returns `EBUSY` for open files, child mounts or a non-empty root
directory. See [FILESYSTEM.md](FILESYSTEM.md).

## Notes and limits

- User buffers are copied through validated page tables; an unmapped or
  out-of-window pointer returns `EFAULT`.
- Native `brk`/`mmap` are the memory primitives; demand-zero `mmap_lazy` is
  used for thread stacks and guard pages are `mprotect(PROT_NONE)`.  Native
  fork/threads share the table above; native futex is separate from Linux.
- Native `SYS_RANDOM` uses the kernel ChaCha20 CSPRNG (see
  [SECURITY.md](SECURITY.md)).
- The native table is not a Linux compatibility surface. Linux tasks use the
  numbers and structures in [LINUX_ABI.md](LINUX_ABI.md).
