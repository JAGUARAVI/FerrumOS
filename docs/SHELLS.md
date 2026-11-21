# Shells on FerrumOS: research and plan

**Status:** research + measured compatibility. FerrumOS has no native
userland shell yet; the kernel shell and GUI terminal are command launchers.
Static `dash` and BusyBox `sh` run non-interactive POSIX scripts through the
Linux ABI after the fd/fcntl fixes, but pipelines and external commands are
blocked on `pipe2` and fork-like `clone`.

## 1. What exists today

| Component | State |
|---|---|
| Kernel shell (`kernel/src/shell.rs`) | command REPL, history, quote-aware tokenizer, no scripting/pipelines/jobs |
| GUI terminal (`user/gui/terminal.rs`) | built-in `help`/`ls`/`cat`/`run`/`mem`/`ps`, no general shell |
| Native userland | no `/bin/sh`; `SYS_SPAWN(path, stdout_fd)` only, no argv/stdin/cwd/env |
| Linux ABI | glibc/PIE/threads/futex/high mmap; dynamic 1024/65536 fd table; `fcntl`; AF_UNIX/memfd/PTY/pipe2/poll; no fork/exec/wait4/signals/epoll |
| Static `dash` | starts; scripts with variables/`if`/`for`/functions work; pipelines fail `Pipe call failed`; external commands fail `Cannot fork` |
| BusyBox `sh` | same boundary: scripts work; pipe `Function not implemented`; external `Invalid argument` (fork) |

Evidence (FerrumOS serial, main tree):

```text
linux /disk/bin/dash /disk/test1.sh
DASH-SCRIPT-OK
linux: pid 2 exited (0)

linux /disk/bin/dash /disk/test2.sh
value=42

linux /disk/bin/dash /disk/test4.sh
IF-OK
FOR-1
FOR-2
FOR-3
FUNC-ok

linux /disk/bin/dash /disk/test5.sh
/disk/test5.sh: 0: Pipe call failed

linux /disk/bin/dash /disk/test6.sh
/disk/test6.sh: 1: Cannot fork
```

BusyBox `sh` prints `can't create pipe: Function not implemented` and
`can't fork: Invalid argument` for the same cases on the old 16-fd build.
`fcntl(F_DUPFD,10)` and a 16-fd table were required just to open a script;
that cap is gone (the table now scales to 1024 soft / 65536 hard), but the
transcript above predates the dynamic table and is kept as history.

## 2. Candidate comparison

Sizes are Ubuntu 24.04 package data and a locally built static dash; they are
indicative, not a promise. `dash` static stripped is **908,112 bytes**.

| Shell | Language/standard | Size / deps | Job control | Realistic FerrumOS path |
|---|---|---|---|---|
| **dash** | C, POSIX sh | 130 KiB dynamic, 908 KiB static stripped; libc only | minimal | **first Linux-ABI target** after fork/exec/pipe2/dup2/wait4/signals |
| **mksh** | C, Korn/POSIX | 1.6 MiB installed; libc | yes | second; needs same process layer + termios |
| **BusyBox sh** | C, POSIX-ish + applets | 2.1 MiB static | limited | recovery/initramfs; one binary with coreutils |
| **toybox** | C, BSD | 3.3 MiB installed | minimal | alternative to BusyBox |
| **bash** | C, POSIX + extensions | 1.9 MiB installed + libtinfo; dynamic | yes | later; large, readline/terminfo/locale/NSS surface |
| **yash** | C, POSIX | 1.4 MiB installed | yes | possible later |
| **zsh** | C, extensions | 2.4 MiB + modules/tinfo | yes | later |
| **fish** | C++ (3.x) / Rust (4.0) | 3.4 MiB + Python/terminfo deps | yes | not POSIX; later |
| **Nushell** | Rust, structured | large, std | yes | not POSIX; possible Linux binary later |
| **shrs / ion** | Rust, std | crate/binary | varies | not POSIX; research only |
| Native shell (new) | Rust no_std + alloc | small, no libc | later | **recommended first for FerrumOS itself** |

The current Linux ABI is a long way from a POSIX shell: `dash` on the host
needs `clone`, `wait4`, `pipe2`, `dup2`, `fcntl`, `rt_sigaction`, and usually a
controlling terminal. FerrumOS now has `fcntl`, `dup2`, `pipe2`, AF_UNIX,
memfd, PTY/termios and a dynamic 1024/65536 fd table; the remaining gap is the
process layer (`fork`-like clone, `execve`, `wait4`, signals).

## 3. Required features by layer

### Core POSIX script mode (no job control)
- `fork`-like `clone` (copy address space), `execve`, `wait4`.
- `pipe2`, `dup2`/`dup3`, `fcntl` FD_CLOEXEC, `close_range`.
- `openat`/`read`/`write`/`stat`/`access`/`getcwd`/`chdir`.
- Environment and `argv` construction; a per-process cwd.
- Basic signals: `SIGCHLD`, `SIGINT`, `SIGPIPE`, `SIGTERM`; `rt_sigaction`.
- Redirection, `&&`/`||`, command substitution, globbing.
- A shell needs an fd table larger than 10; dynamic 1024 is the target.

### Interactive shell
- A controlling terminal/PTY (`/dev/ptmx`, `/dev/pts/N`), termios:
  `TCGETS`/`TCSETS`, `TIOCGWINSZ`, `TIOCGPGRP`/`TIOCSPGRP`, `isatty`.
- Process groups/sessions, `setpgid`, `tcsetpgrp`, `SIGTTIN`/`SIGTTOU`.
- Line editing/history (readline or a small in-tree editor); the kernel
  console or GUI PTY must expose a tty.
- Job control (`&`, `jobs`, `fg`, `bg`, Ctrl-Z) needs signals and groups.

### Native shell (no Linux ABI)
- `alloc` + a `GlobalAlloc` over `SYS_MMAP` (or the Boa heap).
- `SYS_SPAWN_EX(path, argv, env, cwd, stdin, stdout, stderr)`; today
  `SYS_SPAWN` takes only a path and a stdout pipe.
- `SYS_PIPE` exists; add `SYS_DUP2`/spawn-fd passing for pipelines.
- Per-task cwd/environment and `PATH` lookup in the shell.
- `SYS_READDIR` for globbing; `SYS_OPEN`/`WRITE_FILE` for redirection.
- `SYS_WAIT`/`WNOHANG`, `SYS_KILL`; process groups later.

## 4. Native shell design (recommended Phase 1)

A small no_std Rust `/bin/sh`:

- **Lexer/parser**: quoting (`'`, `"`, escapes), variables (`$x`, `$?`,
  `$0`, `$#`, `$@`), assignments, `;`, `&&`, `||`, pipelines, redirection.
- **AST/executor**: simple commands, `if/elif/else`, `for`, `while`, functions,
  `break`/`continue`, `return`; no arithmetic expansion initially.
- **Builtins**: `cd`, `pwd`, `echo`, `printf`, `export`, `unset`, `set`,
  `test`/`[`, `true`, `false`, `exit`, `read`, `source`, `exec`, `command`.
- **External commands** via `SYS_SPAWN_EX`/`SYS_WAIT`; pipelines via pipes and
  fd passing; redirection via open + fd args.
- **Heap**: `alloc` + mmap-backed allocator; fixed limits for parser/AST to
  stay honest.
- **Tests**: a POSIX subset suite with `dash` as the host oracle; run scripts
  on FerrumOS and diff expected output. No claim of full POSIX until the
  suite covers it.

This makes the OS self-hosting without Linux compatibility and is much
smaller than porting bash/zsh.

## 5. Linux compatibility shell plan

1. **dash scripts** (in progress): add `pipe2`, `dup2`, fork-like `clone`,
   `execve`, `wait4`, basic signals. Once `dash /script` can run a pipeline and
   an external `/bin/hello`, add it as `/disk/bin/sh`.
2. **Interactive dash**: PTY + termios + process groups; then `dash -i`.
3. **mksh**: same process layer, more job control; useful test of termios.
4. **BusyBox**: one static binary with `sh` + applets for recovery; optional.
5. **bash/zsh/fish**: only after a PTY/terminfo/locale stack and, for fish,
   a Rust/std or C++ runtime; not a first target.
6. **Nushell/ion/shrs**: not POSIX; treat as optional userland experiments.

## 6. Current blockers (measured)

| Blocker | Evidence | Owner |
|---|---|---|
| fork-like `clone` | dash `Cannot fork`, BusyBox `can't fork` | process agent A21 |
| `pipe2` | dash `Pipe call failed`, BusyBox `can't create pipe` | A21 |
| `execve`/`wait4` | needs fork/exec tests | A21 |
| signals/job control | no delivery; Ctrl-C is kernel-level | A21 |
| PTY/termios | `/dev/ptmx` absent until IPC/PTY merge | A22 |
| dynamic fd table | 16 inline fds; dash needs fd 10 | A25 |
| cwd/env/argv in native ABI | `SYS_SPAWN` path+stdout only | process/file API v2 |

A24’s design (`docs/PROCESS_FILE_API.md`) covers the dynamic fd table,
`spawn_ex`, process handles, io_uring-like rings and the Linux mapping.

## 7. References

- POSIX.1-2024 Shell Command Language.
- `dash`: <http://gondor.apana.org.au/~herbert/dash/>
- `mksh`: <http://www.mirbsd.org/mksh.htm>
- BusyBox: <https://busybox.net/>
- toybox: <https://landley.net/toybox/>
- Bash: <https://www.gnu.org/software/bash/>
- fish 4.0 Rust rewrite: <https://fishshell.com/blog/fish-4b/>
- Nushell: <https://www.nushell.sh/>
