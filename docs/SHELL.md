# FerrumOS native POSIX shell core (M1)

Status: **merged** (`53ea838c`; heap fix `42767a21`).  Real bash 5.2.21 and
its loadable-builtin `.so` ABI are separately proven through the Linux ABI
(`make test-bash-plugins`, see `docs/PLUGINS.md`), not by this native shell.

`/bin/sh` is `user/programs/sh.rs`, a freestanding native FerrumOS ELF:

* no libc, no `std`, no Linux ABI;
* every syscall enters through `int 0x80` and the native syscall table
  (`Task.abi == 0`);
* it is a real lexer/parser/expander/executor, not a wrapper around bash,
  dash or BusyBox; `exec` replaces the native image in place through
  `SYS_EXEC`.

This is **not** bash/zsh parity, not an interactive login shell and not a
plugin host.  The matrix below is deliberately conservative.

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
`ignoredups`/`ignorespace`).  There is still no line editing/arrow keys,
completion, persistent `HISTFILE`, `PS2` continuation prompt or job control.
`-c` and a script file remain the supported automation paths.

The regression target is:

```sh
make test-shell
```

It boots one QEMU/TCG machine, runs the in-shell parser/expansion selftest,
then runs the same builtin-only scripts through native `/bin/sh` and through
the host `dash` (dynamic PIE, through the in-tree ld.so/libc via a static
launcher) and compares the marked stdout regions and exit statuses.  It also
runs native `/bin/shtool` cases for `SYS_SPAWN_EX`, `SYS_DUP2`, argv/envp,
pipelines, redirections, heredocs, background `&` + `wait`, and `cd`+`PWD`.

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
| Builtins | `:`, `.`, `break`, `continue`, `cd`, `pwd`, `echo`, `printf`, `export`, `unset`, `set`, `shift`, `test`, `[`, `eval`, `exit`, `return`, `read`, `umask`, `type`, `command`, `wait`, `exec`, `history`, `true`, `false` |
| Prompt/history | expanded `PS1` (`\u \h \H \w \W \$ \! \# \n \\`, `\[`/`\]` ignored); in-memory `history` with global numbering and `HISTSIZE`/`HISTCONTROL` |
| External programs | native static ELF via `SYS_SPAWN_EX`; non-native/Linux ELF via `SYS_SPAWN_LINUX` fallback; PATH search, argv/envp, inherited stdio |
| `exec` | in-place native image replacement via `SYS_EXEC` with argv/envp; external native ELF only (status 126/127 on failure; builtins/functions cannot replace the shell) |

### Partial / deliberately approximate

| Area | Limitation |
|------|------------|
| Subshell `( ... )` | executed in the same process with variable/function/cwd/positional/umask save+restore; no PID isolation, no separate address space, `$$` is unchanged. `exit` ends the subshell only. |
| Command substitution | same-process state save/restore; output is captured through a `/tmp` file (needed because the native ABI has no fork/pipe concurrency for builtins). Large outputs are OK; side effects are contained by save/restore, not by a real child. |
| Background `&` | external commands and all-external pipelines only; background builtins/compounds return status 2 with an explicit error. `$!` names the last spawned child; `wait` reaps tracked jobs. |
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
  `HISTFILE`.  `PS1` expansion and in-memory history are implemented.
* **Job control**: no job table with process groups, `fg`, `bg`, `jobs`,
  `suspend`, `disown`, `Ctrl-Z`, `SIGTSTP`/`SIGCONT` delivery or terminal
  foreground group control.  FerrumOS has no controlling terminal/PTY job
  control: `/dev/tty` is `ENXIO`, there is no `tcsetpgrp`/`tcgetpgrp`, no
  foreground process-group field and no `SIGTSTP` delivery to a stopped
  process group.  `sh -i` is therefore a plain line reader.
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
* **`trap` / signals**: no trap table, no `SIGINT`/`SIGTERM` shell handling,
  no `kill` builtin.  Native `SYS_KILL` exists but the shell does not expose
  signals.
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

`make test` also runs `/bin/apitest`, which now exercises `spawn_ex`, `dup2`
and native `open`/write/read on `/tmp`.  `make test-linux`, `make test-threads`,
`make test-fs`, `make test-ffs2`, `make test-usb-storage`,
`make test-net-sockets`, `make test-browser`, `make test-nativejs`,
`make test-dom`, `make test-evdev`, the SMP 1/2/4 BIOS and UEFI 4 boots and
`make verify` remain the regression gates for the preserved subsystems.
