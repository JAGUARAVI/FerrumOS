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
| `-41` | `ENETDOWN` (`SYS_NETCTL` DHCP with the carrier down; `SYS_PING` link down) |
| `-90` | `EMSGSIZE` (`SYS_PING` payload over the datagram cap) |
| `-101` | `ENETUNREACH` (`SYS_PING` no IPv6 source/route) |
| `-113` | `EHOSTUNREACH` (`SYS_PING` no ARP/NDP reply) |

Filesystem/mount calls also return the Linux-style codes used by the shared
VFS: `-5 EIO`, `-16 EBUSY`, `-17 EEXIST`, `-28 ENOSPC`, `-30 EROFS`,
`-36 ENAMETOOLONG`, `-39 ENOTEMPTY`, `-95 EOPNOTSUPP`.

**Known collision:** `mount::errno(Error::NotFound)` is `-2`, the same number
as native `ENOMEM`, while native `ENOENT` is `-3`.  `SYS_STAT` reports a
missing path as `-3` (it maps every lookup failure to `ENOENT`), but
`SYS_OPEN`, `SYS_UNLINK`, `SYS_RMDIR`, `SYS_MKDIR`, `SYS_RENAME` and
`SYS_CHMOD` return the VFS value `-2`.  Callers that want "path does not
exist" must accept both; the SDK's `ferrum_errno_is_missing()` does, and
`user/programs/{cp,find,mkdir,edit}.rs` already test both.  Changing the
value would be a native ABI break, so it is documented rather than silently
rewritten.

## User address space

`USER_BASE = 0x0000_0100_0000_0000` (1 TiB). Native images use one of three
shapes, all large-code-model:

* **static `ET_EXEC`** linked at `USER_BASE + 4 MiB` (absolute `p_vaddr`, the
  historical form);
* **static-PIE `ET_DYN`** linked at virtual address 0 with no `PT_INTERP`; the
  kernel maps it at `USER_BASE + 4 MiB` and applies its `R_X86_64_RELATIVE`
  relocations in place;
* **dynamically linked `ET_DYN`** linked at 0 with `PT_INTERP=/bin/ld-ferrum`;
  the kernel maps it at `USER_BASE + 8 MiB`, maps the native loader at
  `USER_BASE + 4 MiB` and runs the loader.

| Range | Use |
|---|---|
| `USER_BASE + 4 MiB` | static image, static-PIE image or the `PT_INTERP` loader |
| `USER_BASE + 8 MiB` .. `< +26 MiB` | `PT_INTERP` executable image |
| `USER_BASE + 26 MiB` | static TLS data block (`PT_TLS`) plus one TCB page; thread pointer at the TCB start |
| `USER_BASE + 28 MiB .. +30 MiB` | initial stack (2 MiB, guard below); `USER_STACK_TOP = USER_BASE + 30 MiB` |
| image end .. `USER_BASE + 26 MiB` | `brk` heap |
| `USER_BASE + 32 MiB - 4 KiB` .. startup page | anonymous `mmap` window |
| `USER_BASE + 64 MiB - 8 KiB` | `PT_INTERP` startup handoff page (one page, dynamic images only) |
| `USER_BASE + 64 MiB - 4 KiB` | read-only vDSO page |
| `USER_BASE + 64 MiB` | hard user-VA limit (`USER_LIMIT`) |
| `0x2000_0000_0000` (2 TiB) | framebuffer mapping from `fb_map` |

`munmap` rejects addresses below the mmap base or past the startup page, and
`brk`/`mmap` stop below the startup page, so neither the handoff page nor the
vDSO can be unmapped through the native ABI. The `mmap` window itself is
reclaimed: `munmap` returns its range to a per-task 4 KiB-granule occupancy
bitmap and the next `mmap`/`mmap_fd` first-fits into the lowest reusable hole
(see "The native mmap arena reclaims unmapped ranges"). User pages are NX
except executable image pages; SMEP/SMAP/NX are enabled when the CPU
advertises them.

## Initial stack and auxiliary vector

The native initial stack is, from the lowest address:

```text
[argc][argv0..argvN-1][NULL][envp0..envpM-1][NULL][auxv pairs...][strings...]
```

`RDI=argc` and `RSI=&argv[0]` at entry, and `RSP` points at `argc`.
`user/userlib.rs` stops the envp scan at the NULL terminator, so the auxv pairs
are invisible to programs that predate them. The native auxv currently emits
`AT_PAGESZ`, `AT_PHDR/AT_PHENT/AT_PHNUM` (only when the ELF header is inside
the first `PT_LOAD`, i.e. the ET_DYN shapes), `AT_BASE` (loader base, 0 for
static images), `AT_ENTRY`, `AT_FLAGS`, `AT_UID`, `AT_EUID`, `AT_GID`,
`AT_EGID`, `AT_SECURE`, `AT_FERRUM_LOAD_TSC` (private, TSC at spawn start) and
`AT_FERRUM_KERNEL_CYCLES` (private, kernel load cycles), terminated by
`AT_NULL/0`.

## Native static TLS

A native image may carry one `PT_TLS`. The kernel allocates
`align_up(p_memsz, p_align)` bytes of data at `USER_TLS_BASE`, copies
`p_filesz` from the file, zero-fills the rest, maps one further zeroed page as
the TCB, and sets `FS.base` to the start of that TCB (x86_64 variant II: a
variable at TLS offset `o` is at `TP - block + o`).

The TCB page exists because both TLS access shapes compilers emit must work:
`fs:[sym@TPOFF]` (one instruction) and `mov %fs:0, %reg` followed by a
negative `@TPOFF` (clang's large code model). `%fs:0` holds the thread pointer
itself, so an image that reads the thread pointer before adding an offset
reaches the block instead of faulting at `CR2 == -@TPOFF`. The SDK's clang
TLS sample found this page missing; it is now mapped and self-referencing, and
`user/native_ld/probe_common.rs` checks both shapes.

`@TPOFF` is resolved by the linker for static ET_EXEC and static-PIE images.
Shared objects with `PT_TLS`, and TLS relocations in a shared object, are
rejected in this milestone; there is no dynamic TLS (`__tls_get_addr`) yet.
`exec` installs the new image's `FS.base` in the live MSR because the exec'd
entry runs before any context switch.

## Native dynamic linking (`ET_DYN` + `PT_INTERP`)

The native loader is `/bin/ld-ferrum`, an ordinary static native `ET_EXEC`
that uses only the native syscall table. The kernel maps it at
`USER_BASE + 4 MiB` and, for a dynamic executable, writes a
`NativeStartup` record at `USER_BASE + 64 MiB - 8 KiB`. The loader uses
`AT_BASE == USER_BASE + 4 MiB` to distinguish an interpreter run from a
direct `/bin/ld-ferrum` invocation, which exits 126 instead of touching the
unmapped handoff page. The record is:

```c
struct NativeStartup {
    u64 magic;              /* "FERRUMDL" little endian */
    u64 version;            /* 1 */
    u64 flags;
    u64 load_tsc;           /* TSC at spawn start */
    u64 tsc_hz;
    u64 main_bias;          /* added to every link-time vaddr */
    u64 main_base, main_end;
    u64 main_entry;
    u64 main_phdr, main_phnum, main_phentsize;
    u64 main_dynamic;       /* absolute DT_DYNAMIC address */
    u64 main_argc, main_argv, main_rsp, main_brk;
    u64 interp_base, interp_entry;
    u64 stack_top, stack_size, vdso;
    u64 tls_tp, tls_size;
    u64 _reserved[4];
};
```

The loader reads the executable's `.dynamic`, maps each `DT_NEEDED` shared
object with native `open` + `mmap_fd` (text `MAP_SHARED|PROT_EXEC` through the
page cache, data `MAP_PRIVATE|PROT_WRITE`), applies relocations, and jumps to
`main_entry` with `RDI=argc`, `RSI=argv` and the kernel-built `RSP`. Search
order for a needed name is `/lib`, `/disk/lib`, `/bin`, `/disk/bin`.

Supported shared objects are `ET_DYN` linked at 0 with at most two
page-aligned `PT_LOAD`s (text then data), a SysV `DT_HASH`, `DT_RELA`, and
`R_X86_64_RELATIVE`, `R_X86_64_64`, `R_X86_64_GLOB_DAT` and
`R_X86_64_JUMP_SLOT` relocations. `DT_NEEDED` recursion is bounded to 8
objects. `R_X86_64_JUMP_SLOT` is resolved eagerly by default; passing `lazy`
as the executable's `argv[1]` leaves PLT slots unresolved until first call,
where the loader's `native_lazy_resolver` patches the slot and tail-jumps to
the target. `R_X86_64_COPY`, `IRELATIVE`, `TEXTREL`, `REL` (not `RELA`), GNU
hash, DSO TLS and constructors are not implemented. `mkinitrd.py` still only
packs static ET_EXEC programs, so dynamic/static-PIE images are injected into
FFS2 by tests in this milestone.

Evidence: `kernel/src/elf.rs`, `kernel/src/user.rs`, `user/native_ld/`,
`user/validate.sh`, `tests/nativeabi/nativedyn_test.py`.

## vDSO page (version 3)

Every native task gets one read-only page at `USER_VDSO_BASE`. It is filled at
spawn/exec and refreshed on context switches and time/identity syscalls. The
layout is a `repr(C)` `NativeVdso` (160 bytes used of the page):

```c
struct NativeVdso {
    u64 magic_version;        /* 0x0000_0003_4653_5246 ("FRSF", v3) */
    u32 pid, ppid, uid, gid;
    u64 uptime_ms;            /* monotonic ms (TSC after calibration) */
    u64 ticks;                /* monotonic ms alias, HZ = 1000 (TSC-calibrated) */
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
| 6 | `uptime` | — | monotonic milliseconds |
| 7 | `brk` | new break (0 = query) | current break |
| 8 | `open` | path, len, flags | fd >= 3 |
| 9 | `close` | fd | 0 |
| 10 | `ticks` | — | raw TSC |
| 11 | `getppid` | — | ppid |
| 12 | `uname` | buf, len | bytes copied |
| 13 | `kill` | pid, signal/code | 0 / `-ENOENT` |
| 14 | `wait` | pid | exit code; reaps child |
| 15 | `spawn` | path, len, stdout fd (`-1` = console) | pid |
| 16 | `readdir` | path, len, out, max = `READDIR_V2 \| entries` (<= 4096) | entry count |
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
| 31 | `write_file` | path, len, data, data_len (<= 64 KiB) | bytes (bounded whole-file helper) |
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
| 98 | `cred` | op (GET/SET/DERIVE/REVOKE/LIST), `NativeCredV1*`, handle(s) | op-specific |
| 99 | `session` | op (JOIN/LEAVE/GET), `NativeSessionV1*`, authority | op-specific |
| 100 | `audit` | op (APPEND/READ), `NativeAuditEventV1*`, count, seq, authority | seq / count |
| 101 | `peercred` | fd, `NativePeerCredV1*`, len (>= 64) | 0 / ENOSYS |
| 102 | `netctl` | `NetCtlReq*` (40 B), `NetCtlResp*` (64 B) | 0 / negative errno |
| 103 | `hostname` | op (0 GET/1 SET), `HostnameBuf*` (80 B) | 0 / negative errno |
| 104 | *(reserved for networking)* | — | — |
| 105 | `stat_meta` | path, len, `FsMeta*` (80 B; caller sets version/total_size/flags) | 0 / negative errno |
| 106 | `chdir` | path, len | 0 / negative errno |
| 107 | `getcwd` | buf, len | bytes written (excludes NUL) / ERANGE |
| 108 | `mmap_info` | `MmapArenaInfo*` (40 B) | 0 / negative errno |
| 109 | `ping` | `PingReq*` (48 B), `PingResp*` (28 B) | 0 / negative errno |
| 110 | `fs_txn` | op (0 begin, 1 end/publish) | 0 / negative errno |
| 111 | `ring_submit` | `fd, op, buf, len, token` | 0 (queued) / negative errno |
| 112 | `ring_wait` | `min_complete, timeout_ms` | completions ready / negative errno |
| 113 | `ring_completions` | `NativeCompl *out, max` | count copied / negative errno |
| 114 | `dup` | `oldfd` | new fd / negative errno |
| 115-127 | *(reserved)* | — | — |

`ioctl` (58) dispatches on descriptor kind: PTY termios/job control, `EVIOC*`
for `/dev/input/event*`, the bounded DRM command set for `/dev/dri/card0`,
console `TIOCGWINSZ`, and `FIONREAD` for sockets/pipes/memfds. There is no
separate device-ioctl syscall.

`readv`/`writev` use native 16-byte `iovec { u64 base; u64 len; }`, validate
each range against the user window, accept at most eight vectors and
`NATIVE_IO_MAX` (16 MiB) per vector. `writev` writes each vector to
completion unless an error occurs; `readv` stops after a short read.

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

Numbers **98-101 are the native auth block**, separate from the native
fork/thread entries 83-97 and from the Linux table. `SYS_CRED` attaches a
bounded `Principal`/`ProcessCred`/`ThreadCred`, supports guarded
GET/SET/DERIVE/REVOKE/LIST, and `CRED_SET_PRINCIPAL` is the only path that
creates a new login identity (root-only, after the userland shadow check).
`SYS_SESSION` creates/joins/leaves a bounded session; `SYS_AUDIT` is a
kernel-stamped 64-entry ring; `SYS_PEERCRED` returns the endpoint's real
pid/uid/gid and, when that peer attached a ProcessCred, its audit id and
principal handle. No native handle is ever a raw pointer. `NativeCredV1` is
160 B, `NativeAuthorityV1` 64 B, `NativeSessionV1` 128 B,
`NativeAuditEventV1` 64 B and `NativePeerCredV1` 64 B; all are
version/size checked.  `104` remains reserved for networking and `105` is the versioned `stat_meta` call; `106`/`107` are the per-task working directory; `108` is the `mmap_info` arena counter and
`109` is the kernel-mediated `ping` probe, `111`-`113` are the bounded
completion ring, and `114` is native `dup`.  `110` is the grouped-commit
filesystem transaction used by `pkg` (and reachable from the Linux ABI since
the multi-ABI fix); `115-127` have no assigned native call.

## Working directory (106/107)

The native ABI now has a real per-task cwd instead of a user-space `PWD`
string.  `chdir(path, len)` resolves the path (a relative operand starts at
the caller's current cwd), requires a directory (`ENOTDIR` otherwise), and
records the VFS node index plus its generation on the task, exactly like the
Linux `chdir(2)` path; the generation check makes a removed directory fail
instead of aliasing a recycled node slot.  `getcwd(buf, len)` writes the
canonical absolute path, reports `/` for a task that never called `chdir`,
and returns `ERANGE` (`-34`) when the buffer cannot hold the path plus a NUL.
The NUL is written but not counted, matching the native string convention.
A `fork`ed or spawned native child inherits both fields.

`vfs::resolve_walk` accepts a relative path by prefixing the task's cwd, so
every native syscall that takes a path (`open`, `stat`, `stat_meta`, `readdir`,
`mkdir`, `unlink`, `chdir`, `spawn`, ...) accepts one.  `.`/`..` are resolved
component-wise on the real tree (symlink-aware), `..` at `/` stays at `/`, and
a joined path longer than the resolver's `WORK_PATH` bound is
`ENAMETOOLONG`, never a truncated lookup.  The Linux ABI is unchanged: its
layer still joins `AT_FDCWD` relative paths itself and passes absolute paths
to the VFS.

The native path argument itself is 1..=511 bytes (`user::PATH_BUF`, matching
`vfs::PATH_MAX`); it was 127 bytes, which is smaller than one legal 255-byte
component, so no program could have opened a long FFS2 name.  A path of 512
bytes or more, or a component of 256 bytes or more, is `EINVAL`/`ENAMETOOLONG`
at the syscall boundary rather than a shortened path.

## Network control and hostname (102/103)

`SYS_NETCTL` is the native control plane for the single polled interface. Both
structures carry `version=1` and their own `size`; a mismatch, unknown `op`,
non-zero `flags`/reserved fields, an invalid netmask/address or a bad request
pointer is `EINVAL`/`EFAULT`. `NetCtlReq` is 40 B
(`version,size,op,flags,timeout_ms,ip,mask,gw,dns,reserved`); `NetCtlResp` is
64 B (`version,size,err,source,present,link,ip,mask,gw,dns,dhcp_leased,
lease_remaining_s,dhcp_server,dhcp_attempts,dhcp_failures,reserved`).
IPv4 fields use the same network-order `u32` representation as `NetInfo`
(`to_be_bytes()` is the dotted quad). `op`:

| `op` | Name | Behaviour |
|---:|---|---|
| 1 | GET | Snapshot `present/link/source/ip/mask/gw/dns` plus DHCP lease/attempt counters; succeeds with `present=0` when no NIC exists. No privilege required. |
| 2 | DHCP | Root only. Bounded DISCOVER/OFFER/REQUEST/ACK; `timeout_ms=0` means 5000 ms, clamped to 1000..15000. Applied addresses are visible to every socket. |
| 3 | SET | Root only. Static `ip/mask/gw/dns`; mask must be contiguous, IP unicast and non-zero. Works with the carrier down. |

Exact DHCP failures: `ENODEV` (no NIC), `ENETDOWN` (-41, carrier down),
`ETIMEDOUT` (-10, no offer/ACK), `EACCES` (server NAK or non-root caller),
`EAGAIN` (another exchange held the stack past the bounded wait). `GET`
does not fail for a down link or missing NIC. `SYS_NETINFO` (38) remains the
small read-only snapshot; `SYS_NETCTL` supersedes it for control.

`SYS_HOSTNAME` reads or writes the initial UTS namespace nodename, so native
`hostname`, the native shell prompt and Linux `uname(2)` agree. `HostnameBuf`
is 80 B (`version,size,len,flags,name[64]`), `len <= 64`; names allow ASCII
letters, digits, `-`, `_` and `.`. GET is unprivileged; SET requires
`euid == 0`. This changes the live value only — `/bin/settings` owns the
persistent `/disk/etc/ferrum/settings.conf` store.

## Kernel-mediated ping probe (109)

`SYS_PING` is the first native entry that answers "is this address reachable
right now, and how long did the echo take". Ring-3 cannot send ICMP: native
`socket()` rejects anything but TCP/UDP, `socket_open_family` refuses
`SOCK_RAW`, and the native table has no `sendto`/`recvfrom`; `handle_icmp`
writes replies into global counters rather than a socket ring. A userspace
ICMP stack would therefore need several new kernel paths *and* would hand an
unprivileged caller an ICMP-spoofing primitive Linux gates behind
`CAP_NET_RAW`. Instead the syscall is a thin, bounds-checked adapter over the
already-tested `net::ping_echo_sized` / `net::ping6_echo` client: route
selection, ARP/NDP resolution, payload tagging, datagram reassembly checks and
the typed error taxonomy stay in one place.

**No privilege gate.** This is not a socket and grants no packet-crafting
primitive: the caller cannot choose the ICMP identifier, type, checksum or any
IP header field, cannot send to more than the one address it names, and reads
back only `err`/`status`/`seq`/`payload_len`/`rtt_ms`. Any user may probe any
address it could already `connect()` to. A future raw-ICMP socket would be the
`CAP_NET_RAW` surface, and is not this call.

`PingReq` is 48 B
(`version,size,op,flags,seq,payload_len,timeout_ms,addr[16],reserved[2]`);
`PingResp` is 28 B
(`version,size,err,status,seq,payload_len,rtt_ms,ttl,hop_limit`). Both are
`repr(C)` with a compile-time size assertion, and both carry `version=1` plus
their own `size`. A malformed request (`version`/`size` mismatch, non-zero
`flags`/`reserved`, `seq == 0`, unknown `op`) returns `EINVAL` **and still
writes a zeroed `PingResp`**, so a caller can never read stale bytes from its
own buffer. A bad request pointer is `EFAULT` with the same zeroed response
attempted.

| `op` | Name | Behaviour |
|---:|---|---|
| 0 | ICMPv4 echo | `payload_len` 8..=8192 (0 means 32); `addr[0..4]` is the dotted quad in presentation order. |
| 1 | ICMPv6 echo | `addr` is the full 16-byte address. `payload_len` must be 0 or 32 (the v6 path has no size parameter); anything else is `EINVAL` rather than a silently-ignored size. |

`timeout_ms = 0` means 1000; otherwise it is clamped to 50..=10000. One
syscall is one probe — the retry count, interval and Ctrl-C live in userland
where they are visible.

`PingResp.err` mirrors the syscall return value. `PingResp.status` carries the
typed kernel reason with stable numbering, so a tool never has to translate
errno into "link down" vs "no ARP reply":

| `status` | `PingError` | `err` |
|---:|---|---|
| 0 | success | 0 |
| 1 | `NotReady` | `ENODEV` (-19) |
| 2 | `LinkDown` | `ENETDOWN` (-41) |
| 3 | `ArpTimeout` | `EHOSTUNREACH` (-113) |
| 4 | `NdpTimeout` | `EHOSTUNREACH` (-113) |
| 5 | `Timeout` | `ETIMEDOUT` (-10) |
| 6 | `NoRoute` | `ENETUNREACH` (-101) |
| 7 | `TooLarge` | `EMSGSIZE` (-90) |

Three native errno numbers are appended by this call: `ENETUNREACH` (-101),
`EHOSTUNREACH` (-113) and `EMSGSIZE` (-90, the value the native UDP send path
already returns for an oversized datagram).

## Bounded completion ring (111-113)

`SYS_RING_SUBMIT` queues one small operation and `SYS_RING_WAIT` executes the
whole batch in one trap.  The shape is io_uring's, bounded to what one task
can safely own:

```
struct NativeCompl { u64 token; i64 result; };   // 16 bytes, repr(C)

ring_submit(fd, op, buf, len, token)   // op: 1 read, 2 write, 3 fstat
ring_wait(min_complete, timeout_ms)    // executes the queued batch
ring_completions(NativeCompl *out, max)
```

Rules:

* at most 64 queued operations per task; `submit` returns `EAGAIN` past that;
* at most 64 completions are buffered; `wait` returns the count ready;
* the descriptor is resolved inside `wait`, after the whole batch's
  descriptors are resolved in one fd-table critical section, so a `close`
  before `wait` is observed as `EBADF` (nothing is silently pinned);
* each operation runs through the same `read_open`/`write_open` the scalar
  calls use, so bytes and result codes match;
* the caller's `buf` must stay mapped until `wait` returns; the kernel does
  not pin user pages;
* `ring_wait` with nothing queued is the bounded poll/deadline form, 60 s
  maximum, and returns `EINTR` on a pending signal;
* the ring is per-task and is dropped on task exit.

This is not a device queue: operations complete synchronously inside the
waiting syscall.  What it removes is per-call trap/entry work and the per-call
fd-table lock.

## Native dup (114) and the vDSO tid slot

`SYS_DUP` is `dup(2)` for the native fd table: it duplicates `oldfd` to the
lowest free descriptor, sharing one open-file description.  It was missing
(native code only had `dup2`), which forced callers into their own fd scan.

The v3 vDSO page publishes the native thread id in `_reserved[3]`, which was
zero in every page written before this addition.  A reader must therefore
treat `0` as "not published" and fall back to `SYS_GETTID`, and must read the
slot under the page seqlock.  The value is `Task.id` (the native
`SYS_GETPID`/`SYS_GETTID` identity), not the Linux `Task.tid`; for a
single-threaded native process the two are the same number, but they are
different fields.  No magic version bump: older readers ignore the reserved
tail.

## Grouped-commit filesystem transaction (110)

`SYS_FS_TXN` batches the file mutations of one process leader into one durable
FerrumFS2 superblock publication.  `op = 0` starts the batch (0 on success,
`EINVAL` if no writable FFS2 data mount exists or another task owns it); `op =
1` flushes the data and metadata written since the start and publishes the
next superblock (0 on success, a negative errno on I/O failure).  Any other
`op` is `EINVAL`, and only a thread-group leader (`thread == 0`) may own a
batch.

The call is available to both ABIs.  A Linux-ABI process can group a burst of
writes (a package install, a browser profile flush) into one generation
instead of one commit per `write`; `tests/linux/fs_txn_probe.c` proves the
grouping and every byte from a real Linux-ABI process, and
`/proc/ffs2stat` exposes the per-mount `sequence` a caller can sample before
and after the work.

Between the two calls FFS2 keeps every mutation in the writable mount's
in-memory dirty overlay.  Data blocks are written to the device as the writes
arrive, but the COW inode/extent/directory/checksum/free/refcount metadata and
the superblock are not: reads see the in-memory inodes, extents, directory
entries and checksums, so they observe their own writes.  The final commit
path-copies every changed tree once, flushes the data and metadata, and
publishes one generation.

A crash before that final commit leaves the previous superblock and its
complete metadata trees authoritative.  Data blocks allocated by the batch
were free in that published free tree, so they are reusable after the remount;
the staged metadata is lost, not leaked.  The task owns the batch: an exit or
`SIGKILL` publishes what it wrote before the descriptor table is torn down, so
a mount never remains in group-commit mode.

The overlay is mount-wide, not per-task: another task writing to the selected
mount while the batch is open joins the same overlay and does not get a
per-write durable commit until the owner finishes.  `pkg` serializes installs
with its database lock, and the syscall is not a general user transaction API:
there is no rollback, no nesting, no cross-mount batch and no fsync-style
error report beyond the final return.

`pkg` uses this to make one package install one transaction.  Without it a
512-entry package issued thousands of separate FFS2 commits (each with three
durability barriers), which dominated install time under TCG.

## Extended VFS metadata (105)

`SYS_STAT_META` returns the metadata the kernel VFS already owns without
overflowing the older 16-byte `FsStat`. The caller passes a `FsMeta` of
exactly 80 bytes with `version=1` and `total_size=80`; a mismatch or a bad
path is rejected. The kernel follows the path through the VFS (including
symlinks), applies the normal lookup/access checks, then fills:

`ino: u64`, `size: u64`, `atime/mtime/ctime: u64`, `mode: u32` (including
the POSIX file-type bits), `uid/gid: u32`, `nlink: u32`, `blocks: u32`,
`kind: u32` (0 file, 1 directory, 2 symlink, 3 other), `flags: u32`, and
the header fields. `SYS_STAT` (17) remains the small type/size snapshot for
older callers. This is metadata, not a security boundary; the lookup itself
enforces the normal VFS permissions.

`kind` is derived from the POSIX type bits (with `is_dir`/`is_symlink` as a
fallback for a backing store that reports a bare mode). "Other" (3) is any
non-regular, non-directory, non-symlink node: character and block devices,
FIFOs and sockets. A pre-widen kernel only recognised block devices there and
reported `/dev/null` as a regular file; the classification now matches this
document for every type.

`flags` is a request word on input. Bit 0 is `STAT_META_NOFOLLOW`: classify
the final component itself instead of following a trailing symlink, which is
what makes `kind == 2` observable (`stat_meta` without the bit follows the
link, as before). Any other request bit is `EINVAL`, so a caller built
against an older kernel gets an error instead of a silently followed lookup.
The kernel echoes `flags = 0` in the result; the request and result share one
struct, as they always have. `user/userlib.rs` exposes this as
`lstat_meta(path, &mut meta)`.

## Node identity after the u32 widen

The VFS node table used to be a fixed 1024-entry array with `u16` indices;
it is now a heap table that grows from 1024 entries to a 2^18 ceiling, so a
node index is a `u32` (see [FILESYSTEM.md](FILESYSTEM.md)). Two native wire
fields carry that identity and both are wide enough for the ceiling:

| Field | Type | Meaning |
|---|---|---|
| `FsMeta.ino` | `u64` | Persistent identity. A mounted filesystem reports its on-disk inode (FerrumFS2 inodes are `u64`); a device reports the devfs synthetic id; an in-memory node reports the memfs file id or the node index. Never truncated to 16 bits. |
| `Dirent.node` | `u32` | The VFS node index of the listed entry. This is the *in-memory* id, not the persistent inode: use `FsMeta.ino` to join a directory entry to what `stat_meta` reports for a mounted file. |

`FsMeta` itself did not change shape: `ino` was already `u64`, so its
`version` stays 1 and no consumer has to change. `Dirent` did change layout,
and because it is the entry type every directory walker re-declares, the
change is versioned rather than silent.

### `Dirent` v0 -> v1

| Offset | v0 (bytes) | v1 (bytes) |
|---:|---|---|
| 0 | `char name[64]` | `char name[64]` |
| 64 | `u8 kind` | `u8 kind` |
| 65 | `u8 _pad[7]` (always written 0) | `u8 version` (1) |
| 66 | — (part of `_pad`) | `u8 _pad[2]` |
| 68 | — (part of `_pad`) | `u32 node` |
| 72 | `u64 size` | `u64 size` |
| 80 | *end* | *end* |

The size and the `name`/`kind`/`size` offsets are unchanged, and v1 only
writes bytes that a v0 kernel always wrote as zero, so a v0 consumer that
walks directories keeps working without any change. A consumer that wants
`node` checks `version`: a v1 kernel writes `1`, a pre-widen kernel leaves
the byte at `0`. `user/userlib.rs` exposes
`Dirent::node_valid()` (`version >= DIRENT_VERSION`) for exactly that test;
`DIRENT_VERSION` is 1. There is no v0 struct to keep in the tree because the
field order a v0 caller compiles against is still what it sees.

`SYS_READDIR` itself now fills up to `NATIVE_READDIR_MAX` = 4096 entries per
call (it was capped at 32, which is smaller than the stock `/bin`), in
sibling order, and copies the array out in 8-entry batches so the kernel
frame stays fixed.

### `Dirent` v1 -> v2: the 255-byte name

v0/v1 carried `char name[64]`, i.e. 63 usable bytes, while the VFS and
FerrumFS2 both store 255. A longer name was therefore listed as a truncated
prefix and could not be opened at all. v2 widens the name to the filesystem
limit:

| Offset (v1 / v2) | v1 (bytes) | v2 (bytes) |
|---:|---|---|
| 0 | `char name[64]` | `char name[256]` |
| 64 / 256 | `u8 kind` | `u8 kind` |
| 65 / 257 | `u8 version` (1) | `u8 version` (**2**) |
| 66 / 258 | `u8 _pad[2]` | `u8 _pad[2]` |
| 68 / 260 | `u32 node` | `u32 node` |
| 72 / 264 | `u64 size` | `u64 size` |
| 80 / 272 | *end* | *end* |

The stride is part of the wire contract, so v2 is **not** selected by
`version` after the fact; it is selected by the caller. `SYS_READDIR`'s
`max` argument is `READDIR_V2 | entries`, where `READDIR_V2 = 1 << 31` (far
above `NATIVE_READDIR_MAX`, so it cannot be mistaken for a count). A caller
that passes a plain count gets legacy 80-byte v1 records with
`version == 1`, which is how a v1 consumer keeps working against a v2
kernel. If that directory contains a name of 64 bytes or more, the v1 call
returns `ENAMETOOLONG` (-36) instead of writing a truncated record; the v2
call has no such limit because `name[256]` holds every legal VFS/FFS2 name.
A v2 consumer that forgets the flag therefore cannot silently mis-parse
272-byte records: it receives 80-byte v1 records (with `version == 1`) or a
loud error.

`user/userlib.rs` exposes `DIRENT_VERSION = 2`, `READDIR_V2`, and
`readdir()` always ORs the flag, so every in-tree program and the SDK's
`ferrum::fs::read_dir` get full names automatically. `DirentV1` remains
documented above for a consumer built against the old stride.

`tests/fs/statmeta_test.py` (probe `tests/fs/statmeta_probe.rs`) proves the
widen end to end on BIOS and UEFI: `Dirent` size/offset invariants,
non-zero and stable `ino` across two calls, `kind` 0/1/2/3 agreement with the
entry type, `Dirent.node != 0`, and — when the tree has the dynamic node
table — a >1100-entry directory whose every reported node index is above the
old 1024 boundary. It also creates a 200-byte and a 255-byte file, lists
both at full length, reads the 255-byte path back, requires `ENAMETOOLONG`
for a 256-byte create, and requires the legacy 80-byte `readdir` stride to
return `ENAMETOOLONG` on that directory instead of truncating.
`make test-name-max` is the dedicated host-fixture gate.

## File descriptors and open flags

The live descriptor table is dynamic: `kernel/src/fdtable.rs` defines
`FD_SOFT_DEFAULT = 1024` and `FD_HARD_MAX = 65536`. Descriptors reference a
refcounted `OpenFile` description, so `dup2`/`fork` share offsets and flags.
The descriptor table is per address space, and `CLONE_FILES` shares it for
Linux threads.

`open` flags: `O_RDONLY=0`, `O_WRONLY=1`, `O_RDWR=2`, `O_CREAT=0x40`,
`O_NOCTTY=0x100`, `O_TRUNC=0x200`, `O_APPEND=0x400`, `O_NONBLOCK=0x800`,
`O_DIRECT=0x4000`, `O_DIRECTORY=0x10000`, `O_NOFOLLOW=0x20000`,
`O_NO_SYMLINKS=0x200000`, `O_CLOEXEC=0x80000`.
`O_CREAT` uses mode `0666` filtered by umask. `O_TRUNC` requires write access.
`O_NOFOLLOW` returns `ELOOP` for a symlink. `O_DIRECTORY` returns `ENOTDIR`
for a non-directory; opening a directory without it returns `EISDIR`.
`O_NO_SYMLINKS` atomically rejects every symbolic-link path component,
including the final one, with `ELOOP`; it is stronger than `O_NOFOLLOW` and
is used by package verification so a path cannot change between a userland
symlink check and the open.  Combining it with `O_CREAT` is `EINVAL`.
`O_DIRECT` bypasses the VFS page cache for reads: one syscall is served by a
bounded 1 MiB kernel buffer and the filesystem's own read path.  It is a
native streaming/audit hint, not a DMA-alignment contract; writes still use
the page-cache-backed path.

`read`/`write` serve stdio, pipes, AF_INET/AF_UNIX sockets, regular files,
memfds, devfs descriptors (evdev, DRM, console) and PTYs. `lseek` on a
pipe/socket returns `ESPIPE`. `write_file` remains the bounded whole-file
helper; `write` on a file descriptor is the streaming path.

Native `mmap` is anonymous. Shared memfd/file and DRM dumb-buffer mappings use
`mmap_fd`; `munmap` never frees pages owned by a shared object.

### The native mmap arena reclaims unmapped ranges

The native anonymous arena is `USER_MMAP_BASE .. USER_MMAP_LIMIT`
(`USER_BASE + 32 MiB - 4 KiB .. USER_STARTUP_BASE`) = 33,550,336 B = 8191
pages. `Task.mmap_used` is an occupancy bitmap with **one bit per 4 KiB page**
(128 `u64` words; 8191 bits used). A 4 KiB granule divides the window
exactly, which is why it was chosen: an 8 KiB granule does not
(33,550,336 / 8192 = 4095.5).

* `mmap`, `mmap_lazy` and `mmap_fd` reserve their range with a **first-fit
  search** over that bitmap. `mmap_next` is only a *hint*: the scan starts
  there and wraps once, so the grow-only case stays one pass over the bits
  while a freed hole below the hint is still found. The returned base is
  page-aligned and the reservation is page-rounded; `ENOMEM` means no
  contiguous run of the requested length exists — not that a monotone cursor
  reached the limit.
* `munmap(addr, len)` clears the bits for `[addr, addr+len)` after it drops
  the page-table leaves (a `SHARED`/`REF` leaf only loses its mapping; a
  `COW`/`COW_RO` leaf drops a frame reference). **This is the reclamation
  rule: an unmapped range returns to the arena and can be handed out again.**
  A range outside `[USER_MMAP_BASE, USER_MMAP_LIMIT)` or one that overflows
  past the limit is `EINVAL` and leaves the bitmap alone.
* Every `mmap_fd` early return (bad descriptor, wrong device role, a memfd
  window beyond `ftruncate`, a `page_for` failure, a `map_page` failure)
  releases its reservation before returning, so a repeatedly failing map
  cannot leak the window.
* `exec` resets the bitmap with the address space. `fork` copies it: the
  child's mappings are private COW copies, so its later `munmap` must clear
  its own bits and never the parent's. `thread_create` shares the leader's
  bitmap because native threads share one address space; every native
  mmap/munmap path routes through `mm_task()` to the group leader.
* `mmap_info(MmapArenaInfo*)` (108) reports `{version, granule_size, total,
  used, free, reserved, base, limit}` in granules for the caller's address
  space. The desktop logs it as `DESKTOP-ARENA used=… free=…` around the
  launcher toggle; a `used` that climbs every alloc/free cycle is the
  signature of this bug class.
* The Linux ABI is untouched: Linux tasks use their own arena and VMA tree in
  `kernel/src/linux.rs` and never read or write this bitmap.

## Spawn, exec and Linux children

```c
struct SpawnReq {              /* SYS_SPAWN_EX */
    u64 path_ptr, path_len;
    u64 argv_ptr, argc;
    u64 envp_ptr, envc;
    i32 stdin_fd, stdout_fd, stderr_fd;  /* -1 = inherited */
    u32 flags;                            /* bit0 = explicit stdio */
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
named caller descriptors. With `SpawnReq.flags` bit 0
(`SPAWN_F_EXPLICIT_STDIO`) the child inherits no other descriptors at all:
unrequested stdio slots are filled from the caller's corresponding 0/1/2 and
the named slots from the caller's table. A pipe helper that keeps the
inherited write end can never see EOF, so password/IPC helpers that read stdin
to EOF must use this flag. Other flag bits are `EINVAL`. `spawn` and `spawn_ex`
load only native static
`ET_EXEC` images. `SYS_EXEC` replaces the calling native task in place
(preserving pid/tgid/parent/pgrp/session/credentials/CPU) and closes
`FD_CLOEXEC` descriptors before returning to the new image. `spawn_linux`
creates a Linux-ABI child, including static, dynamic and PIE ELFs through the
in-tree ld.so. Native `fork` is syscall 83 (COW, no `vfork`); `spawn` and
`spawn_ex` themselves still load only native static `ET_EXEC` images.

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
/* Dirent layout v2 (SYS_READDIR, 16; 272 bytes).  v0 was
   char name[64]; u8 kind; u8 _pad[7]; u64 size; (80 bytes) and v1 reused the
   pad for version/node at the same size.  v2 widens the name to the VFS/FFS2
   255-byte limit; the stride is selected by READDIR_V2 (1 << 31) in `max`,
   and a plain count gets the legacy 80-byte v1 records with version == 1. */
struct Dirent {                 /* 272 bytes */
    char name[256];             /* NUL-terminated; <= 255 usable bytes */
    u8   kind;                  /* 1 = directory, 0 = anything else */
    u8   version;               /* 2 here; 1 for a legacy-stride call */
    u8   _pad[2];
    u32  node;                  /* VFS node index (u32 since the widen) */
    u64  size;
};
struct DirentV1 {               /* 80 bytes, legacy stride */
    char name[64];
    u8   kind;
    u8   version;               /* 1 from this kernel */
    u8   _pad[2];
    u32  node;
    u64  size;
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

### Bounds raised with the node widen

These native bounds were smaller than a real application plausibly needs, so
they grew in the same change that carried the `u32` node identity. None of
them changes a syscall number or a struct layout.

| Bound | Was | Now | Why |
|---|---:|---:|---|
| `SYS_READDIR` entries per call (`NATIVE_READDIR_MAX`) | 32 | 4096 | 32 is smaller than the stock `/bin` (~90 programs), so every lister saw a prefix; entries are copied out in 32-entry batches, so the kernel frame stays fixed. |
| `SYS_READ`/`SYS_WRITE` bytes (`NATIVE_IO_MAX`) | 1 MiB | 16 MiB | 1 MiB is smaller than a single mmap'd file window; every backend already loops in its own bounded chunks, so this is a length guard, not an allocation. |
| `SYS_READV`/`SYS_WRITEV` bytes per iovec | 1 MiB | 16 MiB | Same `NATIVE_IO_MAX`; the 8-iovec count bound is unchanged. |
| `SYS_POLL` descriptors (`NATIVE_POLL_MAX`) | 1024 | 8192 | A full descriptor table (`FD_SOFT_DEFAULT` 1024) leaves no room for the sentinel entries a server adds; the array is copied in 64-entry batches and stays below `FD_HARD_MAX` 65536. |
| `SYS_WRITE_FILE` payload (`NATIVE_WRITE_FILE_MAX`) | 4096 | 64 KiB | 4 KiB is one page, smaller than an editor buffer; 64 KiB matches the descriptor write path's `FILE_WRITE_CHUNK`, so it is still one FFS2 COW transaction. |

`user/userlib.rs` mirrors each bound (`READDIR_MAX`, `NATIVE_IO_MAX`,
`NATIVE_IOV_LEN_MAX`, `POLL_MAX_FDS`, `WRITE_FILE_MAX`) so a wrapper can size
its own buffers without guessing. `spawn_ex` also stopped silently truncating
argv/envp at 32 entries; it now accepts the kernel's `EXEC_MAX_STRINGS` (64).

## Linux ABI boundary (syscall-next)

The 2026-11-29 syscall-next milestone is **Linux-only**: no native syscall
number, argument register or wire structure changed. The native table above is
still the only surface a native task can reach, and a native task that enters
the Linux `syscall` entry gets `ENOSYS`. The new Linux semantics are documented
in [LINUX_ABI.md](LINUX_ABI.md) §12.1:

- `openat2` now enforces `RESOLVE_NO_XDEV`/`NO_MAGICLINKS`/`NO_SYMLINKS`/
  `BENEATH`/`IN_ROOT`, and `mseal` has a real per-VMA seal bit enforced by
  `mprotect`/`munmap`/`mremap`/`MAP_FIXED`/destructive `madvise`.
- `membarrier` tracks per-address-space registration with real `EPERM`
  semantics; `fsopen`/`fsconfig`/`fsmount`/`move_mount` implement a bounded
  block-filesystem context and detached-mount path; `listns`, `fchroot`,
  `file_getattr`/`file_setattr`, `open_tree_attr` and `rseq_slice_yield` are
  live.
- The remaining 18 Linux `ENOSYS` numbers are the removed/config-out set
  (`uselib`, `_sysctl`, `nfsservctl`, `getpmsg`/`putpmsg`, `afs_syscall`,
  `tuxcall`, `security`, `vserver`, `epoll_ctl_old`/`epoll_wait_old`,
  `uretprobe`, `set_thread_area`/`get_thread_area`, the removed module numbers
  (`create_module`/`get_kernel_syms`/`query_module`) and `uprobe`).  swapon/swapoff
  are live (FFS2-file swap); fanotify (300/301) is live for the notification
  class.  `sysfs(2)`, `lookup_dcookie(2)` and the kexec calls
  are live; see [LINUX_ABI.md](LINUX_ABI.md) §12.2.  The ENOSYS set is proven
  by `tests/linux/enosys_probe.c`; none of them is a native call.

The native mount command syntax above is unchanged; `fsopen`/`fsmount` are a
Linux descriptor API, not new native calls.
