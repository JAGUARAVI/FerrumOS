# Shells, job control, and shell plugins

FerrumOS has a native POSIX-style shell, `/bin/sh`, a freestanding native
program (`int 0x80` / native `syscall` entry, no libc, no Linux ABI).
Real `dash`, BusyBox `sh`, GNU bash and zsh also run as Linux-ABI tasks, and
bash loadable builtins and zsh modules load through those programs' own
`dlopen`/`dlsym` code. There is no native shell plugin ABI.

| Surface | Status | Gate |
|---|---|---|
| Native `/bin/sh` language, builtins, expansion, redirection, functions | Implemented | `make test-shell` |
| Native in-place `exec` (`SYS_EXEC`) | Implemented | `make test-exec` |
| Native parent → Linux-ABI child spawn (`SYS_SPAWN_LINUX`) | Implemented | `make test-native-linux` |
| Interactive line editor and persistent history | Implemented, bounded | `make test-shell-edit` |
| Default `ferrum:` prompt, `help`/`help NAME`, `clear` | Implemented, bounded | `make test-shell` |
| Interactive job control on a controlling PTY | Implemented, bounded | `make test-shelljobs` |
| Native PTY/termios/process-group/signal surface | Implemented, bounded | `make test-nativepty` |
| `dash` / BusyBox `sh` under the Linux ABI | Implemented within the tested scripts | `make test-shell`, `make test-dash-job`, `tests/linux/process_test.py` |
| GNU bash + ELF loadable builtins under the Linux ABI | Bounded | `make test-bash-plugins` |
| zsh 5.9 + a `zmodload` module under the Linux ABI | Bounded | `make test-zsh-module` |
| Native shell plugin ABI | Not implemented | — |

The test machine is QEMU with TCG (no `/dev/kvm` here), BIOS and, where stated, UEFI; no hardware validation is claimed.

## Two command interpreters

`/bin/sh` must not be confused with the kernel's built-in command interpreter.

| | Kernel shell | `/bin/sh` |
|---|---|---|
| Source | `kernel/src/shell.rs` | `user/programs/sh.rs` |
| Runs in | kernel, ring 0 | ring 3 native task |
| Line limit | 192 bytes, 8 history entries | 4096-byte edited line; history file below |
| Language | one command per line, quote-aware tokenizer, no pipelines/redirection/functions | POSIX-style parser, expansion, pipelines, redirection, functions, builtins |
| Starts programs | `run PATH ARGS...` (foreground, reports status), `spawn PATH ARGS...` (background), `linux PATH` / `linux-dyn PATH` for Linux ABI | `SYS_SPAWN_EX`, then `SYS_SPAWN_LINUX` fallback; `exec` replaces the image |

The kernel shell is the boot console, not a POSIX shell; scripts belong in
`/bin/sh`.

Evidence: `kernel/src/shell.rs` (`MAX_LINE`, `HIST_MAX`, `run`/`spawn`/`linux`
handlers); `user/programs/sh.rs`; `tools/mkinitrd.py` installs every
`user/programs/*.rs` as `/bin/<name>`.

## Invoking `/bin/sh`

```text
sh [-c COMMAND [name [args...]]] [-s] [-i] [-x] [-e] [-u] [SCRIPT [args...]]
```

Options are parsed one per word; combined forms (`-ie`) are not accepted, and
`-c` ends option parsing so following words become `$0` and the positional
parameters. `-s` reads stdin. With no script and no `-c`, stdin is read.
`--selftest` runs the compiled-in parser/expansion/globbing self-test and
prints `SHELL SELFTEST OK`.

Environment: the shell starts from the native initial stack's `envp`, defaults
`PATH` to `/bin:/disk/bin` and `HOME` to `/`, and exports `PWD`. `IFS`
defaults to space, tab and newline.

```text
run /bin/sh --selftest
run /bin/sh -c 'echo "$((2+3*4))"'
run /bin/sh /disk/script.sh arg1 arg2
```

Evidence: `user/programs/sh.rs` (`user_main`, `Shell::new`, `run_stdin`,
`selftest`); `user/build.sh`, `user/validate.sh`; `tools/mkinitrd.py`.

## Language surface

| Area | Detail |
|---|---|
| Quoting | single quotes, double quotes, backslash escapes, line continuation, quote removal; `#` comment at token start |
| Simple commands | assignment prefixes, words, redirections in any order |
| Redirections | `<`, `>`, `>>`, `>\|`, `2>`, `n>&m`, `n<&m`, `2>&1`, here-documents `<<` and `<<-` (tab stripping) |
| Lists | `;`, newline, `&` (external commands only), `&&`, `\|\|`, `!` |
| Pipelines | `\|`; all-static-external stages run concurrently with `SYS_PIPE`; any stage containing a builtin/compound/function uses bounded `/tmp` intermediate files, run sequentially |
| Compound commands | `if/elif/else/fi`, `while/until/do/done`, `for ... in ...`, `for name; do`, `case/esac`, `{ ...; }`, `( ... )` |
| Functions | `name() { ...; }`, positional parameters, `return`, `$?` |
| Loop control | `break [n]`, `continue [n]` |
| Parameter expansion | `$X`, `${X}`, `${X:-w}`, `${X:=w}`, `${X:+w}`, `${X:?w}`, `${#X}`, `${X#p}`, `${X##p}`, `${X%p}`, `${X%%p}` |
| Special parameters | `$?`, `$#`, `$0`, `$1`..`$9`, `$@`, `$*`, `$$`, `$!`, `$-` (always empty) |
| Command substitution | `$(...)` and backquotes, captured through a same-process `/tmp` file, trailing newlines stripped |
| Arithmetic | `$((...))`: `+ - * / %`, unary `+ - ! ~`, shifts, comparisons, bitwise and logical operators, `?:`, parentheses, variables, assignment operators (`= += -= *= /= %= <<= >>= &= ^= \|=`), comma; signed 64-bit |
| Field splitting | `IFS` splitting with quoted suppression; custom IFS is handled byte-wise and does not exhaust POSIX empty-field corner cases |
| Pathname expansion | `*`, `?`, `[...]`, ranges, negation, dot-file rule, sorted results from `SYS_READDIR`; no `globstar` or brace expansion |
| Tilde | `~` and `~/...` via `HOME`; not `~user` |
| Aliases | execution-time re-lex of the command word, bounded to 16 expansions; an alias value containing `;`, `\|`, `(` or a redirection is rejected with status 2 |
| `local` | dynamic function scoping, values restored on return |
| `readonly` | enforced on assignment, `export`, `read`, `getopts` and `unset`; a violation is fatal (status 2) in a non-interactive shell |

`${#X}` counts Unicode scalar values. Globbing reads at most 64 directory
entries per `SYS_READDIR` call per path component.

Evidence: `user/programs/sh.rs` (`parse_*`, `expand_braced`,
`expand_word_globbed`, `glob_field`, `Arith`, `lex_alias_words`);
`tests/shell/{parse,expand,control,source,features}.sh` compared against dash.

## Builtins

`:`, `.`, `alias`, `unalias`, `break`, `continue`, `cd` (including `CDPATH`
and `cd -`), `pwd`, `echo`, `printf`, `export` (`-p` accepted), `readonly`,
`local`, `unset`, `set`, `shift`, `test`, `[`, `eval`, `exit`, `return`,
`read` (`-r`, `REPLY`), `getopts` (`OPTIND`/`OPTARG`, clustered options,
leading-`:` silent mode, explicit-argument form), `umask`, `type` (`-a`,
`-p`), `command` (`-v`, `-V`), `hash` (`-r`), `pushd`, `popd`, `dirs`,
`trap` (EXIT only), `wait`, `exec`, `history`, `jobs`, `fg`, `bg`, `kill`,
`disown`, `help`, `clear`, `true`, `false`.

Behavior notes:

* `hash` caches PATH resolutions (up to 64 entries), verifies a cached path
  still exists before use, and clears the cache on `PATH` changes and `hash -r`.
* `type -a` lists aliases, functions, the builtin and every PATH match.
* `command NAME` bypasses functions but still runs a builtin when the name is
  one; for an external name it uses the native spawn path only and does not
  take the Linux-spawn fallback used for ordinary commands.
* `printf` supports `%s %b %c %d %i %u %o %x %X %%`, the `- + space 0 #`
  flags, width, precision, `*`, and the usual backslash escapes; there is no
  floating-point conversion.
* `trap` stores one EXIT action (and `trap - EXIT` clears it). A non-EXIT
  signal is reported as unsupported with status 1 rather than accepted.
* `getopts` is a real implementation tested for clustered options, required
  arguments, unknown options and silent mode.

Evidence: `user/programs/sh.rs` (`builtin_id`, `builtin_*`); `tests/shell/features.sh`;
`tests/shell/posix_core_test.py` (native cases for alias, readonly, hash,
pushd/popd, getopts, trap).

## Prompt, help, and clear

### Default prompt

`sh -i` installs this default when `PS1` is absent from the environment:

```text
"ferrum:\u@\h:\w\$ "
```

Expanded examples:

```text
"ferrum:root@ferrum:~# "
"ferrum:root@ferrum:/disk# "
```

The quotes are delimiters for the example; the default prompt itself ends in
one literal space after the prompt character.

The default visible prompt always begins with `ferrum:`.  That is a
deliberate harness contract: `tools/test_qemu.py` and `tests/cases.txt` use the
default regex `(?m)^ferrum:.*[#$>] ?$`, and the kernel shell also starts with
`ferrum:` (it prints `ferrum:/# `).  The text after `ferrum:` differs by
shell, but old cases keep matching.  A user-supplied `PS1` (in the
environment or set before the first prompt) can of course have any shape.

| Escape | Expansion |
|---|---|
| `\u` | `/etc/passwd` name for the live **euid** (root -> `root`, uid 1000 -> `ferrum`); `$USER` only as a fallback when the passwd lookup fails |
| `\h`, `\H` | first `/etc/hostname` line (falling back to `$HOSTNAME`, then `ferrum`) |
| `\w` | logical cwd, abbreviating `$HOME` |
| `\W` | basename of the logical cwd |
| `\$` | `#` when the effective uid is 0, `$` otherwise |
| `\?` | last command status (Ferrum extension; not POSIX) |
| `\!`, `\#` | next history number (the shell has no `fc` history expansion) |
| `\n`, `\s`, `\v`, `\\` | newline, `sh`, `0.1`, backslash |
| `\[`, `\]` | non-printing markers; ignored |

The authenticated euid and configured hostname are resolved only for
interactive startup (`sh -i`); `sh -c` and scripts do no prompt work.  An
inherited `USER=evil`/`HOSTNAME=evil` no longer chooses `\u`/`\h` when
`/etc/passwd` or `/etc/hostname` is readable; `login`/`su` additionally build
the shell environment from the authenticated account rather than passing
untrusted values through.  The prompt is plain text: there is no color, right
prompt, `PROMPT_COMMAND`, command-status decoration, terminal-title update,
width truncation or async work.  Set `PS1` to change it, for example
`PS1='[\?]\$ '`.  PS2 continuation editing is still absent.

POSIX shells use `/etc/profile`: when `ENV=/etc/profile` is set for an
interactive dash/BusyBox ash, the profile installs `PS1='\u@\h:\w\$ '` unless
an explicit `PS1` was already exported.  Dash/BusyBox expand those escapes
themselves (`getpwuid`/`gethostname`, not the shell's `USER` variable), and
the initial Linux UTS nodename is read once from `/etc/hostname` so `\h` and
`/bin/hostname` agree.  `make test-auth` drives the real host dash on a PTY;
the native shell prompt still starts with the historical `ferrum:` prefix,
while the kernel monitor prompt remains exactly `ferrum:/# `.

### `help`

`help` is a builtin, not a separate binary:

* bare `help` prints all implemented builtins (43 in this tree) and the
  executable names visible through `PATH`.  The PATH part is a real directory
  scan subject to the native 32-entry readdir window, plus an independent
  probe of the documented core commands, so `ls` and the other core utilities
  are listed even when they fall outside that window.  The list is bounded at
  96 names.
* `help NAME` prints one concise usage line and description for any builtin.
  For an external name it prints the documented usage when available, the
  resolved path, and otherwise says that no concise usage is built in.
  Aliases and functions are reported as such.
* an unknown name prints `help: NAME: no such builtin or PATH command` and
  returns status 1.  There are no man pages, info nodes or completion
  integration.

`help` resolves names without touching the `hash` cache, so asking for help
does not change what `hash` reports.  In an interactive shell, a missing
command also prints one hint pointing at `help` and `type`; non-interactive
scripts keep the plain `sh: NAME: not found` diagnostic for compatibility.

### `clear`

`clear` writes the ANSI sequence `ESC [ H`, `ESC [ 2 J`, `ESC [ 3 J` to stdout.
The kernel ANSI console implements home, erase-screen and erase-saved-lines,
so the framebuffer/VGA screen and its grid are cleared.  The console's serial
mirror deliberately drops escape sequences, so a serial console shows no
garbage and simply keeps its scrollback; there is no separate serial clear.
`clear` does not clear the kernel dmesg ring or history, and it does not use
`TERM`/terminfo, switch to an alternate screen, or move the cursor to a saved
position.

Because it is an ordinary builtin it respects redirections and pipelines.  The
focused `make test-shell` case saves its output to a file and checks the exact
11-byte sequence with `wc` (`0 1 11`), while the interactive line editor's
Ctrl-L remains the separate clear-and-redraw path.

## Execution model without fork

The native ABI has no `fork`, `vfork` or `clone` for native tasks (`fork` is a
Linux-ABI syscall only). The shell's process model follows from that:

* Every external command is started with `SYS_SPAWN_EX` (argv, envp, optional
  child stdio) or, if that fails, with `SYS_SPAWN_LINUX`. Up to 64 argv and 64
  envp strings are accepted, 4096 bytes each.
* `( ... )` runs in the same process with save/restore of variables,
  functions, cwd, positional parameters and umask. It has no PID isolation and
  `$$` is unchanged; `exit` ends only the subshell.
* Command substitution runs in the same process, redirects fd 1 to a `/tmp`
  file, executes the list, restores state, reads the file and unlinks it.
* `&` works for a native external command or an all-external pipeline. A
  background builtin or compound command is refused with status 2 and an
  explicit "requires fork" message. Background lists containing `&&`/`||`
  are refused for the same reason.
* Mixed pipelines (a builtin, function or compound stage) are executed
  sequentially with `/tmp` files between stages. Extra descriptors above 2
  (`3>...`) are parsed but are not installed for a stage in a concurrent
  all-external pipeline.
* A pipeline's status is the last stage; there is no `pipefail` or
  `PIPESTATUS`.

Evidence: `user/programs/sh.rs` (`exec_pipeline`,
`exec_external_pipeline`, `exec_sequential_pipeline`, `command_subst`,
`exec_and_or`); `tests/shell/posix_core_test.py` native cases for pipelines,
background `&` + `wait`, `dup2`, `SYS_SPAWN_EX` argv/envp; `tests/shell/*.sh`.

## External programs and the Linux fallback

`find_in_path` resolves a name through `PATH` (`.` for an empty component),
caches the result, and returns absolute paths for names containing `/`.
The kernel now has a native per-task cwd (`SYS_CHDIR` 106 / `SYS_GETCWD` 107)
and the VFS resolves relative paths, and a spawned child inherits the cwd.
The shell itself still keeps a logical cwd string for prompt expansion and
`CDPATH`, resolves the paths it interprets (command lookup, redirections,
scripts) against that logical cwd, passes other relative operands unchanged,
and exports `PWD` to children; its `cd` builtin does not yet call the kernel
`chdir`, so a spawned tool that overrides the inherited cwd with `PWD` still
depends on the exported variable.

For each external command the shell first calls `SYS_SPAWN_EX`. The native
loader accepts only a static native `ET_EXEC` at the user window. If that call
fails for any reason the shell calls `SYS_SPAWN_LINUX`; if both fail the error
message includes both causes and the status is 126. A name that is not found
in `PATH` gives 127. This is how dynamic dash, bash, zsh and BusyBox binaries
run from `/bin/sh`.

A Linux-ABI child is a normal waitable native child but gets its own session
from the spawn bridge. It cannot join a native process group, is waited
synchronously, is not a `fg`/`bg`/`%n` job, and does not receive POSIX signals
from native `SYS_KILL`: a positive Linux pid keeps the historical
`kill(pid, exit_code)` bridge. Ctrl-C/Ctrl-Z do not reach such a child through
the native shell.

Newly opened files use the kernel credential umask. The shell's `umask`
builtin is shell state only; it does not change the umask the kernel applies to
`open(O_CREAT)`. Native `stat` reports size and kind but not mode bits, so
`test -r/-w/-x` check existence, `test -L` is always false, and `test -ef`
compares the path strings. `test -e/-f/-d/-s` are real.

Evidence: `user/programs/sh.rs` (`find_in_path`, `spawn_simple_external`,
`spawn_native`, `spawn_linux_child`, `exec_simple`, `test_unary`,
`test_binary`); `kernel/src/syscall.rs` (`SYS_SPAWN_EX`, `SYS_SPAWN_LINUX`);
`kernel/src/user.rs` (`EXEC_MAX_STRINGS`, `EXEC_MAX_STRING_LEN`);
`kernel/src/vfs.rs` (`apply_umask`).

## In-place `exec`

`exec` replaces the current native image through `SYS_EXEC`:

* the request carries a path (1..127 bytes, valid UTF-8, no NUL), up to 64
  argv and 64 envp strings of up to 4096 bytes each;
* only a native static `ET_EXEC` is accepted; there is no shebang handling;
* `pid`, parent, native process group and session, credentials and cwd are
  preserved; non-`FD_CLOEXEC` descriptors survive and `FD_CLOEXEC` ones close;
* `brk` restarts at the new image end and the anonymous mmap cursor resets;
* a caught signal handler reverts to default, ignored dispositions stay
  ignored, and the pending/blocked signal state follows POSIX `exec`;
* failure is atomic: the old image, pid and descriptors stay runnable and a
  negative errno is returned.

`exec` with only redirections succeeds without replacing the shell.
`exec -a NAME COMMAND ...` overrides `argv[0]`. A builtin or function name is
rejected with status 126, as is a missing path (127). A Linux-ABI ELF cannot be
`exec`ed in place; the shell stays alive after a failed attempt.

Evidence: `kernel/src/syscall.rs` (`sys_exec`, `read_exec_path`);
`kernel/src/user.rs` (`exec_current`, `build_native_image`);
`user/programs/sh.rs` (`builtin_exec`); `tests/exec/exec_test.py` and
`user/programs/execprobe.rs` (failure atomicity, `syscall` and `int 0x80`
entries, argv/envp, fd survival, CLOEXEC close).

## Interactive line editor and persistent history

The editor is used only when `sh -i` has fd 0 on a terminal that answers
`TCGETS` (a PTY slave). Piped `-i` input, `-c` and script files keep the
canonical byte reader and in-memory-only history.

For each prompt line the editor reads the exact 36-byte termios, clears
`ICANON` and `ECHO`, leaves `ISIG` set so the PTY still turns `^C`, `^\` and
`^Z` into signals, edits and echoes the line itself, then restores the saved
termios before returning the line, before every child, on Ctrl-C/Ctrl-D and on
error. If `TCGETS` fails the shell falls back to canonical input rather than
pretending the fd is a terminal.

| Key | Action |
|---|---|
| printable ASCII / valid UTF-8 | insert at cursor; line bounded to 4096 bytes |
| Backspace, `0x7f`, `0x08` | delete previous character |
| Delete (`ESC [ 3 ~`) | delete character under cursor |
| Left/Right, Ctrl-B/Ctrl-F | move one UTF-8 scalar |
| Home/End (`ESC [ H/F`, `ESC [ 1~/4~/7~/8~`, `ESC O H/F`), Ctrl-A/Ctrl-E | line start/end |
| Ctrl-U / Ctrl-K / Ctrl-W | delete to start / to end / previous word |
| Ctrl-L | clear screen and redraw |
| Enter / `\r` / `\n` | submit |
| Ctrl-D | EOF on an empty line; delete at cursor otherwise |
| Ctrl-C | abandon the line, print `^C`, new prompt |
| Up/Down (`ESC [ A/B`) | previous/next history entry, preserving an in-progress draft |
| bracketed paste markers | recognised; content inserted literally, embedded CR/LF become spaces |

Redraw uses carriage return, spaces and backspaces; Ctrl-L is the only explicit
ANSI clear. Escape and UTF-8 state persists across reads, so a sequence split
at any byte boundary is not inserted as garbage; unknown CSI/SS3 sequences are
consumed and ignored.

History file resolution at interactive startup:

1. `$HISTFILE` if set and non-empty (an explicitly empty `HISTFILE` disables
   file history);
2. `$HOME/.sh_history`;
3. `/disk/.sh_history`;
4. `/tmp/.sh_history`.

Each candidate is probed with `O_WRONLY|O_CREAT|O_APPEND`; the first writable
one is used. If none is writable, history stays in memory.

* `HISTSIZE` defaults to 1000 and is capped at 10000; it bounds the in-memory
  list and drops the oldest entries.
* `HISTFILESIZE` defaults to `HISTSIZE`, is capped at 10000, and bounds the
  lines loaded/written. A rewrite is additionally capped at 256 KiB.
* A submitted command is appended to the file; exit or `history -w` rewrites
  the bounded list through a same-directory temp file plus rename. If the
  destination filesystem does not replace on rename (native memfs), the
  fallback unlinks the old file only after the temp file is complete.
* `history -w` rewrites, `-a` appends new entries, `-r` appends the file to
  memory, `-c` clears memory, `history N` prints the last N entries. Global
  numbering survives a load; loaded lines receive fresh sequential numbers.
* `HISTCONTROL=ignoredups` drops an adjacent duplicate; `ignorespace` drops a
  command beginning with a space. Loaded file lines are not re-filtered.

Evidence: `user/programs/sh.rs` (`enter_line_edit`, `edit_line`,
`hist_candidates`, `hist_rewrite`, `builtin_history`, `LINE_MAX`,
`HIST_BYTES_MAX`, `HIST_LINES_MAX`); `tests/shell/lineedit_test.py` runs
`/bin/shlineprobe` and requires 29 `SHEDIT-*` markers on BIOS and UEFI,
including exact termios restoration and HISTFILE persistence across a second
shell.

## Interactive job control

`sh -i` installs interactive dispositions (catch `SIGINT`, ignore `SIGQUIT`,
`SIGTSTP`, `SIGTTIN`, `SIGTTOU`) and calls `TCGETS`. If fd 0 is not a terminal
it stops there: prompts and history still work, but `fg`/`bg` report that job
control is inactive. On a PTY:

1. if the shell is already the session leader (`getsid(0) == getpid()`), it
   calls `TIOCSCTTY` to acquire the slave;
2. if the PTY has no foreground group, it calls `setsid()` and then
   `TIOCSCTTY`;
3. if another session owns the PTY (a nested shell), it stays in that
   session, creates its own process group with `setpgid(0, 0)` and takes the
   foreground with `TIOCSPGRP`; the original group is restored on exit;
4. `job_control` is enabled only if `TIOCSPGRP` succeeds.

Before a foreground native job runs, the shell restores its saved termios and
gives the terminal to the job's process group (`TIOCSPGRP`). When the job
exits or stops it takes the terminal back and restores the same termios, so a
raw-mode child cannot break the next prompt.

| Builtin | Behavior |
|---|---|
| `jobs [%n] [-l]` | reaps events, lists live/stopped jobs with `+`/`-` markers, state and command; `-l` adds pids; `%n`, `%+`, `%-`, `%prefix`, bare pid and default job forms are accepted |
| `fg [%n]` | default is the most recent stopped job, else the most recent job; takes the terminal, prints the command, sends `SIGCONT` if stopped, waits, returns the job status |
| `bg [%n]` | resumes a stopped native job with `SIGCONT` and marks it background |
| `kill [-s SIG\|-SIG] pid\|%n` | default `SIGTERM`; `%n` signals the whole native process group; `kill -l` prints a bounded signal list; signal 0 probes |
| `disown [%n]` | hides a job from `jobs`/`fg`/`bg`; the shell still reaps it |
| `wait [pid\|%n]` | waits for native job events; returns `128+sig` for a signal death/stop (`143` for `SIGTERM`, `130` for `SIGINT`) |
| `&`, `$!` | a native external or all-native pipeline becomes a background job; `$!` is the last pid and `[n] pgid` is announced |

Job numbers are monotonic for the life of the shell. `SIGINT` at the prompt
sets a one-byte flag consumed by the line reader, which abandons the partial
line. A stopped job reports `128+20 = 148` until continued; normal exit codes
are decoded with the `W*` helpers in `user/userlib.rs`.

Kernel surface used: `SYS_IOCTL` (58: `TCGETS`/`TCSETS`, `TIOCSCTTY`,
`TIOCGPGRP`/`TIOCSPGRP`), `SYS_SETSID` (59), `SYS_GETPGRP` (60),
`SYS_GETSID` (61), `SYS_SIGACTION` (62), `SYS_SIGRETURN` (63),
`SYS_SIGPROCMASK` (64), `SYS_WAIT_STATUS` (65), `SYS_SETPGID` (67),
`SYS_DUP2` (54), `SYS_SPAWN_EX` (55), `SYS_EXEC` (56),
`SYS_SPAWN_LINUX` (57), `SYS_KILL` (13) and `SYS_SLEEP` (5). `/bin/sleep`
sleeps in 20 ms chunks so a blocked `SYS_SLEEP` does not defer SIGTSTP or
SIGTERM for the whole duration.

Evidence: `user/programs/sh.rs` (`init_job_control`, `take_terminal`,
`reclaim_terminal`, `Job`, `poll_job_events`, `wait_job`);
`user/programs/shjobprobe.rs`; `kernel/src/pty.rs`; `kernel/src/native_sig.rs`;
`make test-shelljobs` requires 14 `SHJOB-*` markers on BIOS and UEFI
(prompt, `sleep 30 &`, `$!`, `jobs` Running, `fg %1`, Ctrl-Z stop notice,
`bg %1`, `kill %1`, `wait %1` status 143, job gone, Ctrl-C status 130,
`exit 7`).

Known job-control gaps:

* `SYS_SPAWN_EX` has no pgid field. The parent installs the child's group
  immediately after spawn; a child that reads the terminal in its first
  instructions could briefly belong to the shell's foreground group. A
  pipeline uses its first stage as group leader; if that stage exits before
  the parent's `TIOCSPGRP`, the remaining stages lose foreground access.
* `SYS_WAIT_STATUS` supports one child (`pid > 0`) or any child (`pid == -1`);
  `waitpid(0, ...)` and `waitpid(-pgrp, ...)` are not implemented. The shell
  tracks the pid set itself.
* `wait %n` returns `128+sig` when every process in a job is stopped and leaves
  the job in the table, rather than blocking until it continues and exits.
* No orphaned-process-group policy beyond the PTY session-leader hangup;
  `disown` stops reporting/reaping by name.
* No `SIGCHLD` handler: job notices are polled at prompts and commands.
* No completion, multiline `PS2` editing, reverse search, vi mode, Unicode
  display width, `SIGWINCH` resize redraw or `/dev/tty` editor when stdin is
  redirected.

## Linux-ABI shells and plugins

### dash and BusyBox `sh`

`make test-shell` runs every comparable script twice: once through native
`/bin/sh`, once through real host dash loaded as a dynamic PIE through the
in-tree `ld-linux-x86-64.so.2` and `libc.so.6` (a small static launcher
`execve`s `/disk/bin/dash`). It compares the marked stdout region and the exit
status for ten scripts: `builtins`, `parse`, `expand`, `redir`, `heredoc`,
`status`, `cwd`, `control`, `source`, `features`. The same target then runs 31
native-only cases for `SYS_SPAWN_EX`, argv/envp, `SYS_DUP2`, concurrent
pipelines, background `&` + `wait`, `exec`, readonly, alias, hash, getopts,
EXIT trap, and a real dynamic dash script (`/disk/shell/status.sh` through
`/disk/bin/exec-dash`) whose exit status 5 must propagate.

`make test-dash-job` starts `dash -i` as a session leader on a real PTY and
checks its prompt, `sleep 30 &`, `jobs`, `kill %1` and clean `exit`. This
proves the Linux controlling-terminal/job-control path under a real shell.

A static BusyBox `sh` pipeline, `>`/`>>` redirection and an external applet
are exercised by `tests/linux/process_test.py`. That harness is run directly
with `python3`; it is not a `make` target.

Limits: these are Linux-ABI integration tests, not a claim that dash/BusyBox
are installed as `/bin/sh` or that every script works.

Evidence: `tests/shell/posix_core_test.py`, `tests/shell/exec_dash.c`,
`tests/shell/*.sh`; `tests/linux/dash_test.py`;
`tests/linux/dash_job_test.py`; `tests/linux/process_test.py`;
`Makefile` targets `test-shell`, `test-dash-job`.

### GNU bash and loadable builtins

`make test-bash-plugins` copies a dynamically linked host bash, its glibc
`ld.so`, `libc` and `libtinfo` into a disposable FerrumFS image and runs:

```text
linux /disk/bin/bash --noprofile --norc -c \
  'enable -f /disk/plugins/hello.so hello; hello; echo status=$?'
```

The host harness parses the host bash version, requires major version 5 or
newer, and requires the guest `BASH_VERSION` to match. It then runs
`plugin_cases.sh`, which checks:

* load (`enable -f`), invoke, unload (`enable -d`) and reload of a real ELF
  builtin with `builtin_load`/`builtin_unload` hooks;
* a plugin that calls bash's exported `builtin_error` and libc `printf`;
* a second object walking `WORD_LIST` (`WORD_DESC *word`, not `char *`) and
  returning `EXECUTION_FAILURE` for two arguments;
* `help` using `long_doc`, `enable -a` listing, missing `NAME_struct` symbol,
  non-ELF file, missing file, and deleting all plugins.

The tested ABI is the bash 5.x `struct builtin`/`WORD_LIST` layout declared in
`tests/plugins/bash_abi.h`, copied from the bash 5.2 headers and verified
against bash-builtins 5.2.21. `BUILTIN_ENABLED` (0x01) is required.

Not covered: interactive readline, history, startup files, job control,
process substitution/coprocesses, and external dynamic programs. Linux
`munmap` is accepted but does not release mappings before task exit, so
`dlclose` reloads correctly without reclaiming address space.

Evidence: `tests/plugins/{plugin_test.py,plugin_cases.sh,bash_abi.h,hello.c,
hello_api.c,second.c,no_such_struct.c,bad.so}`; `Makefile` target
`test-bash-plugins`.

### zsh 5.9 and modules

`make test-zsh-module` requires a host zsh 5.9 binary plus its development
headers (the harness rejects other versions), copies zsh and every `ldd`
dependency into a disposable image, and builds `tests/zsh/zsh_hello.c` with
the host gcc against the real headers. The module exports the six entry
points `setup_`, `features_`, `enables_`, `boot_`, `cleanup_`, `finish_` and
registers a `zsh_hello` builtin through the features table.

The test proves, on BIOS and UEFI:

* `zsh --version` and `$ZSH_VERSION` in the guest;
* `zmodload` of the module by absolute name with `module_path=(/)`, its
  `setup_`/`boot_` messages, and successful execution of the builtin with
  arguments;
* `zmodload -u` runs `cleanup_`/`finish_` and removes the builtin;
* unload followed by reload in one process, and a second run of the builtin;
* a missing module and a non-ELF file are rejected with status 1;
* the literal `.../zsh_hello.so` argument is rejected by zsh itself before
  `dlopen` (`modname_ok()` accepts only identifier characters and `/`);
  zsh appends `.so` and searches `module_path`.

Not covered: interactive zsh, ZLE, completion, history, prompts, job control,
signals, pipelines, external commands, startup files, locale/terminfo, or
arbitrary stock modules. Every command uses `-f -c`.

Evidence: `tests/zsh/zsh_hello.c`, `tests/zsh/zsh_test.py`; `Makefile` target
`test-zsh-module`.

## Test matrix

| Target | Firmware | What fails the gate |
|---|---|---|
| `make test-shell` | BIOS | missing `SHELL SELFTEST OK`; any native/dash segment or status mismatch; missing native marker/status in the native cases, including `help`, `help NAME`, `clear` bytes, the default prompt, `\?`, and the interactive not-found hint |
| `make test-shelljobs` | BIOS + UEFI | any of 14 `SHJOB-*` markers missing, probe `SHJOB-RESULT FAIL`, kernel panic, no `run: pid ... exited` |
| `make test-shell-edit` | BIOS + UEFI | any of 29 `SHEDIT-*` markers missing, `SHEDIT-RESULT FAIL`, panic |
| `make test-exec` | BIOS + UEFI | exec failure-atomicity marker, `SHTOOL: PASS`, success on both `syscall` and `int 0x80` entries |
| `make test-native-linux` | BIOS + UEFI | `LINUXSPAWN: PASS` (static glibc child, fixture, dynamic dash, explicit stdio, wait/kill) |
| `make test-nativepty` | BIOS + UEFI | any of 24 `NATIVEPTY-*` checks, including WUNTRACED/WCONTINUED and EIO on hangup |
| `make test-dash-job` | BIOS | dash prompt, `jobs`, `kill %1`, clean exit |
| `make test-bash-plugins` | BIOS + UEFI | every plugin marker, version match, exit 0, no panic |
| `make test-zsh-module` | BIOS + UEFI | every zsh marker, version 5.9, exit 0, no panic |

The gates boot QEMU/TCG; they are slow but need no KVM. `make test-shell` and
`test-dash-job` use the BIOS `pc` machine because the ATA path needs i440fx IDE.

## Explicit gaps and non-claims

The native shell is **not** bash or zsh parity. Not implemented:

* arrays and associative arrays, `[[ ]]`, `$'...'`, `${var//pat/repl}`,
  brace expansion, `<(...)`/`>(...)`, `coproc`, `PIPESTATUS`, `pipefail`,
  `shopt`, `set -o` long options, `PROMPT_COMMAND`, zsh modules/glob
  qualifiers/`globstar`, arithmetic `for ((...))`;
* general `trap`/signal handlers: only an EXIT trap exists;
* shell-level `fork`/use of `SYS_FORK`, so no PID-isolated subshells, no
  background builtins or compound commands, and no `$(...)` concurrency;
* hash tables, indexed arrays, here-strings, `select`, `time`, `times`,
  `ulimit`, `readonly -f`, `pushd` options beyond the basic stack, full
  POSIX `set -e` errexit-context tracking;
* multiline/PS2 editing, completion, incremental search, vi mode, bracketed
  paste enablement, Unicode display width, resize redraw, color/right prompts,
  `PROMPT_COMMAND` or a terminal-title escape;
* man-page/info help, completion from `help`, `TERM`/terminfo dispatch in
  `clear`, alternate-screen switching, and serial-client scrollback clearing;
* login-shell startup files: `/etc/profile` is initrd data and is not sourced
  automatically by `/bin/sh` in these tests;
* a native shell plugin ABI.

Linux-ABI shells are also not full parity: each is proven only for the
commands in its gate. Bash and zsh do not run interactively in any test.

Evidence for the gaps: the absence of the corresponding parse/builtin arms in
`user/programs/sh.rs`; `user/programs/sh.rs` (`builtin_trap`,
`exec_pipeline` background refusal, `test_unary` `-L`); the explicit
non-claims in the plugin and zsh harnesses.

## Related documents

Native syscall numbers and structures: [SYSCALL_ABI.md](SYSCALL_ABI.md).
Kernel PTY/job-control implementation: [ARCHITECTURE.md](ARCHITECTURE.md),
[LINUX_ABI.md](LINUX_ABI.md). Native programs: [USERLAND.md](USERLAND.md).
Measured shell/ABI workloads: [PERFORMANCE.md](PERFORMANCE.md).
