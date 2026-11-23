# FerrumOS Syscall ABI v0.4

Native user code has two entries into the same syscall table:

* **ABI v2 (`syscall`)** is what `user/userlib.rs` emits. It is the preferred
  entry: the CPU switches to the kernel stack from `TSS.rsp0`, the kernel
  masks `IF` via `MSR_FMASK`, and returns with `sysretq`.
  * `rax` = syscall number
  * args: `rdi`, `rsi`, `rdx`, `r10`, `r8`, `r9`
  * return: `rax` (>=0 success, negative errno)
  * clobbers: `rcx`, `r11` (the architecture uses them for the return
    `rip`/`rflags`); every other register, including the argument registers,
    is preserved
* **ABI v1 (`int 0x80`)** is retained unchanged for binaries built before v2.
  The kernel uses a dedicated lean interrupt gate: `IF` is clear inside the
  kernel and restored by `iretq`.
  * same number/argument/return registers
  * all other registers are preserved (only `rax` changes)

Both entries dispatch by `Task.abi`: native tasks (`abi = 0`) use the numbers
below, Linux tasks (`abi = 1`) use the Linux table in `kernel/src/linux.rs`.
The entries never mix tables.

Errnos: `-1 EINVAL`, `-2 ENOMEM`, `-3 ENOENT`, `-4 EBADF`, `-5 EFAULT`,
`-6 EAGAIN`, `-7 EINTR`, `-8 ENOSYS`.  Filesystem mount operations (29-31,
39-41) use Linux numbering instead: `-5 EIO`, `-16 EBUSY`, `-17 EEXIST`,
`-19 ENODEV`, `-20 ENOTDIR`, `-21 EISDIR`, `-28 ENOSPC`, `-30 EROFS`,
`-36 ENAMETOOLONG`, `-39 ENOTEMPTY`, `-95 EOPNOTSUPP`.

## User address space

User programs are static ET_EXEC images linked at `USER_BASE + 4 MiB`, where
`USER_BASE = 0x0000_0100_0000_0000` (1 TiB). They must be linked with
`-C code-model=large` because of the high base.

| range | use |
|-------|-----|
| `USER_BASE + 4 MiB` | ELF image (`p_vaddr` is absolute) |
| `USER_BASE + 28 MiB .. +30 MiB` | initial stack (512 pages, guard below) |
| after the image .. `USER_BASE + 28 MiB - 4 KiB` | `brk` heap |
| `USER_BASE + 64 MiB - 4 KiB .. +64 MiB` | read-only native vDSO page |
| `USER_BASE + 32 MiB .. +64 MiB - 4 KiB` | anonymous `mmap` region |
| `0x2000_0000_0000` (2 TiB) | framebuffer mapping (`fb_map`) |
| `USER_BASE + 64 MiB` | hard user VA limit |

The vDSO page is inside no `brk` or `mmap` range: `brk` stops below the
stack guard, and anonymous mappings stop below the vDSO page. `munmap` also rejects addresses below the mmap base, so
the page cannot be unmapped through the native ABI.

Entry state: `RDI`=argc, `RSI`=&argv[0], `RSP` 16-byte aligned pointing at
`argc`, then `argv[]`, NULL, `envp[]`, NULL.  `SYS_SPAWN_EX`, `SYS_EXEC`
and `SYS_SPAWN_LINUX` fill `envp`; legacy `SYS_SPAWN` and the kernel shell
pass an empty environment (one NULL terminator).  `user/userlib.rs` exposes
indexed `env_count()` / `env_get(i)` and name lookup `env_lookup(name)`.

## Native vDSO page

Every native task (`user::spawn`, not `linux::spawn`) gets one read-only page
at `USER_VDSO_BASE = USER_BASE + 64 MiB - 4 KiB`. The kernel maps it with
`PRESENT|USER|NX` (no `WRITE`) and updates it through the identity map. A
missing page is never a valid state: spawn fails with `ENOMEM` instead.

```c
struct NativeVdso {             // 160 bytes used of a 4096-byte page
    u64 magic_version;          // 0x0000_0003_4653_5246 ("FRSF", version 3)
    u32 pid;
    u32 ppid;
    u32 uid;                    // effective uid (cred.euid)
    u32 gid;                    // effective gid (cred.egid)
    u64 uptime_ms;              // raw PIT milliseconds at the refresh
    u64 ticks;                  // PIT ticks since boot (HZ = 1000)
    u64 tsc_hz;                 // calibrated TSC frequency
    u64 tsc_at_update;          // TSC sample paired with the bases below
    u64 mono_ns_at_update;      // monotonic anchor ns at tsc_at_update
    u64 real_ns_at_update;      // wall-clock anchor ns at tsc_at_update
    u64 pit_ns_at_update;       // raw PIT ns at the refresh (diagnostic)
    u64 ns_per_tsc_q32;         // Q32 ns per TSC tick = (1e9 << 32) / tsc_hz
    u64 slew_q32;               // Q32 rate multiplier = (1e6 + ppm) << 32 / 1e6
    i64 slew_ppm;               // signed rate correction in ppm (diagnostic)
    u64 extrap_max_ns;          // per-read extrapolation cap (100 ms)
    u64 lead_max_ns;            // anchor-vs-PIT lead cap (100 ms)
    u64 seq;                    // seqlock: odd while a refresh is in flight
    u64 _reserved[4];
};
```

The page is filled at task creation (`user::spawn`/`exec` -> `publish_vdso`)
and refreshed by `user::vdso_refresh()` on every context switch.  Native
time and identity syscalls (`SYS_CLOCK_GETTIME`, `SYS_GETPID`, `SYS_GETPPID`,
`SYS_UPTIME`, `SYS_TICKS`) also re-anchor it at most once per 2 ms
(`vdso_tick`), which keeps a task the scheduler keeps re-electing refreshed
without adding work to the hot read/write/poll paths.  Version 3 publishes an
**anchor plus a rate** instead of a frozen snapshot:

```
mono_ns = mono_ns_at_update
        + (rdtsc - tsc_at_update) * ns_per_tsc_q32 * slew_q32 >> 64
real_ns = real_ns_at_update + the same TSC delta
```

`mono_ns_at_update` is advanced by the TSC delta scaled by the *previous*
slew at each refresh.  That is exactly the value a ring-3 reader could have
observed just before the refresh, so a refresh never moves the clock
backwards.  It is also floored at the PIT value and capped at
`pit_ns + lead_max_ns`: when the cap would regress, the anchor holds instead
of stepping back.  `real_ns_at_update` is re-anchored to the CMOS RTC on a
full refresh (so an explicit `ntp` step is visible) and advanced by the same
TSC interval on the syscall-entry re-anchor.

`slew_ppm` is a bounded rate correction derived from the measured PIT-vs-TSC
interval.  It is clamped to +/-50 % and moves by at most 2 % per sample.  The
wide bound exists because QEMU TCG calibrates the TSC once at boot and that
single sample can be tens of percent off under host load; the correction
converges over a few tens of milliseconds and is then a normal oscillator
trim.  On silicon the measured error is tiny and the correction stays near
zero.  The lead cap is the hard bound on divergence from the PIT time base.

`seq` is a seqlock (odd while updating), so a ring-3 reader retries instead
of consuming a torn anchor/rate pair; the writer disables interrupts around
the update, so two context switches cannot interleave two writers.  The
result has TSC resolution (sub-millisecond, typically tens of nanoseconds)
between refreshes, while `SYS_CLOCK_GETTIME` reads the same page and formula
after re-anchoring.

If a task runs entirely in ring 3 and does not call a time syscall for the
whole `extrap_max_ns` window (100 ms), `clock_monotonic_ns`/
`clock_realtime_ns` take one `SYS_CLOCK_GETTIME` trap.  That trap re-anchors
the page and returns a fresh value, so the clock never freezes; the cost is
one trap per 100 ms of pure ring-3 execution.  A program that makes any time
or identity syscall never pays it.

`pid`/`ppid`/`uid`/`gid` are fixed for the lifetime of a native task; `exec`
re-publishes the page.  Version 2 pages remain readable (they stop at
`real_ns_at_update` and are treated as PIT snapshots), and version 1 pages
remain readable for pid/ppid/uid/gid.  A page with an unknown magic falls
back to `SYS_TICKS`/`SYS_CLOCK_GETTIME`.

`getpid`, `getppid`, `getuid`, `getgid`, `uptime`, `clock_monotonic_ns` and
`clock_realtime_ns` in `user/userlib.rs` read this page and validate
`magic_version` first.  `uid`/`gid` are the task's effective credentials
(version 2+; the version 1 page always carried zero).  The `ticks()` wrapper
returns a raw ring-3 `rdtsc` (exactly the value `SYS_TICKS` returns) and only
reads the page to validate it; the page's own `ticks` field is the 1 kHz PIT
counter.  `tsc_hz` lets programs convert TSC deltas to time without
`SYS_INFO`.  `SYS_UPTIME` remains the raw PIT millisecond counter, so a
program that needs the scheduler's own time base should use it instead of
`uptime()`.

## Syscalls

| nr | name | args (rdi, rsi, rdx, r10, r8, r9) | returns |
|---:|------|---------------------------|---------|
| 0 | exit | code | does not return |
| 1 | write | fd, buf, len | bytes written |
| 2 | read | fd, buf, len | bytes read (blocks for fd 0/pipe) |
| 3 | getpid | — | pid |
| 4 | yield | — | 0 |
| 5 | sleep | ms | 0 |
| 6 | uptime | — | milliseconds |
| 7 | brk | new_break (0=query) | current break |
| 8 | open | path, len, flags (0=read) | fd >= 3 |
| 9 | close | fd | 0 |
| 10 | ticks | — | raw TSC |
| 11 | getppid | — | ppid |
| 12 | uname | buf, len | bytes copied |
| 13 | kill | pid, code | 0 / -ENOENT |
| 14 | wait | pid | exit code, reaps child |
| 15 | spawn | path, len, stdout_fd (-1=console) | pid |
| 16 | readdir | path, len, out, max | entry count |
| 17 | stat | path, len, out | 0 |
| 18 | time | buf, len | bytes of `YYYY-MM-DD HH:MM:SS\n` |
| 19 | info | out | 0 |
| 20 | fb_info | out | 0 |
| 21 | fb_map | — | user VA (2 TiB) |
| 22 | input | buf, max, timeout_ms | event count |
| 23 | mmap | len, prot (1=write, 2=exec) | addr |
| 24 | munmap | addr, len | 0 |
| 25 | pipe | fds_ptr (`[i32;2]`) | 0 |
| 26 | random | buf, len | bytes |
| 27 | gui | enable (0/1) | 0 |
| 28 | ps | out, max | entry count |
| 29 | mkdir | path, len | 0 |
| 30 | unlink | path, len | 0 |
| 31 | write_file | path, len, data, data_len | bytes |
| 32 | shutdown | mode (0=poweroff, 1=reboot) | does not return |
| 33 | socket | domain (2=AF_INET), type (1=TCP, 2=UDP), proto | fd >= 3 |
| 34 | connect | fd, sockaddr_in*, len (16) | 0 |
| 35 | send | fd, buf, len, flags (0) | bytes |
| 36 | recv | fd, buf, len, flags (0) | bytes / 0 at EOF |
| 37 | resolve | host, len, out4 | 0 |
| 38 | netinfo | out (`NetInfo`, 64 bytes) | 0 |
| 39 | mount | source ptr/len, target ptr/len, flags | 0 / negative errno |
| 40 | umount | target ptr/len | 0 / negative errno |
| 41 | mounts | `MountInfo` array ptr, max entries | entry count |
| 42 | rename | old ptr/len, new ptr/len | 0 / negative errno |
| 43 | clipboard_set | data ptr/len (max 4096) | bytes / negative errno |
| 44 | clipboard_get | buffer ptr/max | bytes copied |
| 45 | lseek | fd, offset (i64), whence (0=SET,1=CUR,2=END) | new offset / negative errno |
| 46 | fstat | fd, `FsStat*` | 0 / negative errno |
| 47 | ftruncate | fd, size (`u64`) | 0 / negative errno (`EFBIG` only for memfs >64 MiB or FerrumFS1 >256 MiB) |
| 48 | rmdir | path, len | 0 / negative errno |
| 49 | chmod | path, len, mode (low 12 bits) | 0 / negative errno |
| 50 | chown | path, len, uid, gid (-1 = unchanged) | 0 / negative errno |
| 51 | link | old path/len, new path/len | 0 / negative errno |
| 52 | symlink | target path/len, link path/len | 0 / negative errno |
| 53 | readlink | path/len, buffer, size | bytes copied (no NUL) / negative errno |
| 54 | dup2 | oldfd, newfd | newfd / negative errno |
| 55 | spawn_ex | `SpawnReq*` | pid / negative errno |
| 56 | exec | `ExecReq*` | does not return on success / negative errno |
| 57 | spawn_linux | `SpawnLinuxReq*` | Linux-ABI child pid / negative errno |
| 58 | ioctl | fd, request, arg | driver result / negative errno |
| 59 | setsid | — | new session id / negative errno |
| 60 | getpgrp | — | process group id |
| 61 | getsid | pid (0=caller) | session id / negative errno |
| 62 | sigaction | signal, `ferrum_sigaction*`, old* (0=none) | 0 / negative errno |
| 63 | sigreturn | — (handler restorer only) | restores the interrupted context |
| 64 | sigprocmask | how (0/1/2), `u64* set`, `u64* old` | 0 / negative errno |
| 65 | wait_status | pid (>0 or -1), flags (WNOHANG/WUNTRACED/WCONTINUED), `u32*` | child pid / 0 / negative errno |
| 66 | *(retired)* | — | was the duplicate native `dup2`; use 54 |
| 67 | setpgid | pid (0=caller), pgid (0=pid) | 0 / negative errno |
| 68 | socketpair | domain (1=AF_UNIX), type, proto (0), `[i32;2]*` | 0 / negative errno |
| 69 | bind | fd, `sockaddr_un*`, len | 0 / negative errno |
| 70 | listen | fd, backlog | 0 / negative errno |
| 71 | accept | fd, addr (0=ignore), lenptr (0=ignore) | fd >= 3 / negative errno |
| 72 | sendmsg | fd, `msghdr*`, flags | bytes / negative errno |
| 73 | recvmsg | fd, `msghdr*`, flags | bytes / negative errno |
| 74 | memfd_create | name, name_len, flags | fd >= 3 / negative errno |
| 75 | mmap_fd | fd, len, prot, flags, offset | user VA / negative errno |
| 76 | poll | `pollfd*`, nfds, timeout_ms | ready count / negative errno |
| 77 | clock_gettime | clockid (0=realtime, 1=monotonic), `timespec*` (16 bytes) | 0 / negative errno |
| 78 | readv | fd, `iovec*` (16 bytes each), count (max 8) | bytes / negative errno |
| 79 | writev | fd, `iovec*` (16 bytes each), count (max 8) | bytes / negative errno |
| 80 | pollset_register | `pollfd*` (8 bytes each), count (1..64), flags (0) | handle >= 0 / negative errno |
| 81 | pollset_wait | handle, `u16*` revents, count, timeout_ms | ready count / negative errno |
| 82 | pollset_free | handle | 0 / negative errno |

`ioctl` is one syscall (58).  It dispatches on the descriptor kind: PTY
termios/job-control commands, `EVIOC*` for `/dev/input/event*`, the bounded
DRM command set for `/dev/dri/card0`, console `TIOCGWINSZ`, and `FIONREAD`
for sockets/pipes/memfds.  There is no separate device ioctl number.
`SYS_SOCKET` (33) also accepts `domain=1` for AF_UNIX; `SYS_CONNECT` (34)
dispatches on fd kind.  Wire layouts, common structs, the capability matrix
and non-claims are in `docs/NATIVE_IPC.md`; terminal structs and job control
are in `docs/NATIVE_TERMINAL.md`.

`clock_gettime` (77), `readv` (78), `writev` (79) and the registered poll
sets (80-82) are native-table additions; the Linux ABI table is unchanged and
Linux `readv`/`writev` (19/20) keep their own implementation.  Native
`iovec` is `{ u64 base; u64 len; }`; the kernel validates every base/len
against the native user window, accepts at most eight vectors and 1 MiB per
vector.  `writev` writes each vector to completion unless an error occurs;
`readv` stops after a short read, matching POSIX stream semantics.
`clock_gettime` reads the task's v3 vDSO anchor and applies the same
TSC/slew extrapolation as ring-3 code, so `tv_nsec` has sub-millisecond
resolution and agrees with `clock_monotonic_ns`/`clock_realtime_ns`; a task
without a published v3 page falls back to the PIT/RTC millisecond value.

`SYS_POLL` (76) snapshots the whole `pollfd` array once at entry and writes
`revents` back in 64-entry chunks; a blocking call does not re-read user
memory on every wakeup.  `pollset_register` (80) takes the same 8-byte
`pollfd` layout with `1..=64` descriptors, resolves each descriptor once,
takes a reference on its open-file description and returns a
per-address-space handle carrying a generation token.  The reference pins the
description, so `pollset_wait` evaluates it without a per-descriptor
fd-table lookup or refcount pair; the fd table is only consulted again by
`close`/`dup2` invalidation.

`close` or the replacement half of `dup2` marks every registered entry that
names the descriptor stale and drops its pin immediately (so a closed pipe
end still reports HUP to its peer).  A stale entry reports `POLLNVAL` and
never follows a reopened descriptor that reused the number; the rest of the
set keeps its readiness results.  `pollset_wait` (81) writes one
little-endian `u16` per entry.  `pollset_free` (82) releases the slot and
every pin; a stale handle returns `EINVAL`.  Handles are not inherited by
`spawn` and are destroyed by `exec` and task exit (the address space owns
them); a handle presented by another process is `EINVAL`.  Four sets per
process is the current bound; `pollset_register` returns `ENOMEM` when all
are in use.  The native poll path is independent of Linux `poll`/`epoll`.

Registered sets pin at most `4 x 64` descriptions; a set that is never freed
keeps those descriptions alive until `exec` or exit (the descriptors may be
closed and then report `POLLNVAL`, in which case the pin is already gone).
Registration is therefore a resource commitment, not a free cache.

`open` flags (rdx, third argument): `O_RDONLY=0`, `O_WRONLY=1`,
`O_RDWR=2`, `O_CREAT=0x40`, `O_NOCTTY=0x100`, `O_TRUNC=0x200`,
`O_APPEND=0x400`, `O_NONBLOCK=0x800`, `O_DIRECTORY=0x10000`,
`O_NOFOLLOW=0x20000`, `O_CLOEXEC=0x80000`.
`O_CREAT` uses mode 0666 filtered by umask; `O_TRUNC` requires write access;
`O_NOFOLLOW` returns `ELOOP` for a symlink; `O_DIRECTORY` returns `ENOTDIR`
for a non-directory and opening a directory without it returns `EISDIR`.
File descriptors from `open` support `read`, `write` (when writable),
`lseek`, `fstat`, `ftruncate` and `close`; pipes/sockets keep their existing
behavior and `lseek` on them returns `ESPIPE`.  `write_file` remains the
bounded 4 KiB whole-file helper; `write` on a file descriptor is the
streaming path.

`O_TRUNC` is implemented as an empty replacement write because FerrumFS1 and
FAT32 have no partial-truncate primitive; FFS2 takes its normal COW path.
In-memory `/tmp`/initrd COW nodes support write-at; FerrumFS2 uses its native
`write_at`, while FerrumFS1/FAT32 use a bounded read-modify-replace fallback.

`spawn_ex` request (64-bit little-endian):

```c
struct SpawnString { uint64_t ptr, len; };
struct SpawnReq {
    uint64_t path_ptr, path_len;
    uint64_t argv_ptr, argc;
    uint64_t envp_ptr, envc;
    int32_t stdin_fd, stdout_fd, stderr_fd; /* -1 = inherited */
    uint32_t flags;                          /* must be 0 */
};
```

Limits: the kernel accepts up to 64 argv/envp strings of 4096 bytes each; the
`userlib` helper builds at most 32.  The child inherits the caller's
non-`CLOEXEC` table; the three stdio slots are then replaced with the named
caller descriptors.  Both spawn entries load only native static `ET_EXEC`
images; Linux ELF/`PT_INTERP` children require the separate Linux ABI path.

`fd 0` = console input, `fd 1/2` = console output unless redirected to a pipe.

`open` flags: `O_WRONLY=1`, `O_RDWR=2`, `O_CREAT=0x40`, `O_TRUNC=0x200`,
`O_APPEND=0x400`; `0` is the historical read-only open.  `write` accepts a
regular-file descriptor and updates the shared offset (`O_APPEND` re-reads the
node size).  `O_TRUNC` is an empty replacement write because FerrumFS1 has no
truncate primitive.  In-memory `/tmp`/initrd COW nodes support write-at;
FerrumFS2 uses its native `write_at`, FerrumFS1/FAT32 use a
read-modify-replace fallback.

`spawn_ex` request (64-bit little-endian):

```c
struct SpawnString { uint64_t ptr, len; };
struct SpawnReq {
    uint64_t path_ptr, path_len;
    uint64_t argv_ptr, argc;
    uint64_t envp_ptr, envc;
    int32_t stdin_fd, stdout_fd, stderr_fd; /* -1 = inherited */
    uint32_t flags;                          /* must be 0 */
};
```

Limits: 64 argv/envp strings, 4096 bytes each.  The child inherits the
caller's non-`CLOEXEC` table; the three stdio slots are then replaced with the
named caller descriptors.  Both spawn entries load only native static
`ET_EXEC` images; Linux ELF/`PT_INTERP` children require the separate Linux
ABI path.
Pipes are created with `pipe`; `spawn` may redirect the child's fd 1/2 to a pipe
write fd. Reading a pipe blocks until data is available; it returns 0 at EOF
after all writers close.

## Structures (repr(C), little endian)

```c
struct FbInfo {                 // 48 bytes
    u64 addr; u32 width, height, pitch, bpp;
    u32 red_mask, green_mask, blue_mask, present;
    u64 _pad;
};
struct SysInfo {                // 72 bytes
    u64 uptime_ms, total_mem, free_mem, used_mem, tsc_hz;
    u32 cpu_count, tasks, fb_width, fb_height, fb_pitch, fb_bpp, gui, _pad;
};
struct Dirent {                 // 80 bytes
    char name[64]; u8 kind; u8 _pad[7]; u64 size;
};
struct FsStat { u64 size; u32 kind; u32 _pad; };          // 16 bytes, kind 1=dir
struct PsEntry {                // 64 bytes
    u32 pid, ppid; u64 cpu_ticks;
    u8 state, user, prio, _pad; char name[32]; u8 _pad2[8];
};
struct InputEvent {             // 12 bytes
    u8 kind; u8 code; u8 scancode; u8 pressed;
    u8 buttons; u8 _pad; i16 dx; i16 dy;
};
struct MountInfo {              // 112 bytes
    char point[64]; char source[24];
    u8 kind;                    // 0 memfs, 1 FerrumFS, 2 FAT32, 3 FerrumFS2
    u8 rw; u8 _pad[2]; u32 refs;
    u64 free_bytes, total_bytes;
};
struct ExecString { u64 ptr, len; };                      // 16 bytes
struct ExecReq {                                          // 56 bytes (4 pad)
    u64 path_ptr, path_len, argv_ptr, argc, envp_ptr, envc;
    u32 flags;                                            // padding ignored
};
struct SpawnLinuxReq {                                    // 64 bytes
    u64 path_ptr, path_len, argv_ptr, argc, envp_ptr, envc;
    i32 stdin_fd, stdout_fd, stderr_fd; u32 flags;
};
```

`ExecReq`/`SpawnLinuxReq` limit `argc`/`envc` to 64 and each string to 4096
bytes.  `SpawnLinuxReq` stdio fields are parent fd numbers; -1 inherits.
See `docs/NATIVE_EXEC.md` for the in-place exec contract and the native →
Linux child bridge.

Process states in `PsEntry`: 1 ready, 2 running, 3 blocked, 4 sleeping,
5 zombie.

## Input events

`kind=1` (key): `code` is ASCII for printable keys, or
`0x80` up, `0x81` down, `0x82` left, `0x83` right, `0x0d` enter,
`0x08` backspace, `0x09` tab, `0x1b` escape. `scancode` is the raw make code;
track Shift (0x2a/0x36), Ctrl (0x1d) and Alt (0x38) from scancode + `pressed`.
`kind=2` (mouse): relative `dx`, `dy` (positive `dy` is **up**, like the raw
PS/2 axis), and `buttons` bit 0=left, 1=right, 2=middle.

## Framebuffer

`fb_info` returns the physical address, geometry, pitch and channel masks.
`fb_map` maps the live framebuffer at 2 TiB with user/read-write pages and
returns that VA. The mapping is device memory: do not unmap it; the kernel
frees only the page tables when the process exits. 32bpp is required for the
graphical path.

## Terminals and job control

`open` on `/dev/ptmx`, `/dev/pts/N`, `/dev/pts/ptmx` and `/dev/tty` returns a
native PTY descriptor (`FD_PTY_MASTER`/`FD_PTY_SLAVE`) that `read`, `write`,
`close`, `dup2` and `SYS_IOCTL` understand.  The terminal ABI, `struct
ferrum_sigaction`, the 160-byte signal frame, wait-status encoding and the
remaining gaps are documented in `docs/NATIVE_TERMINAL.md`.  `SYS_KILL`
accepts a signal number in `0..=64`; larger values retain the historical
`kill(pid, exit_code)` behaviour.

## Notes

* The kernel copies user buffers through validated page tables, so pointers
  must lie inside the user window and be mapped; otherwise `EFAULT`.
* User pages are NX except executable image pages; SMEP/SMAP/NX are enabled
  when the CPU supports them.
* There is no native `fork`, `vfork` or demand paging.  `spawn` (15) creates a
  native child, `exec` (56) replaces the caller's image in place, and
  `spawn_linux` (57) creates a Linux-ABI child from a native process; see
  `docs/NATIVE_EXEC.md`.  `brk`/`mmap` are the memory primitives.
  IPv4/TCP/UDP are available through syscalls 33-38; mount management is
  39-41 and rename is 42.
* Native `read`/`write` (nrs 1/2) serve stdio, pipes, AF_INET/AF_UNIX
  sockets, regular files, memfds, devfs descriptors (evdev, DRM, console) and
  PTYs.  `write_file` (nr 31) remains the bounded whole-file helper.  Device
  readiness is available through `poll` (nr 76); orphaned file-description
  writes under the Linux ABI are unchanged.
* Native `mmap` (23) remains anonymous (`len, prot`).  Shared memfd/file and
  DRM dumb-buffer mappings use `mmap_fd` (nr 75); `munmap` (24) never frees
  pages owned by a shared object.
* `mount` source syntax is `ata0m`, `ata0s`, `ata1m`, `ata1s`, `ahciN` or
  `nvme0`, optionally with `:N` for MBR or GPT partition N (`:0` = whole disk).
  `flags & 1` selects read-only; other bits are rejected with `EINVAL`.  The
  mount point is auto-created only when its parent exists, and a failed mount
  removes the directory it created.  `umount` returns `EBUSY` for open files,
  child mounts or a non-empty root directory.  See `docs/FILESYSTEM.md`.
* The ABI is stable within FerrumOS 0.3; the canonical definitions live in
  `user/userlib.rs` and `kernel/src/syscall.rs`.
