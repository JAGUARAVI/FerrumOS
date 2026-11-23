# Shells on FerrumOS: status and compatibility

**Status:** a native `/bin/sh` exists and is the primary shell for
FerrumOS automation; static `dash`/BusyBox run through the Linux ABI, and
bash/zsh are external compatibility targets rather than part of the native
shell.  This page summarizes the current boundary.  `docs/SHELL.md` remains
the detailed line-editor/job-control document; it predates the builtin
additions listed here and should be read together with `user/programs/sh.rs`
and the executable tests (`make test-shell`, `make test-shell-edit`,
`make test-shelljobs`), which are authoritative.

## 1. Native `/bin/sh`

`user/programs/sh.rs` is a freestanding native FerrumOS ELF using only the
native syscall ABI (`int 0x80`/native table), with its own lexer, parser,
expander and executor.  It is not a wrapper around bash, dash or BusyBox.

### Implemented

| Area | Status |
|---|---|
| Quoting/expansion | single/double quotes, backslash, line continuation, comments, parameter expansion (`${x:-w}`, `${x:=w}`, `${x:+w}`, `${x:?w}`, `${#x}`, prefix/suffix patterns), special parameters, command substitution, arithmetic `$((...))`, IFS splitting, globbing, tilde |
| Control flow | `if/elif/else`, `while/until`, `for`, `case`, `{ }`, `( )` (same-process save/restore), functions, `break`/`continue`, `return` |
| Lists/pipelines | `;`, newline, `&` (external only), `&&`, `||`, `!`, pipelines (concurrent all-external, bounded temp files for mixed stages) |
| Redirection | `<`, `>`, `>>`, `2>`, `2>&1`, `n>&m`, heredocs (`<<`, `<<-`) |
| Builtins | `:`, `.`, `alias`, `unalias`, `break`, `continue`, `cd` (incl. `CDPATH`, `cd -`), `pwd`, `echo`, `printf`, `export`, `readonly`, `local`, `unset`, `set`, `shift`, `test`, `[`, `eval`, `exit`, `return`, `read`, `getopts`, `umask`, `type` (`-a`, `-p`), `command` (`-v`, `-V`), `hash` (`-r`), `pushd`, `popd`, `dirs`, `trap` (EXIT), `wait`, `exec`, `history` (`-c/-w/-a/-r`, `N`), `jobs`, `fg`, `bg`, `kill`, `disown`, `true`, `false` |
| Interactive | PTY line editor (insert/delete, arrows/Home/End, Ctrl-A/E/U/K/W/L/C/D), Up/Down history with draft preservation, persistent `HISTFILE`, `HISTSIZE`/`HISTFILESIZE`/`HISTCONTROL`; bracketed-paste markers with a literal-data scanner and exact `ESC[201~` terminator; job control (`jobs`/`fg`/`bg`/`kill %n`/Ctrl-Z/Ctrl-C), termios save/restore |
| External programs | static native ELF via `SYS_SPAWN_EX`; Linux-ABI ELF via the fallback; PATH search with a bounded `hash` cache; argv/envp and inherited stdio |
| `exec` | in-place native image replacement via `SYS_EXEC`, with argv/envp and fd survival |

`alias` substitution is performed at execution time: the command word is
lexed and expanded again, up to a bounded depth.  An alias that introduces
control operators (`;`, `|`, redirections) is rejected with status 2 instead
of being silently mis-executed; aliases are not parse-time text substitution
like POSIX shells.  `local` uses dynamic function scoping and restores the
saved values on return.  `readonly` is enforced on assignments, `export`,
`read`, `getopts` and `unset`; a violation is fatal in a non-interactive
shell, matching the dash oracle.

`trap` currently supports the `EXIT` action only (including `trap - EXIT`).
Signal traps are not implemented: the native shell installs a fixed
interactive SIGINT policy and ignores SIGQUIT/SIGTSTP/SIGTTIN/SIGTTOU, so a
claimed `trap '...' INT` would be vapourware.  The builtin reports that
honestly and exits 1 for a non-EXIT signal.

`getopts` implements OPTIND/OPTARG, clustered options, required arguments,
leading-`:` silent mode and the explicit-argument form.  `hash` caches
resolved external commands and clears on `PATH`/cwd changes and `hash -r`.
`pushd`/`popd`/`dirs` maintain a logical directory stack; `type -a` lists
aliases, functions, the builtin and every PATH match.

### Deliberately incomplete

* No multiline/PS2 editing: a bracketed paste is single-line, so embedded
  CR/LF are inserted as one space rather than executed as continuation lines.
  The paste scanner still handles embedded ESC bytes and exact end-marker
  splitting correctly.
* No readline/emacs/vi parity, completion, incremental search, Unicode
  display width, or cursor movement across pasted lines.
* No arrays/associative arrays, `[[ ]]`, brace expansion, process
  substitution, `PIPESTATUS`, `pipefail`, `set -o` long options, `times`,
  `ulimit`, or full POSIX `trap`/signal semantics.
* Background builtins/compound commands still need fork and are refused.
* Pipeline status is the last stage; no `pipefail`.
* `test -r/-w/-x` check existence, not permission bits (native `stat` has no
  mode).
* `umask` is shell state; the kernel applies its own credential umask on
  `open(O_CREAT)`.

## 2. Linux-ABI shells

Static/dynamic `dash` and BusyBox `sh` run non-interactive POSIX scripts
through the Linux ABI, including pipelines, external commands, `fork`-like
clone, `execve`, `wait4`, signals, PTYs and job control.  They are useful as
oracles and compatibility evidence; they are not the native shell and are
not installed as `/bin/sh`.  `make test-shell` compares native shell output
against dash for the POSIX subset it claims.

Real bash 5.2.21 with a gcc-built loadable builtin and real zsh 5.9 with a
zmodload module are separate Linux-ABI integration gates
(`make test-bash-plugins`, `make test-zsh-module`, `docs/PLUGINS.md`).
Those prove the Linux module/`dlopen` surface, not a native shell plugin ABI.

## 3. Why a native shell

A shell is the first userland component every other tool assumes.  Keeping it
freestanding means recovery does not depend on the Linux ABI, glibc, ld.so or
a writable root.  The parser/executor is also the place where the native
process/file ABI is exercised directly (`SYS_SPAWN_EX`, `SYS_EXEC`, `SYS_PIPE`,
`SYS_DUP2`, `SYS_WAIT_STATUS`, `SYS_SIGACTION`, PTY ioctls), so a regression in
those syscalls shows up in the shell gate.

## 4. References

- POSIX.1-2024 Shell Command Language.
- `dash`: <http://gondor.apana.org.au/~herbert/dash/>
- BusyBox: <https://busybox.net/>
- Bash: <https://www.gnu.org/software/bash/>
- `docs/SHELL.md` (line editor, history, job control details)
- `docs/PROCESS_ABI.md`, `docs/LINUX_ABI.md`
