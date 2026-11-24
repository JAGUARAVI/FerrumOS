# Linux process, signal and multiplexing ABI

> **linuxabi3 note (2026-11):** parts of this document predate the A66 demand
> paging/COW work and the later epoll/PTY/waitid changes. Where it says "no COW
> or demand paging", "epoll is level-triggered only", "no rusage/waitid" or "no
> tty job control", `docs/LINUX_ABI.md`, `docs/DEMAND_PAGING.md` and the tests
> are current. This milestone adds `rseq(334)` registration, the
> SCHED_OTHER-only `sched_getparam(143)`/`sched_getscheduler(145)`/
> `sched_setparam(142)`/`sched_setscheduler(144)` family, and a bounded
> mount/UTS/PID/IPC namespace layer (`unshare`, `setns`, `mount`, `umount2`,
> `sethostname`); the exact contracts and limits are in `docs/LINUX_ABI.md`.

This documents the process model added on top of the A26 relocated kernel and
the A30 dynamic, refcounted fd table. It is explicit about what is tested and
what remains missing.

Tested by:

- `make test-linux` — ABI (static/PIE/glibc/ld.so), dynamic fd-table gate,
  the 129-check A22/A30 IPC gate (AF_UNIX, SCM_RIGHTS, memfd, PTY, poll) and
  the namespace probe (`tests/linux/ns_probe.c`: mount/UTS/PID/IPC isolation,
  `setns`, PID translation).
- `make test-threads` — static glibc pthreads, clone/futex/TLS/condvar.
- `python3 tests/linux/process_test.py` — static C `fork`/`wait4`/`WNOHANG`/
  memfd-fork, `pipe2`+`dup2`, static `execve`, close-on-exec across exec,
  `#!`, `SIGUSR1`/`SIGCHLD`/`SIGPIPE`/`SIGTERM`, eventfd/epoll/timerfd/poll,
  and BusyBox `sh` pipelines, `>`/`>>` redirection and external applets.
- `python3 tests/linux/dash_test.py` — a static launcher execve()s the host's
  dynamically linked PIE `/usr/bin/dash` through the in-tree `ld.so`; dash runs
  a pipeline, redirection and an external BusyBox applet.

## Tasks, processes and the descriptor table

Each `Task` is a schedulable thread. A process is a thread group:

- `tgid` is `getpid()`, `tid` is `gettid()`.
- `parent` is the waiting parent's tgid (`getppid`).
- `pgid` defaults to the leader pid; `setpgid`/`getpgid`/`getpgrp`/`setsid`
  are minimal.
- `sig_state` is a heap signal table owned by the leader.
- `fdtable` is a `*mut sched::fdtable::FdTable` (A30): 1024 soft / 65536 hard
  descriptors, sparse 64-slot chunks, one `OpenFile` per open file
  description with refcount, offset and file-status flags, and per-descriptor
  `FD_CLOEXEC`.

Every task owns one reference on its fd table; `CLONE_FILES` threads share
the table and each holds a reference. `fork` creates a **new private table**
via `fdtable::copy_for_fork`: every live descriptor is copied (including
CLOEXEC flags) and each `OpenFile` takes another reference, so `dup`, fork and
`SCM_RIGHTS` all share offsets exactly like Linux. `execve` instead uses
`copy_for_spawn`, which skips CLOEXEC entries and clears the per-descriptor
flags. `close_range(CLOSE_RANGE_UNSHARE)` makes a private copy first.

## Namespaces and PID translation

A Linux task group has mount, UTS, PID and IPC namespace membership. Records
are static and bounded (12 per kind); `unshare(CLONE_NEWNS|NEWUTS|NEWPID|
NEWIPC)` clones the relevant view and `setns(fd, kind)` joins one through a
synthetic `/proc/<pid>/ns/<kind>` descriptor. Only `euid == 0` may unshare or
join; there is no user namespace.

* **UTS** — nodename/domainname are per-namespace copies. `uname` reads the
  caller's copy; `sethostname`/`setdomainname` write it.
* **PID** — `unshare(CLONE_NEWPID)` only affects subsequent children. The
  first child receives local PID 1, the next local PID 2, and clone siblings
  receive local TIDs from the same counter. `getpid`, `getppid`, `gettid`,
  `wait4`, `waitid`, `kill`, `tgkill` and `pidfd_open` translate local IDs to
  raw scheduler slots. A parent outside the namespace is invisible to
  `getppid` (returns 0). Namespace-init reaping/kill-on-exit, per-namespace
  `/proc`, namespace-local process groups/sessions and cross-namespace signal
  lookup are not implemented.
* **Mount** — a private table of up to 8 overrides per namespace. Non-initial
  namespaces mount block devices under an internal `/.ns<N>` alias tree and
  translate logical paths at syscall entry; `umount2` detaches only
  namespace-owned mounts and may hide a path shared with another namespace.
  There is no bind/tmpfs/proc mount, mount propagation or namespace-aware
  `/proc/self/mounts`. Absolute symlink targets are resolved by the shared VFS.
* **IPC** — a namespace identity exists for future System V IPC objects, but
  no SysV IPC syscall is live, so no object isolation is claimed yet.

`tests/linux/ns_probe.c` observes isolation from both parent and child and
checks the negative errors. `/proc` continues to report raw task IDs; only the
syscall return values above are namespace-local.

## fork-like clone and vfork

`clone` without `CLONE_VM` (glibc `fork()` passes
`CLONE_CHILD_SETTID|CLONE_CHILD_CLEARTID|SIGCHLD`) creates a child with:

- a deep copy of every present+user leaf in PML4 entries 0..255: the
  4..16 MiB low image, the high mmap arena and the 2 MiB stack. Supervisor
  kernel mappings (including the relocated kernel at 16 MiB and PML4[256]
  kernel stacks) are inherited, never copied.
- **shared leaves** (`vmm::SHARED`, used by `memfd` and file-backed
  `MAP_SHARED`) are mapped at the same physical page in the child, and the
  memfd object's mapping reference is duplicated (`memfd::clone_space_refs`).
  Private pages are COW-shared and refcounted, not copied.
- a private `copy_for_fork` descriptor table, copied brk/mmap cursor/pgid,
  FPU state and FS base; signal dispositions/blocked mask are copied while
  pending signals are cleared.
- the parent's full register image with `%rax = 0` in the child. The parent
  receives the child pid. `CLONE_CHILD_SETTID`/`CLEARTID` and
  `CLONE_PARENT_SETTID` are honoured.

Private pages are **copy-on-write**: fork maps the same physical page
read-only in parent and child with a page-refcount entry, and a write fault
copies one 4 KiB page.  Eager copying remains only for 2 MiB user huge
leaves, which the Linux loader does not create.  See
[docs/DEMAND_PAGING.md](DEMAND_PAGING.md). `vfork` (syscall 58) and
`clone(CLONE_VM|CLONE_VFORK)` share the parent's address space, copy the fd
table, and block the parent until the child execs/exits. The raw vfork syscall
has no arguments, so the child reuses the parent's stack; `%rsi` is ignored.

## execve

`execve`/`execveat` build a complete image in a fresh PML4 and switch CR3 only
after every failure point. Supported:

- static `ET_EXEC` in the 4..16 MiB window (0x400000 images, BusyBox) and
  static `ET_DYN` placed at 4 MiB;
- dynamic `ET_EXEC`/PIE with `PT_INTERP`: the in-tree
  `/disk/lib64/ld-linux-x86-64.so.2` is mapped at 6 MiB with
  `AT_BASE`/`AT_PHDR`/`AT_ENTRY`/`AT_PHENT`/`AT_PHNUM`; a missing
  `LD_LIBRARY_PATH` is appended for `/disk/lib`;
- `#!` scripts, re-reading the interpreter and passing the optional argument
  and script path.

The initial stack has argc/argv/envp and auxv (`AT_RANDOM` is deterministic).
Signal handlers reset to SIG_DFL; ignored dispositions and the blocked mask
survive. Other threads are killed. `fs_base`/`clear_tid` are cleared, brk
starts after the image, mmap resets to the high arena. Non-CLOEXEC fds survive
through `copy_for_spawn`. The old address space is released after CR3 moves.

Limits: ≤16 ELF segments, ≤64 argv/env pointers, ≤512-byte strings, and
`build_stack` keeps at most 8 argv and 8 envp entries. Paths are VFS paths (no
cwd-relative resolution or symlinks).

## wait4 and job control

`wait4(pid, status, options, rusage)` supports pid `>0`, `-1`, `0` (same
pgroup) and `<-1` (pgroup), WNOHANG, normal exit and signal death encoding.
`rusage` is not written; `waitid` is absent. A blocked wait sleeps in 5 ms
steps, returns `EINTR` on a deliverable signal, and has a 600 s safety bound.
`WUNTRACED`/`WCONTINUED` are ignored because there is no stopped state.

`setsid` only sets pgid = tgid; sessions, controlling terminals and terminal
job control (`SIGTTIN`/`SIGTTOU`/`SIGTSTP` stop/continue) are not implemented.

## Descriptors, pipes and multiplexing

A30's table and `OpenFile` descriptions are preserved unchanged. On top,
this milestone adds/fixes:

- `pipe2` SIGPIPE: writing with no reader queues SIGPIPE and returns `EPIPE`
  immediately; blocking reads return `EINTR` when a signal is pending.
- `sendfile` for regular-file sources to console, pipes and files (BusyBox
  `cat` uses it; without it `cat file` prints nothing).
- offset-correct file writes and `O_APPEND` (`>>`), implemented with a
  read/splice/write-back because the VFS exposes whole-file replacement
  (16 MiB cap for non-zero offsets).
- `stat` reports regular files as `0755` so dash's `PATH` search accepts
  executables (there is no permission enforcement).
- eventfd2, timerfd_create/settime/gettime, epoll_create1/ctl/wait/pwait and
  blocking poll/ppoll with timeouts and readiness for files, console, pipes,
  Unix sockets, PTYs, memfds, eventfds and timerfds.

New fd kinds `FD_EVENTFD=9`, `FD_TIMERFD=10`, `FD_EPOLL=11` live above
A22's `FD_PTY_SLAVE=8`. Objects are bounded tables (8 eventfds, 8 timerfds,
4 epoll sets × 16 entries); they are not refcounted after the last fd closes.

epoll supports level-triggered, `EPOLLET` and `EPOLLONESHOT` readiness with
per-entry state; `EPOLLEXCLUSIVE`, `EPOLLPRI` and nested epoll remain
unsupported/ignored. Sockets appear through `poll`/`epoll` using A22's
readiness.

## Signals

`rt_sigaction`, `rt_sigprocmask`, `rt_sigreturn`, `rt_sigpending`,
`rt_sigtimedwait`, `rt_sigsuspend`, `rt_sigqueueinfo`, `rt_tgsigqueueinfo`,
`kill`, `tgkill`, `tkill`, `pause` and `raise` work for signals 1..64.
Delivery happens on return to ring 3 from any Linux syscall and from
timer/device interrupts, so CPU-bound tasks receive signals too.

The per-process signal table owns a fixed 64-entry `siginfo` queue.  Standard
signals coalesce, real-time signals queue separately, and the queue is walked
without allocation.  `kill`/`tgkill` record `SI_USER`/`SI_TKILL` sender
details; `rt_sigqueueinfo` preserves the supplied `sigval` payload and
`SIGCHLD` records `CLD_EXITED`/`CLD_KILLED`/`CLD_STOPPED`/`CLD_CONTINUED`
with the child pid and status.  `rt_sigtimedwait` consumes one queued signal
with its record and supports relative timeouts; `rt_sigpending` reports
`pending & blocked`.  `rt_sigsuspend` and `pause` return `EINTR` only for a
handled, stop or fatal signal (ignored/default-ignored signals do not wake
them).

The handler frame is a private 296-byte block below `%rsp` (restorer, magic,
old mask, saved GPRs/rip/rsp/rflags and a 128-byte `siginfo_t`).  The handler
receives `rdi=sig`, `rsi=&siginfo` for `SA_SIGINFO` handlers (0 otherwise) and
`rdx=&frame`; `rt_sigreturn` restores the full context including
rbx/rbp/r12-r15. `SIGCHLD`/`SIGURG`/`SIGWINCH`/`SIGCONT` default to ignore,
`SIGKILL` terminates immediately, other terminating defaults produce
`WIFSIGNALED`. `SIGPIPE` is queued by pipe writes with no reader. The native
shell's serial `^C` remains a shell-level kill, not a tty signal.

`ptrace(2)` provides a bounded process-level tracer: `PTRACE_TRACEME`,
`ATTACH`, `CONT`, `SYSCALL`, `KILL`, `DETACH`, data/user peek and poke,
`GETREGS`/`SETREGS`, `GETSIGINFO`/`SETSIGINFO`, `SETOPTIONS` and
`GETEVENTMSG`.  Tracees stop with a live register image for every signal and
at syscall entry/exit; `wait4`/`waitid` report the stops to the tracer.
`PTRACE_O_TRACESYSGOOD`, `PTRACE_O_TRACEEXEC` and `PTRACE_O_EXITKILL` are
honored, and tracer death detaches or kills its tracees.  There is no
`SEIZE`/`INTERRUPT`/`LISTEN`, single-step, FPU/XSTATE/regset transfer,
hardware breakpoint, fork/clone auto-attach, yama/LSM or non-child exit
reporting.

`set_robust_list`/`get_robust_list` use the 24-byte x86_64 head.  Thread exit
walks up to 2048 robust nodes and marks a futex owned by the dying TID with
`FUTEX_OWNER_DIED` before waking its waiters; `execve` clears the head.

Missing: `SA_RESTART`/restart blocks (so `restart_syscall` returns `EINTR`),
alternate-stack `SA_ONSTACK` delivery, core dumps, `sigwaitinfo` corner
cases, fault/seccomp `siginfo` detail and FPU state in the frame. A SIGSEGV
handler that simply returns re-faults, as on Linux.

## Process clocks, interval timers and process-wide roots

`times(100)` returns PIT uptime in `USER_HZ` and fills `struct tms` from the
thread group's `cpu_ticks`. There is no user/kernel split, so all ticks are
reported as `utime` and `stime` is zero; reaped children are not accumulated
into `cutime`/`cstime`.

`getitimer(36)`, `setitimer(38)` and `alarm(37)` are real process-wide timers
over the same PIT/CMOS bases as POSIX timers. `ITIMER_REAL` uses wall time and
`SIGALRM`; `ITIMER_VIRTUAL`/`ITIMER_PROF` use the process CPU tick total and
`SIGVTALRM`/`SIGPROF` (they report the same total until a kernel/user split
exists). Timers are not inherited by fork and are cleared on exec and leader
reap. `tests/linux/admin_probe.c` proves one-shot/interval delivery, alarm
readback/disarm, CPU-clock delivery and the no-split note.

`chroot(161)` gives a process (and its thread group) a lexical root: absolute
paths are prefixed with the root, `..` clamps there, fork inherits it and
exec preserves it. The cwd may remain outside the root, and absolute symlink
targets are still resolved by the shared VFS, so this is not a security
boundary. `pivot_root` remains `ENOSYS` (no bind/move of the old root).

`ioprio_set`/`ioprio_get` store and validate a per-thread Linux I/O priority
class/level, but the kernel has no block I/O scheduler to weight, and the
value is not inherited across fork.

## Known gaps / non-claims

- No COW, demand paging or `munmap` page reclaim. Fork copies private pages.
- No tty/termios signal integration for the Linux shell (`VINTR` does not
  deliver SIGINT); PTY/termios themselves are A22 and pass their IPC gate.
- No rusage, `waitid`, reparenting to init, stopped state or full sessions.
- epoll is level-triggered; no edge triggering, one-shot or nested epoll.
- eventfd/timerfd/epoll objects have bounded global tables and are not
  reclaimed when their last fd closes.
- `execve` accepts only VFS paths, ≤16 segments and ≤8 argv/env entries;
  `AT_RANDOM` is not random.
- BSP only; 128 task slots; one syscall at a time per CPU.
- **Firefox/Zen do not run.** This is shell/process foundation, not browser
  compatibility.
