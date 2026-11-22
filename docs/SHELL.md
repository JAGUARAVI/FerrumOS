# FerrumOS native POSIX shell core (M1) + interactive job control

Status: M1 core merged (`53ea838c`; heap fix `42767a21`).  Interactive
job control on a controlling PTY (the A55 native terminal ABI) is implemented
in `user/programs/sh.rs` and gated by `make test-shelljobs`.  Real bash
5.2.21 and its loadable-builtin `.so` ABI are separately proven through the
Linux ABI (`make test-bash-plugins`, see `docs/PLUGINS.md`), not by this
native shell.

`/bin/sh` is `user/programs/sh.rs`, a freestanding native FerrumOS ELF:

* no libc, no `std`, no Linux ABI;
* every syscall enters through `int 0x80` or the native `syscall` entry and
  the native syscall table (`Task.abi == 0`);
* it is a real lexer/parser/expander/executor, not a wrapper around bash,
  dash or BusyBox; `exec` replaces the native image in place through
  `SYS_EXEC`.

This is **not** bash/zsh parity, not a login manager and not a plugin host.
The matrix below is deliberately conservative: native job control works,
while line editing, `trap`, background builtins and cross-ABI signals are
explicitly absent.

## Build and run

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
make

# In the FerrumOS shell:
run /bin/sh --selftest
run /bin/sh -c 'echo "$((2+3*4))"'
run /bin/sh /disk/shell/builtins.sh
```

`sh` accepts:

```text
sh [-c COMMAND [name [args...]]] [-s] [-i] [-x] [-e] [-u] [SCRIPT [args...]]
```

`-i` prints an expanded `PS1` (default `sh> `) and keeps in-memory command
history (`history`, `history N`, `history -c`, `HISTSIZE` / `HISTCONTROL`
`ignoredups`/`ignorespace`).  When stdin is a PTY, `-i` also enables job
control: see [Interactive job control](#interactive-job-control-a55) below.
There is still no line editing/arrow keys, completion, persistent `HISTFILE`
or `PS2` continuation prompt.  `-c` and a script file remain the supported
automation paths.

The core regression target is:

```sh
make test-shell
```

It boots one QEMU/TCG machine, runs the in-shell parser/expansion selftest,
then runs the same builtin-only scripts through native `/bin/sh` and through
the host `dash` (dynamic PIE, through the in-tree ld.so/libc via a static
launcher) and compares the marked stdout regions and exit statuses.  It also
runs native `/bin/shtool` cases for `SYS_SPAWN_EX`, `SYS_DUP2`, argv/envp,
pipelines, redirections, heredocs, background `&` + `wait`, and `cd`+`PWD`.

The interactive job-control target is:

```sh
make test-shelljobs
```

It runs `/bin/shjobprobe` on BIOS and UEFI.  The probe owns a `/dev/ptmx`
master, spawns `sh -i` on the slave and drives the terminal: background
`sleep 30 &`, `$!`, `jobs`, `fg %1`, Ctrl-Z, `bg %1`, `kill %1`,
`wait %1` -> status 143, Ctrl-C -> status 130, and `exit 7`.  `/bin/sleep`
is the native 20 ms-chunk delay utility used by that test; chunking keeps
SIGTSTP/SIGTERM delivery responsive even though a blocked `SYS_SLEEP` is not
itself interrupted.

## Compatibility matrix

### Implemented (M1)

| Area | Status |
|------|--------|
| Quoting | single quotes, double quotes, backslash escapes, line continuation, quote removal |
| Comments | `#` at token start |
| Simple commands | assignment prefixes, words, redirections in any order |
| Redirections | `<`, `>`, `>>`, `2>`, `2>&1`, `n>&m`, `n<&m`, here-documents `<<` / `<<-` |
| Lists | `;`, newline, `&` (external commands), `&&`, `||`, `!` |
| Pipelines | `|`; all-static-external stages run concurrently with `SYS_PIPE`; mixed/builtin stages use bounded temp files |
| Compound | `if/elif/else/fi`, `while/until/do/done`, `for ... in .../do/done`, `for name; do`, `case/esac`, `{ ...; }`, `( ... )` |
| Functions | `name() { ...; }`, positional args, `return`, `$?` |
| Loop control | `break [n]`, `continue [n]` |
| Parameters | `$X`, `${X}`, `${X:-w}`, `${X:=w}`, `${X:+w}`, `${X:?w}`, `${#X}`, `${X#p}`, `${X##p}`, `${X%p}`, `${X%%p}` |
| Special parameters | `$?`, `$#`, `$0`, `$1`..`$9`, `$@`, `$*`, `$$`, `$!`, `$-` (empty) |
| Command substitution | `$(...)`, backquotes (in-process capture via a `/tmp` temp file) |
| Arithmetic | `$((...))`: `+ - * / %`, unary `+ - ! ~`, `<< >>`, comparisons, `== !=`, `& ^ |`, `&& ||`, `?:`, parentheses, variables, assignment operators (`= += -= *= /= %= <<= >>= &= ^= |=`), comma |
| Splitting | IFS field splitting (default whitespace and basic custom IFS), quoted suppression |
| Pathname expansion | `*`, `?`, `[...]`, ranges, negation, dot-file rule, `SYS_READDIR`, sorted results |
| Tilde | `~` and `~/...` via `HOME` (not `~user`) |
| Builtins | `:`, `.`, `break`, `continue`, `cd`, `pwd`, `echo`, `printf`, `export`, `unset`, `set`, `shift`, `test`, `[`, `eval`, `exit`, `return`, `read`, `umask`, `type`, `command`, `wait`, `jobs`, `fg`, `bg`, `kill`, `disown`, `exec`, `history`, `true`, `false` |
| Prompt/history | expanded `PS1` (`\u \h \H \w \W \$ \! \# \n \\`, `\[`/`\]` ignored); in-memory `history` with global numbering and `HISTSIZE`/`HISTCONTROL` |
| External programs | native static ELF via `SYS_SPAWN_EX`; non-native/Linux ELF via `SYS_SPAWN_LINUX` fallback; PATH search, argv/envp, inherited stdio |
| Job control | on a controlling PTY: `setsid`/`TIOCSCTTY`, shell pgrp, per-job native pgrp, `TIOCSPGRP`/`TIOCGPGRP`, saved/restored termios, `jobs`/`fg`/`bg`/`kill %n`/`disown`, `&`, `$!`, stopped/continued/terminated notices, `wait_status` statuses, SIGINT/SIGTSTP/SIGCONT |
| `exec` | in-place native image replacement via `SYS_EXEC` with argv/envp; external native ELF only (status 126/127 on failure; builtins/functions cannot replace the shell) |

### Partial / deliberately approximate

| Area | Limitation |
|------|------------|
| Subshell `( ... )` | executed in the same process with variable/function/cwd/positional/umask save+restore; no PID isolation, no separate address space, `$$` is unchanged. `exit` ends the subshell only. |
| Command substitution | same-process state save/restore; output is captured through a `/tmp` file (needed because the native ABI has no fork/pipe concurrency for builtins). Large outputs are OK; side effects are contained by save/restore, not by a real child. |
| Background `&` | external commands and all-external pipelines only; background builtins/compounds return status 2 with an explicit error (no fork). Each background native job gets its own pgrp; `$!` names the last spawned child; `wait` reaps tracked jobs. |
| Signals | interactive shell catches SIGINT and ignores SIGQUIT/SIGTSTP/SIGTTIN/SIGTTOU; native job signals are delivered by `SYS_KILL`/`kill %n` and the PTY gate. No `trap`, no `SIGCHLD` handler and no signal status for Linux-ABI children. |
| `cd` / `pwd` | shell-internal logical cwd and `PWD`/`OLDPWD`; the kernel has no native `chdir`/`getcwd` syscall, so native children receive `PWD` but relative paths are resolved by the shell before spawning. |
| `umask` | stored and printed by the shell; native `open(O_CREAT)` uses the kernel credential umask, so a shell `umask` change does not change newly created file modes. |
| `test -r/-w/-x` | native `stat` has no mode bits, so these test existence rather than access permission. `-f/-d/-e/-s` are real. |
| `printf` | `%s %b %c %d %i %u %o %x %X %%`, width/precision/flags; no `%f/%e/%g` floating point. |
| `set` | `-e`, `-x`, `-u`, `+e/+x/+u`, `--`, positional replacement; `-e` is a list-level approximation, not full POSIX errexit context tracking. |
| IFS | custom IFS is handled byte-wise; POSIX's full whitespace/non-whitespace empty-field corner cases are not exhaustive. |
| `export -p` / `set` listing | prints `NAME=value` with simple shell quoting, not dash's exact output format; oracle tests avoid these listings. |
| Non-stdio pipeline redirection | `3>...` on a stage inside a concurrent all-external pipeline is parsed but the extra descriptor is not installed in that child; `0/1/2` redirections are. |
| Pipeline status | status is the last stage; no `pipefail`. |
| Function/`command` lookup | functions first, then builtins, then PATH; `command` bypasses functions. Special-builtin assignment persistence is simplified (assignment prefixes are temporary for all builtins). |

### Not implemented / blocked

These are **not** faked and are not claimed as compatibility:

* **Interactive line editing**: no readline/emacs/vi mode or arrow-key
  history, no tab completion, multiline `PS2` editing or persistent
  `HISTFILE`.  Input relies on the PTY's canonical line discipline, so
  Ctrl-C/Ctrl-Z and erase/kill work, but the shell does not edit lines.
* **Job control scope**: only native images can form job groups.  Without a
  native fork, builtins/compound commands cannot be backgrounded, and
  Linux-ABI children cannot be put in a native pgrp or signaled with POSIX
  semantics (see the job-control section).
* **Native in-place `exec`**: implemented through `SYS_EXEC` (56) for
  external native ELF files, with argv/envp and non-`FD_CLOEXEC` descriptor
  survival.  Builtin and function names cannot replace the shell (status 126),
  and a failed exec leaves the old image runnable.
* **Linux ELF children**: the shell tries `SYS_SPAWN_EX` first and falls
  back to `SYS_SPAWN_LINUX` (57) when the file is not a static native
  ET_EXEC.  `make test-shell` runs `/disk/shell/status.sh` through
  `/bin/exec-dash` from the native shell, so real dynamic dash/libc executes
  as a Linux child and its exit status propagates.  There is no native
  fork/vfork, and native `SYS_KILL` to a Linux child does not deliver POSIX
  signals.
* **`trap` / general signals**: no trap table, no user-installed shell
  handlers and no `SIGCHLD`-driven prompt redraw.  The interactive shell has
  the fixed signal policy described above.  `kill` follows `SYS_KILL`:
  native targets get POSIX signals; a positive Linux-ABI target keeps the
  historical `kill(pid, exit_code)` bridge, not a POSIX signal.
* **Bash/zsh extensions**: arrays, associative arrays, `[[ ]]`, `$'...'`,
  `${var//pat/repl}`, brace expansion, `<( )`/`>( )`, `local`, `declare`,
  `typeset`, `mapfile`, `readarray`, `shopt`, `set -o` long options,
  `PIPESTATUS`, `pipefail`, `PROMPT_COMMAND`, zsh modules, glob qualifiers,
  `globstar`, process substitution, `coproc`, arithmetic `for ((...))`.
* **Other POSIX utilities**: `getopts`, `readonly`, `alias`/`unalias`,
  `times`, `ulimit`, `hash`, `type -a`, `command -V` is basic, `printf`
  floating point, `cd` CDPATH, `pushd`/`popd`/`dirs`.
* **Loadable builtins / plugins**: bash `enable -f` and zsh modules require
  their C ABI, symbol resolution and dynamic module loader.  FerrumOS has no
  such shell plugin ABI; implementing one is out of scope.  This shell cannot
  be described as compatible with bash/zsh plugins.

## Interactive job control (A55)

`sh -i` initializes job control only when fd 0 answers `TCGETS`, i.e. it is a
PTY slave.  A serial-console `/bin/sh -i` still prints prompts and keeps
history, but `fg`/`bg` report that job control is inactive.

### Terminal/session setup

1. Install the interactive dispositions: catch `SIGINT`, ignore `SIGQUIT`,
   `SIGTSTP`, `SIGTTIN` and `SIGTTOU`.
2. `TCGETS` on fd 0 and keep that `struct termios` as the shell's saved
   line discipline.
3. If the shell is a session leader already (`getsid(0) == getpid()`), call
   `TIOCSCTTY` to acquire the slave explicitly.  If the PTY has no
   controlling session (`TIOCGPGRP` reports 0), call `setsid()` and then
   `TIOCSCTTY`.  If another session owns the PTY (a nested shell), stay in
   that session, call `setpgid(0, 0)`, and take the foreground with
   `TIOCSPGRP`; the original foreground group is restored on exit.
4. Make the shell's pgrp the terminal foreground group.  `job_control` is
   enabled only when `TIOCSPGRP` succeeds.

Before a foreground native job runs, the shell calls `TCSETS` with its saved
termios and then `TIOCSPGRP(job_pgid)`.  When the job exits or stops it calls
`TIOCSPGRP(shell_pgid)` and restores the same termios, so a child that leaves
raw mode cannot break the next prompt.

### Job table and builtins

`jobs [%n] [-l]` prints `[n]` plus the current (`+`) / previous (`-`) marker,
`Running`, `Stopped`, `Stopped (tty input/output)` or the terminating signal
name, the command text and (with `-l`) the live pids.  Job numbers are
monotonic; a stopped foreground job keeps its number and can be resumed.

| builtin | behaviour |
|---------|-----------|
| `jobs [%n] [-l]` | reap events, list live/stopped jobs; `%n` filters (`%+`, `%-`, `%prefix` also accepted) |
| `fg [%n]` | default is the most recent stopped job; takes the terminal, prints the command, sends `SIGCONT` if it was stopped, waits, returns the job status |
| `bg [%n]` | resumes a stopped native job with `SIGCONT` and marks it background |
| `kill [-s SIG\|-SIG] pid\|%n` | default `SIGTERM`; `%n` targets the whole native pgrp with `kill(-pgid, sig)`; `kill -l` prints the bounded list; signal 0 probes |
| `disown [%n]` | hides the job from `jobs`/`fg`/`bg`; the shell still reaps it silently |
| `wait [pid\|%n]` | job-control mode waits for native job events; a signal death/stop returns `128+sig` (`143` for `SIGTERM`, `130` for `SIGINT`) |
| `&` / `$!` | a native external command or all-native pipeline becomes a background job; `$!` is the last pid, `[n] pgid` is announced |

A foreground/interactive SIGINT reports `130`; a stopped job reports
`128+20 = 148` until it is resumed.  Normal exit codes propagate through
`wait_status` using the Linux encoding helpers in `user/userlib.rs`
(`WIFEXITED`, `WIFSIGNALED`, `WIFSTOPPED`, `WIFCONTINUED`).

### Syscalls used

Native table only: `SYS_IOCTL` (58: `TCGETS`/`TCSETS`, `TIOCSCTTY`,
`TIOCGPGRP`/`TIOCSPGRP`), `SYS_SETSID` (59), `SYS_GETPGRP` (60),
`SYS_GETSID` (61), `SYS_SIGACTION` (62) plus the `SYS_SIGRETURN` (63)
restorer from `userlib`, `SYS_WAIT_STATUS` (65), `SYS_SETPGID` (67),
`SYS_DUP2` (54), `SYS_SPAWN_EX` (55), `SYS_KILL` (13 signal form) and
`SYS_SLEEP` (5).  No Linux `syscall` number is used by the shell.

### Process groups

Every native foreground/background job is one process group.  The parent
calls `setpgid(child, leader)` for each stage immediately after
`SYS_SPAWN_EX`; the terminal then addresses the group.  `TIOCSPGRP` validates
that the group leader exists, names itself, and belongs to the terminal's
session, so the shell pre-creates the pgrp before handing over the terminal.

### Ctrl-C, Ctrl-Z, SIGCONT and notifications

The PTY line discipline (`ISIG|ICANON`) turns `^C` into `SIGINT` and `^Z`
into `SIGTSTP` for the foreground pgrp.  The shell's own group is not the
job, so it does not receive those signals during a foreground wait.
`SYS_WAIT_STATUS(-1, WNOHANG|WUNTRACED|WCONTINUED)` drains exits, stops and
continues; stops print `[n]+ Stopped ...`, `bg`/`fg` use `SIGCONT`, and
terminations print the signal name (`Terminated`, `Killed`, `Interrupt`, ...).
`SIGINT` at the prompt sets a one-byte flag in the handler; the line reader
abandons the partial line and reprints the prompt.

### Honest gaps

* **Spawn pgrp race**: A55 `spawn_ex` has no pgid field.  The parent installs
  the child pgrp immediately after spawn.  A background child that reads the
  terminal in its first instructions could briefly belong to the shell's
  foreground group.  The test jobs (`sleep`) never read the terminal; a
  correct fix is an additive `spawn_ex` flag or a native vfork/fork.
  Likewise, a pipeline uses its first stage as pgrp leader; if that stage
  exits before the parent's `TIOCSPGRP`, the kernel rejects the group because
  the leader no longer exists, and the remaining stages lose foreground
  access.  Long-lived leaders need a spawn-time pgid or fork.
* **No fork**: background builtins and compound commands (`{ ...; } &`,
  `if ... &`, function calls) still fail with an explicit status 2.  There is
  no subshell PID isolation for `( ... )`.
* **Linux-ABI children**: native `SYS_KILL` cannot signal a Linux task with
  POSIX semantics (a positive Linux target keeps the historical
  `kill(pid, exit_code)` bridge), and Linux children get a fresh session from
  `spawn_linux`, so they cannot join a native pgrp.  They are waited
  synchronously and are not `fg`/`bg`/`%n` jobs.  Ctrl-C/Ctrl-Z do not reach
  them through this shell.
* **No orphaned-pgrp policies**: no `SIGHUP`/`SIGCONT` fan-out to orphaned
  job groups on shell exit beyond what the PTY session-leader hangup does;
  `disown` simply stops reporting/reaping by name.
* **No line editor, completion, persistent history, multi-terminal sessions**
  (`/dev/tty` is resolved per session), `TIOCGWINSZ` resize redraw or
  `SIGWINCH` handler.  `jobs` notifications are polled at prompts/commands
  because there is no `SIGCHLD` handler.
* **`waitpid` pgrp subject**: `SYS_WAIT_STATUS` supports one child or any
  child, not `waitpid(0, ...)`/`waitpid(-pgrp, ...)`; the shell's job object
  tracks the pid set itself.  `wait %n`/`wait` also returns `128+sig` as soon
  as a job is fully stopped (leaving it in the table) instead of blocking
  until it is continued and terminated.
* **Termios**: only saved/restored at foreground hand-off; the shell does not
  implement its own line editing, `TOSTOP` policy beyond the kernel gate, or
  per-job terminal modes.

## Native ABI additions (v0.4)

Two additive shell syscalls (`54`/`55`) follow the native file API
(`45`–`53`); existing numbers and calling conventions are unchanged.  See
`docs/SYSCALL_ABI.md`.

### 54 `dup2(oldfd, newfd)`

Duplicate `oldfd` onto `newfd`, closing the previous occupant.  Returns
`newfd` or a negative native errno.  Implemented with the shared refcounted
`fdtable::dup_to`, so the open-file description offset/flags are shared.

### 55 `spawn_ex(request_ptr)`

```c
struct SpawnString { uint64_t ptr, len; };
struct SpawnReq {
    uint64_t path_ptr, path_len;
    uint64_t argv_ptr, argc;
    uint64_t envp_ptr, envc;
    int32_t  stdin_fd, stdout_fd, stderr_fd; // -1 = keep inherited
    uint32_t flags;                          // must be 0
};
```

* At most 64 argv and 64 envp strings, each at most 4096 bytes.
* The child inherits the caller's non-`CLOEXEC` fd table exactly like
  `SYS_SPAWN`; each non-negative stdio fd is then `dup2`-ed in the child.
* The initial user stack is
  `[argc][argv...][NULL][envp...][NULL]`; `user/userlib.rs` now parses it and
  exposes `env_count()` / `env_get(i)`.
* Legacy `SYS_SPAWN(path, len, stdout_fd)` still passes an empty environment
  and its historical pipe-stdout behaviour.

### `open` flags and regular-file writes

`SYS_OPEN` now interprets `O_WRONLY=1`, `O_RDWR=2`, `O_CREAT=0x40`,
`O_TRUNC=0x200`, `O_APPEND=0x400`; flags `0` keeps the old read-only
behaviour.  `SYS_WRITE` accepts a regular-file descriptor and advances the
shared offset (or re-reads the size for `O_APPEND`).  `O_TRUNC` is implemented
as an empty replacement write because FerrumFS1 has no truncate primitive.
In-memory `/tmp`/initrd COW nodes gained write-at support.  FerrumFS2 keeps its
native `write_at`; FerrumFS1/FAT32 use a read-modify-replace fallback (correct
but O(file size) for each partial write).  These changes are what make shell
redirection, command substitution scratch files and pipeline intermediates
work without a Linux ABI.

## Test evidence

```sh
make test-shell
```

Expected tail:

```text
Native POSIX shell core M1
  PASS lexer/parser/expansion selftest
  PASS builtins match dash oracle (stdout + status)
  PASS pipelines/redirections/heredocs/external native programs
  PASS SYS_SPAWN_EX argv/envp/stdin/stdout/stderr + SYS_DUP2
  RESULT: PASS
```

`make test-shelljobs` is the interactive gate:

```text
== native shell interactive job control (PTY, BIOS + UEFI)
PASS bios: PASS (14 checks, shelljobs-bios.log)
PASS uefi: PASS (14 checks, shelljobs-uefi.log)
SHELLJOBS: PASS (BIOS + UEFI, 14 checks each)
```

It asserts the prompt, `[1]` background announcement, `$!`, `jobs` Running,
`fg %1`, the Ctrl-Z Stopped notice, `bg %1`/Running, `kill %1`,
`wait %1` -> 143, `jobs` gone, Ctrl-C -> 130, and `exit 7`; no probe panic is
allowed.  Logs are `build/shelljobs-{bios,uefi}.log`.

`make test` also runs `/bin/apitest`, which now exercises `spawn_ex`, `dup2`
and native `open`/write/read on `/tmp`.  `make test-linux`, `make test-threads`,
`make test-fs`, `make test-ffs2`, `make test-usb-storage`,
`make test-net-sockets`, `make test-browser`, `make test-nativejs`,
`make test-dom`, `make test-evdev`, the SMP 1/2/4 BIOS and UEFI 4 boots and
`make verify` remain the regression gates for the preserved subsystems.
