# Read-only `/proc` compatibility layer (M1)

FerrumOS Linux tasks use a bounded, synthetic, **read-only** procfs.  It is
not a mounted filesystem and it is not part of the native VFS tree.  The live
dispatcher in `kernel/src/linux.rs` resolves a path through
`kernel/src/procfs.rs`, stores the entry class and target pid in an
`fdtable::OpenFile` (`pipe` and `node` bytes), and generates bytes from live
kernel state on each `read(2)`.  Unknown `/proc` paths return `ENOENT`; no VFS
node is created, so a failed lookup cannot leave stale data behind.

Native FerrumOS userland continues to use `int 0x80` and the native ABI.  This
layer is only reachable from Linux tasks (`syscall`/`sysret`, `Task.abi == 1`).

## Path matrix

"self" means the current Linux thread group.  `<pid>` accepts any live task
slot, including kernel tasks, so `/proc/1/status` reports the root `ksh` task
honestly rather than fabricating a Linux init process.

| Path | Kind | Live source / behaviour |
|---|---|---|
| `/proc/self/status`, `/proc/<pid>/status` | regular, read | task state/name/ids/parent, credentials, fd-table limits, thread count, VMA size sum, present USER page count |
| `/proc/self/stat`, `/proc/<pid>/stat` | regular, read | 52-field Linux record: tgid, comm, state letter, ppid, pgrp, session, CPU ticks, priority, threads, vsize bytes, RSS pages, brk; unsampled fields are documented zeros |
| `/proc/self/statm`, `/proc/<pid>/statm` | regular, read | VMA size pages and resident USER pages; shared/text/lib/data/dt are 0 |
| `/proc/self/cmdline`, `/proc/<pid>/cmdline` | regular, read | recorded executable path + NUL for the current process, task name + NUL otherwise; argv/envp are not retained |
| `/proc/self/maps`, `/proc/<pid>/maps` | regular, read | live VMA table, synthetic `[stack]`/`[vdso]` for Linux address spaces; empty for non-Linux kernel tasks |
| `/proc/self/limits`, `/proc/<pid>/limits` | regular, read | real `RLIMIT_NOFILE` soft/hard from the fd table; fixed 2 MiB stack; other rows are conventional "unlimited"/0 because those limits are not modelled |
| `/proc/self/fd` | directory, getdents64 | `.`, `..`, then every live descriptor in numeric order (DT_LNK), bounded by `FD_HARD_MAX`/high-water |
| `/proc/self/fd/N` | symlink | `readlink` target from the live open-file description; `open` duplicates the descriptor (open-through) |
| `/proc/self/exe` | symlink | recorded `execve` path; open-through is not implemented |
| `/proc/self/cwd` | symlink | live task cwd (`/` for root); open-through is not implemented |
| `/proc/self/root` | symlink | `/`; open-through is not implemented |
| `/proc/meminfo` | regular, read | PMM usable/free bytes as kB; cache/slab/swap rows are 0 because they are not accounted |
| `/proc/cpuinfo` | regular, read | online CPU count, CPUID vendor/brand/family/model/stepping, calibrated TSC MHz, curated baseline flags |
| `/proc/version` | regular, read | fixed compatibility string naming FerrumOS; it does not claim to be a Linux kernel build |
| `/proc/uptime` | regular, read | PIT uptime with centisecond precision; idle is a documented 0.00 |
| `/proc/loadavg` | regular, read | **synthetic zeros** for the 1/5/15-minute averages; live runnable/total task counts and last pid |
| `/proc/mounts`, `/proc/self/mounts` | regular, read | live mount summary (source, mount point, filesystem kind, ro/rw) |
| `/proc/self/mountinfo` | regular, read | live mount summary in mountinfo field order |
| `/proc/filesystems` | regular, read | filesystem kinds implemented by this kernel (`proc`, `tmpfs`, `devtmpfs`, `ferrumfs2`, `fat32`) |
| `/proc/stat` | regular, read | `cpu` line is a documented zero placeholder; `btime` is the RTC wall clock at read time |
| `/proc`, any other `/proc/...` | — | `ENOENT` (including `environ`, `auxv`, `smaps`, `task`, `ns`, `sys`, `kcore`, `pagemap`, `net`) |

Open semantics:

* read-only opens only; `O_WRONLY`/`O_RDWR`, `O_CREAT`, `O_EXCL` and
  `O_TRUNC` return `EACCES`;
* `O_DIRECTORY` on a non-directory returns `ENOTDIR`;
* `O_NOFOLLOW` on a synthetic symlink returns `ELOOP`;
* opening a synthetic symlink for I/O returns `ENOENT` (use `readlink`);
* `stat`/`fstat`/`fstatat`/`statx` report a regular `0444` file, a `0555`
  directory, or a `0777` symlink with process uid/gid and zero timestamps;
* synthetic files report `st_size = 0`, matching Linux procfs, so
  `lseek(fd, 0, SEEK_END)` is `0`; `SEEK_SET`/`SEEK_CUR` use the real
  description offset; a read at or beyond the generated end returns 0;
* `fstat`/path stat are hooked for proc entries, and `fstatat`/`statx`
  respect `AT_SYMLINK_NOFOLLOW`.

## Data sources and safety

| Data | Source |
|---|---|
| pid/tgid/tid/ppid/state/pgrp/session/priority/brk | `sched::Task` of the resolved task |
| uid/gid families, groups, umask | `Task.cred` |
| fds, fd limits | shared `fdtable` (`peek_fdtable`, `limits`, `high_water`, `is_valid`) |
| VmSize | sum of live `VMA` lengths for the task PML4 |
| VmRSS/statm resident | present USER leaf PTEs walked in the task PML4; supervisor kernel/MMIO pages are never counted |
| maps | live VMA table, file VMA names from the VFS |
| memory totals | `pmm::stats()` |
| CPU identity | CPUID vendor/brand/family/model/stepping, `smp::online_count()`, PIT TSC calibration |
| uptime | `pit::uptime_ms()` |
| mounts | `mount::summary()` over the fixed mount table |
| executable | last recorded Linux executable path (`LINUX_EXE_PATH`) |

The syscall path allocates nothing: no `Vec`, no `format!`, no per-open kernel
buffer.  A generation writes through a fixed 512-byte line formatter into a
caller-provided sink.  `read(2)`/`pread64(2)` cap each generated slice at
8 KiB; `getdents64` caps the response at 4 KiB; proc paths are rejected above
256 bytes; offsets above `i64::MAX` are rejected.  Truncated lines and short
reads are normal.  Kernel pointers, physical addresses and page-table contents
are never formatted into a file.

## Limits, placeholders and explicit gaps

* Read-only only.  There are no writable proc/sysctls, no `write` handler,
  and no `mount`/`umount` behaviour.
* No PID, mount, user, network or cgroup namespaces.  `/proc/<pid>` names live
  task slots, not a namespaced pid view.
* No `/proc/kcore`, `/proc/self/pagemap`, `/proc/self/smaps`, `/proc/self/environ`
  or `/proc/self/auxv`; they return `ENOENT`.
* No per-thread `/proc/<tid>` directory, `/proc/self/task`, `/proc/self/ns`
  or `/proc/self/fdinfo`; only `/proc/self/fd` and fd links are present.
* No full LRU/page-cache/slab accounting.  `VmRSS` is a live present-USER-page
  count, not an LRU statistic.  `VmSize` is the sum of tracked VMA lengths.
  Cache, slab, swap, active/inactive and per-VMA RSS rows are zero or absent.
* `loadavg` 1/5/15-minute values are synthetic `0.00`; only the runnable/total
  pair and last pid are live.
* `/proc/uptime` idle time is synthetic `0.00`.
* `/proc/stat` per-CPU time accounting is a zero placeholder; `btime` is the
  current RTC value, not a boot timestamp.
* `/proc/cpuinfo` exposes a curated baseline flag list, not a full CPUID dump.
* `/proc/version` is a compatibility string (`Linux version 6.1.0-ferrum ...
  FerrumOS`), not evidence that this is a Linux kernel.
* `cmdline` has no argv: FerrumOS does not retain argv/envp after `execve`.
  The first and only string is the recorded executable path.
* `/proc/<pid>/exe` and `/proc/self/exe` share the single recorded Linux
  executable path; a forked child that has not exec'd reports the parent's
  path.  The path is a kernel-global value, not a `Task` field, so concurrent
  background Linux tasks can see the most recently spawned/exec'd image.
  `/proc/<pid>/exe` for a task other than the current one is `ENOENT`.
* Process `Name`/`comm` is the executable basename for the current Linux
  process and the scheduler task name otherwise; it inherits the same
  single-global-path caveat.
* `/proc/1/status` is the root kernel shell task (`ksh`) on FerrumOS.  Its
  VmSize/VmRSS/fd rows honestly report zero because it has no Linux VMAs or
  descriptor table.
* No Firefox/GTK parity claim.  This M1 removes a class of `/proc` failures
  for glibc and toolkit probes; it is not a complete Linux procfs and does not
  make Firefox run.  See `compat/docs/FIREFOX_FEASIBILITY.md`.

## Test evidence

`tests/linux/proc_probe.c` is a static glibc probe injected by
`tests/linux/abi_test.py` and run as `linux /disk/bin/procprobe` in
`make test-linux` (QEMU TCG, no KVM).  It checks the path matrix above, key
field values (pid/tgid/ppid, uid/gid 0, threads, nonzero VmSize/VmRSS,
MemTotal/MemFree, uptime/loadavg/mounts/limits), `getdents64` names and
dtypes, readlink and open-through, short reads, lseek offsets and
`st_size = 0`, and `ENOENT` for unknown `/proc` paths.

The probe prints one exact marker per area and exits 0 only after all checks:

```text
PROC-STATUS-OK ...
PROC-STAT-OK ...
PROC-STATM-OK ...
PROC-CMDLINE-OK ...
PROC-MAPS-OK ...
PROC-MEMINFO-OK ...
PROC-CPUINFO-OK ...
PROC-VERSION-OK ...
PROC-UPTIME-OK ...
PROC-LOADAVG-OK ...
PROC-MOUNTS-OK ...
PROC-LIMITS-OK ...
PROC-1-STATUS-OK ...
PROC-FD-DIR-OK ...
PROC-READLINK-EXE-OK ...
PROC-READLINK-FD-OK ...
PROC-OPEN-THROUGH-OK ...
PROC-ENOENT-OK
PROC-SHORT-READ-OK
PROC-LSEEK-OK
PROC-STAT-META-OK
PROC-OK
```

`abi_test.py` asserts every marker and the kernel's
`linux: pid N exited (0)` line, and fails on any `PROC-FAIL`.  Each run writes
its serial transcript to `build/linux-abi.log`; the clean gate transcript used
for this document was preserved as `build/linux-abi-gate.log`, and the
final probe-only rerun as `build/proc-probe-focused.log`.

Observed PASS evidence (QEMU TCG, 1024 MiB, no KVM) on 2026-11-22:

```text
PROC-STATUS-OK pid=2 tgid=2 ppid=1 threads=1 vmsize_kb=3040 vmrss_kb=3040 fdsize=4
PROC-STAT-OK pid=2 comm=procprobe state=R ppid=1
PROC-STATM-OK size=760 resident=760
PROC-CMDLINE-OK argv0=/disk/bin/procprobe
PROC-MAPS-OK bytes=369
PROC-MEMINFO-OK total_kb=1048060 free_kb=961160 avail_kb=961160
PROC-CPUINFO-OK bytes=254
PROC-VERSION-OK Linux version 6.1.0-ferrum (ferrum@ferrum) (rustc) #1 SMP PREEMPT FerrumOS
PROC-UPTIME-OK up=10.60 idle=0.00
PROC-LOADAVG-OK a=0.00 b=0.00 c=0.00 run=2 total=3 last=2
PROC-MOUNTS-OK bytes=109
PROC-LIMITS-OK nofile_soft=1024 nofile_hard=65536
PROC-1-STATUS-OK pid=1
PROC-SHORT-READ-OK
PROC-LSEEK-OK
PROC-STAT-META-OK
PROC-FD-DIR-OK count=7 target_fd=3
PROC-READLINK-EXE-OK /disk/bin/procprobe
PROC-READLINK-FD-OK /tmp/proc-fd-target
PROC-OPEN-THROUGH-OK
PROC-ENOENT-OK
PROC-OK
linux: pid 2 exited (0)
```

`make test-linux` also reports
`PASS read-only /proc: live status/stat/statm/maps, meminfo/cpuinfo/version/uptime/loadavg/mounts/limits, fd dir + readlink/open-through, lseek/ENOENT`
and both `Linux ABI test` and `Linux IPC test` end in `RESULT: PASS`.

Gate evidence on the same build:

```text
make test-threads   RESULT: PASS  (pthreads/TLS/condvar/timedwait, 40000 increments)
make test           34 passed, 0 failed, 0 skipped in both BIOS and UEFI suites
make verify         verify: 21 passed, 0 failed for ferrum-bios.img and ferrum-uefi.img
```

Kernel layout after this change: `__kernel_start=0x01000000`,
`__kernel_end=0x014c9000` (5.0 MiB image), `__stack_top=0x01549000`
(21.8 MiB), well below the 64 MiB link bound.

Run the gates sequentially (QEMU/TCG is slow and the kernel uses the only
BSP):

```sh
make test-linux     # Linux ABI + IPC + this proc probe
make test-threads   # glibc pthreads through clone/futex/TLS
make test           # BIOS + UEFI serial suites
make verify         # image/ESP/kernel layout checks
```
