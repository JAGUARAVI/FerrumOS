# Controlling terminals and job control

Status: **M1 implemented** for the Linux x86_64 ABI and `/dev/ptmx` PTYs.
Tests: `make test-ptyjob`, `make test-dash-job`, `make test-linux`.

## State

| State | Where | Notes |
| --- | --- | --- |
| session id | `sched::Task::session` | 0 for kernel/native tasks. A Linux program spawned by the FerrumOS shell starts in its own session (`session = pgid = pid`), like a login shell. |
| process group | `sched::Task::pgid` | Unchanged A21 state. `setpgid` now rejects changing a session leader and joining a group from another session. |
| stop/continue events | `Task::stop_sig`, `stop_unreported`, `cont_unreported` | Consumed by `wait4`/`waitid`. |
| controlling terminal | PTY slot `sid`/`fg_pgrp` | A session owns at most one PTY as its controlling terminal. `/dev/tty` scans live PTY slots for `sid`. |
| foreground group | PTY slot `fg_pgrp` | Initialised to the acquiring session leader's process group. |
| hangup work | per-PTY deferred slot | Descriptor teardown can run under `SCHED_LOCK`; only the event is queued there. `linux::drain_pty_events` sends SIGHUP/SIGCONT at the next syscall/schedule boundary. |

Inheritance/clear rules:

* `fork`/`clone` copy `session` and `pgid`; the child is not a session leader.
* `execve` keeps session, process group and controlling terminal.
* `setsid` requires the caller not to be a process-group leader (else `EPERM`),
  creates a new session and process group, and starts with no controlling
  terminal.
* A session leader's exit (normal, `exit_group`, fatal signal or user fault)
  hangs up its controlling PTY and clears the association. Other session
  members keep the session id but can no longer open `/dev/tty`.

## Acquisition and release

* Opening `/dev/ptmx`, `/dev/pts/ptmx` or an allocated `/dev/pts/N` without
  `O_NOCTTY` by a session leader that has no controlling terminal acquires the
  PTY and sets the foreground group to the leader's process group. A PTY owned
  by another session is never stolen this way.
* `TIOCSCTTY` acquires or reassigns for the caller's session (session leader
  only). An owner from another session gets `EPERM`.
* `TIOCNOTTY` releases the association. For a session leader it sends
  SIGHUP + SIGCONT to the former foreground group; other members of the
  session simply lose `/dev/tty` access.
* `/dev/tty` opens the session's controlling slave, or returns `ENXIO` when
  there is none. `isatty`, `tcgetattr`, `tcgetpgrp` and `TIOCGWINSZ` then work
  on it.
* Last master close and session-leader exit mark the slave hung up: queued
  input drains first, then slave reads return `EIO`, slave writes return
  `EIO`, and `/dev/tty` returns `ENXIO`. The foreground group receives
  SIGHUP and SIGCONT.

## Job control

* `TIOCGPGRP`/`TIOCSPGRP` (and glibc `tcgetpgrp`/`tcsetpgrp`) read/replace the
  foreground process group. `TIOCSPGRP` returns `EPERM` for a nonexistent
  group leader or a group in another session. A PTY with no session keeps the
  historical permissive behaviour so existing IPC tests remain valid.
* `ISIG` maps INTR→SIGINT, QUIT→SIGQUIT and, with `IEXTEN`, SUSP→SIGTSTP to the
  foreground group. The control byte is echoed as `^C`, `^\` or `^Z` and is
  not delivered to the reader.
* Background slave reads send SIGTTIN; background slave writes send SIGTTOU
  only with `TOSTOP`. With the default action the task stops here. A blocked
  or ignored SIGTTIN makes the read fail with `EIO`; a blocked or ignored
  SIGTTOU lets the write proceed.
* SIGSTOP/SIGTSTP/SIGTTIN/SIGTTOU with the default action move the task to
  `TASK_STOPPED` (out of the run queue) and report a stop event. A user handler
  receives the signal normally; a blocked stop signal stays pending.
* SIGCONT makes a stopped task runnable, discards pending stop signals and
  reports a continued event. SIGKILL to a stopped task still terminates it.
* `wait4` honours `WUNTRACED`/`WCONTINUED`: stop status is
  `(stopsig << 8) | 0x7f`, continue status is `0xffff`; `waitid` reports
  `CLD_STOPPED`/`CLD_CONTINUED`. Stopped tasks remain waitable children.
* `TIOCSWINSZ` updates the geometry and sends SIGWINCH to the foreground group
  only when the value changes; `TIOCGWINSZ` returns it.

## Locking

`PTY_LOCK` never nests with `SCHED_LOCK`. ISIG, SIGWINCH, TIOCNOTTY and
background-job signals are collected in a bounded `Actions` batch and sent
after the PTY lock is dropped. `pty::release` only records a hangup and calls
`defer_wake`, because descriptor teardown may already hold `SCHED_LOCK`.
`wake_task` refuses to wake a `TASK_STOPPED` task, so a queued byte cannot
silently resume a stopped job.

## Remaining gaps (not implemented)

* No PTY packet mode: `TIOCPKT`, `TIOCGPKT`, `TIOCSETD`, `TIOCGETD`.
* No `TIOCGSID`, `TIOCGPTPEER`, `TIOCSTI`, `TIOCSIG`, `FIOASYNC`.
* No orphaned-process-group semantics: a background read in an orphaned
  process group still stops with SIGTTIN instead of returning `EIO`.
* `TIOCSPGRP` requires the target group leader to be alive; Linux allows any
  live process group id.
* Only session leaders can `TIOCSCTTY`; root is not granted the CAP_SYS_ADMIN
  steal path.
* The serial console and `/dev/console` are not controlling terminals; only
  PTYs are. There is no `TIOCGWINSZ` pixel-perfect console driver and no
  `SIGWINCH` for the VGA text console.
* Stop signals are delivered only at syscall boundaries or when another task
  explicitly stops the target. A CPU-bound user program that never makes a
  syscall still sees the stop at its next timer preemption (the scheduler
  honours `TASK_STOPPED`), but a caught signal frame is built only on a syscall
  return.
* No flow control (`IXON`/`IXOFF` are stored but VSTOP/VSTART are not acted on).
* No job-control support for the native FerrumOS ABI (there is no native
  session/tty ABI); the native shell keeps its own process model.
