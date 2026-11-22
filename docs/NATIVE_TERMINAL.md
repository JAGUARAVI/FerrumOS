# Native terminal, termios and job control

Status: M1 (kernel surface + probe).  This is the `abi = 0` (native FerrumOS)
counterpart of the Linux-ABI PTY milestone in `docs/LINUX_ABI.md` and the
`ptyjob` test.  It lets a native Rust shell use the same PTY core
(`kernel/src/pty.rs`) without issuing a single Linux `syscall`.

What it is **not**: terminal emulation, line editing or a complete POSIX
shell.  The native kernel exposes the primitive surface and the shell uses it
for real job control now: `jobs`, `fg`, `bg`, `kill %n`, `wait_status`,
Ctrl-C/Ctrl-Z policy and termios/pgrp hand-off are in `docs/SHELL.md` and
`make test-shelljobs`.  Line editing, completion, persistent history and
multi-terminal sessions remain shell-side work; the probe still exercises the
raw surface independently.

## Syscall numbers (native table)

Numbers 45..=53 are the file API, 54..=57 are the shell ABI (`dup2`,
`spawn_ex`, `exec`, `spawn_linux`) and the terminal block starts at 58.
`66` is retired: it briefly held a duplicate `dup2`; the canonical number is
**54**.

| nr | name | arguments (`rdi`, `rsi`, `rdx`, `r10`) | returns |
|---:|------|------------------------------------------|---------|
| 58 | `ioctl` | fd, request, arg pointer/value | 0 or `-errno` |
| 59 | `setsid` | — | new session id or `-EPERM`/`-ENOENT` |
| 60 | `getpgrp` | — | caller's process group |
| 61 | `getsid` | pid (0 = caller) | session id or `-ENOENT` |
| 62 | `sigaction` | signal, new `struct ferrum_sigaction *`, old pointer (0 = none) | 0 or `-errno` |
| 63 | `sigreturn` | — (only valid from a signal handler restorer) | restores the interrupted context |
| 64 | `sigprocmask` | how (0 block, 1 unblock, 2 set), `u64 *set`, `u64 *old` | 0 or `-errno` |
| 65 | `wait_status` | pid (>0 or -1), options (`WNOHANG` 1, `WUNTRACED` 2, `WCONTINUED` 8), `u32 *status` | child pid, 0 for `WNOHANG`, `-EINTR`, `-ENOENT` |
| 67 | `setpgid` | pid (0 = caller), pgid (0 = pid) | 0 or `-errno` |

`SYS_KILL` (13) keeps its historical `kill(pid, exit_code)` shape for values
above 64.  A second argument in `0..=64` is a signal (0 probes) with POSIX
target rules: `pid > 0` one process, `pid == 0` the caller's group, `pid < 0`
that group.  Linux tasks are never reached by the native signal path; for
compatibility with the native→Linux spawn bridge, a positive Linux target is
still terminated with the historical exit-code semantics (`kill(pid, code)`).
Native tasks are never reachable from Linux `kill`.

`SYS_OPEN` (8) gains `O_NOCTTY` (0x100) and `O_NONBLOCK` (0x800), plus the
existing `O_CLOEXEC`; `O_NONBLOCK` is stored in the shared `OpenFile::flags`
and used by the PTY read/write loops.  A native spawn does not inherit
`FD_CLOEXEC` entries.

## Device open

| path | result |
|------|--------|
| `/dev/ptmx`, `/dev/pts/ptmx` | allocate a PTY slot, `FD_PTY_MASTER`; `TIOCSPTLCK` starts locked |
| `/dev/pts/N` | `FD_PTY_SLAVE` for an existing, unlocked PTY (else `-ENOENT`) |
| `/dev/tty` | slave of the caller's session controlling terminal (`-ENXIO` without one) |
| other devtmpfs nodes | still `-ENODEV` in the native table (use the Linux ABI) |

A session leader opening a PTY without `O_NOCTTY` acquires it as its
controlling terminal, exactly like the Linux side.  `/dev/tty` never
acquires; it only resolves the session's existing terminal.

Native `read`/`write` dispatch `FD_PTY_MASTER` and `FD_PTY_SLAVE` to the PTY
core.  Slave reads/writes obey the background gate (SIGTTIN, or SIGTTOU with
TOSTOP), blocking I/O sleeps on the PTY wait fields and is woken by the
producing side, a master close wakes slave readers, a hung-up slave read
returns `EIO` (-5) once queued input is drained, and a master with no slave
returns `0` (EOF).  Locks are never held across a sleep.

## ioctl requests

All PTY requests come from the shared `pty::ioctl` implementation.  Syscall
58 is the only native `ioctl`: for non-PTY descriptors it dispatches evdev
`EVIOC*`, the bounded DRM set, console `TIOCGWINSZ` and `FIONREAD`
(`docs/NATIVE_IPC.md`); an unsupported request returns `ENOTTY` (-25).

| request | value | argument | notes |
|---------|-------|----------|-------|
| `TCGETS` | 0x5401 | `struct termios *` (36 bytes) | kernel layout below |
| `TCSETS` | 0x5402 | `const struct termios *` | stores verbatim |
| `TCSETSW` | 0x5403 | same | stores (output is not throttled separately) |
| `TCSETSF` | 0x5404 | same | stores and flushes line + ready queues |
| `TCFLSH` | 0x540B | 0/1/2 | input/output/both |
| `TIOCSCTTY` | 0x540E | ignored | caller must be the session leader |
| `TIOCGPGRP` | 0x540F | `u32 *` | foreground process group |
| `TIOCSPGRP` | 0x5410 | `const u32 *` | group must exist, name itself, and be in the terminal's session |
| `TIOCGWINSZ` | 0x5413 | `struct winsize *` | 8 bytes |
| `TIOCSWINSZ` | 0x5414 | `const struct winsize *` | sends SIGWINCH to the foreground group |
| `FIONREAD` | 0x541B | `i32 *` | bytes readable on this side |
| `TIOCNOTTY` | 0x5422 | ignored | session leader release sends SIGHUP+SIGCONT to the former foreground group |
| `TIOCGPTN` | 0x80045430 | `u32 *` | master only: PTY number |
| `TIOCSPTLCK` | 0x40045431 | `const u32 *` | master only: 0 unlocks the slave |

`struct termios` is the 36-byte kernel layout used by `kernel/src/pty.rs`:

```c
struct ferrum_termios {      // 36 bytes
    u32 iflag;               // +0   ICRNL, IXON interpreted
    u32 oflag;               // +4   OPOST, ONLCR interpreted
    u32 cflag;               // +8   stored
    u32 lflag;               // +12  ISIG, ICANON, ECHO, ECHOE, ECHOK, IEXTEN, TOSTOP
    u8  c_line;              // +16
    u8  c_cc[19];            // +17  VINTR=0 VQUIT=1 VERASE=2 VKILL=3 VEOF=4
                             //      VSTART=8 VSTOP=9 VSUSP=10 VEOL=11 VWERASE=14
};

struct ferrum_winsize {      // 8 bytes
    u16 ws_row, ws_col, ws_xpixel, ws_ypixel;
};
```

Default control characters match the PTY core: Ctrl-C (3), Ctrl-\ (28),
DEL erase, Ctrl-U kill, Ctrl-D EOF, Ctrl-Q/Ctrl-S, Ctrl-Z (26).

## Sessions, process groups and the controlling terminal

Native children inherit the parent's `pgid` and `session` at `spawn`.  This is
what makes a child that is not a process-group leader able to call `setsid`
(POSIX returns EPERM when `pgid == pid`).  `setsid` sets both ids to the
caller and detaches any stale controlling terminal for that id.

`setpgid` follows the POSIX subset the shell needs: the caller itself or its
own child, no session leader, and the target group must be in the same
session.  `TIOCSPGRP` then names that group as the terminal's foreground job.
Session-leader exit (normal exit, fatal signal or fault) hangs up the PTY:
SIGHUP and SIGCONT go to the former foreground group, slave reads return EIO
and `/dev/tty` returns ENXIO.

## Signals

`struct ferrum_sigaction` (32 bytes):

```c
struct ferrum_sigaction {
    u64 handler;   // 0 = SIG_DFL, 1 = SIG_IGN, else user function
    u64 flags;     // stored; no SA_* behaviour is implemented yet
    u64 restorer;  // return trampoline address (must execute SYS_SIGRETURN)
    u64 mask;      // additional signals blocked while the handler runs
};
```

The handler is entered as `void handler(int sig)` with `rdi = sig`.  The
kernel writes the restorer address at the top of the frame, so returning from
the handler executes the native restorer (`__ferrum_sigreturn` in
`user/userlib.rs`), which issues `SYS_SIGRETURN`.  A user program may provide
its own restorer as long as it does the same.

Signal frame in user memory (160 bytes, built below the interrupted `%rsp`;
the userland is compiled with `-C no-redzone=yes`):

```
+0    u64 magic           0x4645_5252_554D_4E53
+8    u64 saved blocked mask
+16   u64 rax              (the interrupted syscall result, or live rax)
+24   u64 rdi              +32  rsi       +40  rdx
+48   u64 r10              +56  r8        +64  r9
+72   u64 user rsp         +80  user rip  +88  rflags
+96   u64 rbx              +104 rbp       +112 r12
+120  u64 r13              +128 r14       +136 r15
+144  u64 rcx (int 0x80)   +152 r11 (int 0x80)
```

Delivery points:

* native `syscall` return and legacy `int 0x80` return, using the same
  144-byte `NativeRegs` frame (`kernel/src/syscall.rs`);
* the timer interrupt for ring-3 native code (full `TrapFrame` conversion).

A blocked signal (`sigprocmask`) stays pending; SIGKILL and SIGSTOP cannot be
blocked.  Default actions:

| signals | default |
|---------|---------|
| SIGINT, SIGQUIT, SIGHUP, SIGTERM, SIGKILL, SIGSEGV, ... | terminate; `Task.exit_sig` records it |
| SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU | stop (`TASK_STOPPED`, waitable with `WUNTRACED`) |
| SIGCONT | resume a stopped task, no handler call unless one is installed |
| SIGCHLD, SIGWINCH | ignored (a native parent only gets SIGCHLD pending when it installed a handler) |

`SIGTTIN`/`SIGTTOU` are generated by the PTY background gate.  A caught
SIGTTIN/SIGTTOU makes the read/write return EINTR; a blocked or ignored
SIGTTIN fails the read with EIO, and a blocked/ignored SIGTTOU lets the write
proceed (POSIX).

## Wait status

`SYS_WAIT_STATUS` reports native children only and uses the Linux encoding so
shell code can share helpers:

```
exited:    (code & 0xff) << 8          WIFEXITED
signaled:  sig (low 7 bits)            WIFSIGNALED, WTERMSIG = sig
stopped:   (sig << 8) | 0x7f           WIFSTOPPED, WSTOPSIG = sig
continued: 0xffff                      WIFCONTINUED
```

`WUNTRACED`/`WCONTINUED` consume the corresponding one-shot event.  Exit
events are reaped.  `SYS_WAIT` (14) keeps its old behaviour: it waits for an
exit and returns the exit code, reaping the child; a signal death reports
`128 + sig`.  `WNOHANG` is accepted by `wait_status` and returns 0 when no
event is queued.

## Errors

Native errno numbering is small (`EINVAL -1`, `ENOMEM -2`, `ENOENT -3`,
`EBADF -4`, `EFAULT -5`, `EAGAIN -6`, `EINTR -7`).  The terminal path reuses
the PTY core's Linux values because it is the same code as the Linux ABI:

* `EIO -5` on a hung-up PTY (overlaps native EFAULT by design),
* `ENXIO -6` for `/dev/tty` without a controlling terminal (overlaps EAGAIN),
* `ENOTTY -25` for a non-tty ioctl,
* `EPERM -1` and `EINVAL -1` are both -1 in the native table.

Therefore code that needs to distinguish a PTY EIO from a bad user pointer
must treat `-5` from a PTY read as EIO; `docs/SYSCALL_ABI.md` records the
collision.

## Limits and gaps

* 8 PTYs (`pty::MAX_PTYS`), 4 KiB queues, 1024-byte canonical lines.
* No `poll`/`select`/epoll in the native table; blocking reads and
  `FIONREAD` are the M1 interface.  A shell should use `FIONREAD` + read.
* `sleep`/`SYS_WAIT` are not interrupted by a caught signal (only PTY and
  pipe reads check pending signals); `wait_status` returns EINTR when a
  signal is pending.
* No `SA_RESTART`, `SA_SIGINFO`, `siginfo_t`, `sigaltstack`, real-time
  signals, `sigpending`/`sigtimedwait`, `SIGCHLD`-with-siginfo or per-thread
  masks (native tasks are single-threaded).
* No `TIOCGSID`, `TIOCGPTPEER`, `TIOCPKT`, packet mode, `TIOCSTI`,
  `TIOCGWINSZ` on the console, or `KD*` console ioctls in the native table.
* `wait_status` supports one child (`pid > 0`) and any child (`pid == -1`);
  `waitpid(0, ...)`/`waitpid(-pgrp, ...)` are not implemented.
* Native `exec` (56) and `spawn_ex` (55) exist; there is still no native
  `fork`, so the probe uses `spawn` + `dup2` to keep a concurrent parent
  driver rather than `exec`.
* The native shell's `kill` of a Linux child keeps the historical
  `SYS_KILL(pid, exit_code)` bridge semantics; `SYS_KILL` signals target
  native tasks only.  A cross-ABI signal syscall is not implemented.
* The shell now has a job table, `fg`/`bg`/`jobs`, Ctrl-Z/Ctrl-C policy and a
  prompt loop (`make test-shelljobs`).  It still needs line editing,
  terminal resize propagation, a `SIGCHLD` handler-driven prompt and a
  background builtin mechanism (no native fork).  This kernel milestone does
  not claim those shell features.
* `TIOCSWINSZ` sends SIGWINCH to the foreground group; coalescing and
  delivery while a handler is already running are not modelled.

## Test

`make test-nativepty` boots BIOS and UEFI, runs `/bin/ptyprobe`, and checks 24
markers:

* `/dev/tty` ENXIO before acquisition, non-tty ioctl ENOTTY;
* `setsid`, `/dev/ptmx` `TIOCGPTN`/`TIOCSPTLCK`, `/dev/pts/N`;
* `TIOCSWINSZ`/`TIOCGWINSZ` 40x100, `TCGETS`/`TCSETS`, `TIOCSCTTY` +
  `TIOCGPGRP`, `/dev/tty` resolution;
* `TIOCNOTTY` + SIGHUP + reacquire;
* `sigprocmask` blocks SIGUSR1 until unblocked;
* `dup2` + `spawn` of `/bin/ptykid` with the slave on fd 0/1/2 and
  `TIOCSPGRP`;
* Ctrl-C: SIGINT handler and EINTR;
* caught Ctrl-Z: SIGTSTP handler and EINTR, then default stop observed with
  `WUNTRACED`, `SIGCONT` observed with `WCONTINUED`, and a post-continue read;
* master close: SIGHUP handler plus EIO; the child exits 42 and the parent
  observes `WIFEXITED/WEXITSTATUS == 42`;
* a handler-less child killed with SIGTERM is reported as
  `WIFSIGNALED/WTERMSIG == SIGTERM`.

`user/programs/ptyprobe.rs`, `user/programs/ptykid.rs` and
`user/programs/sleepy.rs` are freestanding
Rust and only use native syscalls.  Logs: `build/nativepty-{bios,uefi}.log`.
