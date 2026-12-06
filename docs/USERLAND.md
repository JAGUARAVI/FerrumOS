# Native userland and services

FerrumOS user programs are freestanding Rust: no `std`, no libc, no dynamic
linker, no Linux ABI. Each is a static `ET_EXEC` linked at `0x10000400000`
with two `PT_LOAD` segments, R+X text/rodata and R+W data/BSS.
`user/validate.sh` enforces the entry address, no `INTERP`/`DYNAMIC`/`NEEDED`,
no undefined symbols, at most eight LOAD segments, no writable-executable
page, and a size cap (1 MiB default, 6 MiB browser, 8 MiB `js`).
`user/build.sh` builds every `user/programs/*.rs` and validates it before
`tools/mkinitrd.py` can pack it.

Programs use the native kernel surface (`int 0x80` or the native branch of the
`syscall` entry) with `Task.abi == 0`. A native program cannot use Linux
syscall numbers; a Linux task cannot use the native table.

Evidence: `user/build.sh`, `user/validate.sh`, `user/user.ld`,
`tools/mkinitrd.py`, `kernel/src/syscall.rs`.

## Image placement and startup

`make` packs validated programs into the read-only embedded initrd as
`/bin/<name>` (all `user/programs/*.rs` except the setuid auth pair; `js` and
the Wayland/D-Bus tools are built separately for `/disk/bin`) plus this `/etc`
set. The initrd is a compressed FINITRD2/LZ4 container with at most 192
entries, 63-byte names and a 16 MiB decompressed cap.

| Path | Contents |
|---|---|
| `/bin/<name>` | validated `user/programs/*.rs` binaries, including `login` and `authpty` |
| `/etc/motd`, `/etc/version` | boot text and version string |
| `/etc/passwd`, `/etc/group` | read-only NSS `files` database |
| `/etc/nsswitch.conf`, `/etc/hosts`, `/etc/resolv.conf`, `/etc/hostname` | name service and configured hostname |
| `/etc/os-release`, `/etc/shells` | identification, native shell path |
| `/etc/profile` | PATH/HOME data plus an interactive POSIX `PS1='\u@\h:\w\$ '` when no explicit prompt is exported |
| `/home`, `/home/ferrum` | empty home directories |

`/tmp` is heap-backed and volatile; `/disk` is the persistent FFS2 data
partition. Large or test-injected programs (`/disk/bin/js`, D-Bus binaries,
Wayland/desktop fixtures) live on FerrumFS.  `/disk/bin/su` and
`/disk/bin/passwd` are seeded 04755 root:root there because the initrd has no
mode bits; `/disk/etc` carries the writable auth seed (`shadow` 0600,
`passwd`, `group`, `pam.d/*`, `hostname`).

The kernel shell starts programs with `run PATH ARGS...` (foreground; waits
and prints the exit status) or `spawn PATH ARGS...` (background; prints the
pid); `linux PATH` and `linux-dyn PATH` start Linux-ABI ELFs. Its 192-byte
input line makes it a launcher, not a script interpreter.

Evidence: `tools/mkinitrd.py` (`collect_items`, `DEFAULT_*`, `MAX_ENTRIES`,
`MAX_RAW`); `kernel/src/shell.rs` (`MAX_LINE`, `run`, `spawn`, `linux`);
`kernel/src/initrd.rs`.

## Program inventory

Core utilities:

| Program | Behavior |
|---|---|
| `sh` | native POSIX-style shell; see [SHELL.md](SHELL.md) |
| `cat`, `head`, `tail`, `wc`, `grep`, `ls` | file filters; `ls [-a] [-l] [path...]` lists up to 512 entries from the 4096-entry native readdir window and reports truncation instead of shortening silently; `tail` reads the final 256 KiB of a large file, `grep` is fixed-string only |
| `chmod`, `chown` | native VFS mode/owner changes: octal mode (up to 07777) and numeric `UID[:GID]` (`-1` leaves a field unchanged); the kernel enforces owner/root policy |
| `ln`, `stat` | `ln [-s] [-f] TARGET LINK_NAME` creates hard links or symlinks; `stat PATH...` uses versioned `SYS_STAT_META` (105) and reports type, mode (type bits included), uid/gid, nlink, size, blocks, mtime and ino |
| `id`, `whoami` | uid/gid and names from `/etc/passwd` and `/etc/group` |
| `date`, `uname`, `hostname`, `uptime`, `env`, `files`, `hello` | clock, identity, `SYS_HOSTNAME` nodename, uptime/task count, environment, initrd/argv demos |
| `df`, `free`, `ps` | mounts/free space, physical-memory accounting, task list |
| `larp` | deterministic live system report: `SYS_UNAME`/`SYS_INFO`/`SYS_MOUNTS`/`SYS_SESSION` plus the task table, a cyberpunk presentation and a canonical `--json` form with `fabricated_metrics: 0`; gated by `make test-larp` |
| `status` | one live triage report from native syscalls: identity and uptime, memory and storage pressure, network/DHCP and packet counters, session/privilege, runnable/zombie tasks and busiest tasks, recent credential/session audit events, and derived warnings. `--fetch` is a neofetch-style logo layout, `--short` is one line, `--json` is canonical, `--check` exits 1 on warnings or read failures, `--no-color`/`NO_COLOR` disable ANSI. It is a diagnostic, not a benchmark |
| `htop` | full-screen process/resource view over `SYS_PS`/`SYS_INFO`: memory and `/disk` bars, runnable count, scheduler-tick CPU share, scroll/sort and a real `q` exit. It has no per-core view, RSS/PSS, tree, kill or mouse support because the native ABI does not expose those; CPU% is the observed share of scheduler ticks, not a hardware counter |
| `flex` | animated full-screen FERRUMOS dashboard: neon block wordmark, scanline/glitch animation, load-derived signal waveform and panels for identity, memory, disk, network, tasks, session, audit and health. All labelled values are live native syscall reads; the animation itself is decorative. `q`/Ctrl-C exit, space pauses, `g` triggers a glitch burst. Both TUIs require a real terminal (desktop terminal or PTY); the serial recovery console is not a termios terminal |
| `du [-s] [-a] PATH...` | bounded recursive disk usage in KiB; `-s` prints only each named total, `-a` prints every file/directory, symlinks are not followed |
| `mount`, `umount` | list or mount/unmount `SOURCE TARGET [ro]` through the VFS |
| `ifconfig` | report e1000/network state from `SYS_NETINFO`; it does not configure |
| `ping` | native ICMP/ICMPv6 reachability probe over `SYS_PING` (109): `ping [-c count] [-s size] [-W timeout_ms] [-i interval_ms] [-4|-6] HOST`. HOST is a numeric literal (no lookup) or a name resolved in userland via `/etc/hosts` then one bounded A/AAAA DNS question; an unresolvable name prints `cannot resolve '<host>': NXDOMAIN` (or the specific rcode/timeout) and exits 2 instead of reporting packet loss. Prints `ttl=?` because the stack does not report it, and whole-millisecond RTTs because the kernel clock is 1 kHz. See [NETWORKING.md](NETWORKING.md#native-network-tools) |
| `settings` | native settings CLI/store: `show`, `get`, `set`, `hostname`, `net dhcp|static`, `theme`, `about`, `apply`; see below |
| `sleep` | seconds, applied in 20 ms chunks so signals stay responsive |
| `cp`, `mv`, `rm`, `mkdir`, `rmdir`, `touch` | native file management; see [Basic file tools](#basic-file-tools-and-the-native-editor) |
| `which`, `find` | bounded PATH lookup and directory walk (glob/type/depth) |
| `less` | forward-only terminal pager for files or piped stdin |
| `clipread` | print the bounded native kernel text clipboard (`CLIPREAD-BEGIN`, exact bytes, `CLIPREAD-END`) for diagnostics and the webview round-trip gate |
| `edit` | nano-compatible native TUI editor; see the editor section below |
| `login` | shadow + Argon2id console login; creates a session, a fresh login Principal and an interactive shell with a constructed environment |
| `su [user]` | setuid `/disk/bin/su`; authenticates the target unless a real-root caller, keeps the login Principal, resets the environment |
| `passwd [user]` | setuid `/disk/bin/passwd`; old-password check for non-root, root reset, fresh CSPRNG salt, Argon2id PHC update through `shadow.tmp`+rename |
| `authpty` | test probe: drives login/su/passwd and native+POSIX prompts on a real PTY |
| `dm`, `greeter`, `ferrum-session`, `dm-auth` | `/disk/bin` | graphical display manager: opt-in boot service, unprivileged greeter, short-lived PAM worker, kernel/logind session, native desktop and logout-to-greeter |
| `libpam.so.0` + sixteen modules | `/disk/lib` | native libpam-compatible API and `pam_unix`/`permit`/`deny`/`limits`/`env`/`nologin`/`systemd`/`loginuid`/`securetty`/`motd`/`mail`/`umask`/`faillock`/`pwquality`/`keyinit`/`gnome_keyring` DSOs; see [SECURITY.md](SECURITY.md) |

Evidence: `tests/vfs_tools/run.sh` boots a disposable BIOS image, creates an
FFS2 file, runs `chmod 600` and `chown 1000:1000`, verifies `/bin/stat` reports
`mode=0o100600 uid=1000 gid=1000`, creates a hard link (`nlink=2`) and a symlink,
reads through the symlink and checks duplicate-link/missing-file error paths.
The kernel shell `stat` cross-checks the same inode. `13/13` QEMU cases pass;
the release test is `make test-vfs-tools`.

Services and larger tools:

| Program | Placement | Purpose |
|---|---|---|
| `pkg` | initrd | local `.fpkg` install/list/info/verify/check/remove |
| `svcd`, `svc` | initrd | service supervisor and control CLI |
| `logind`, `loginctl` | initrd | native D-Bus `org.freedesktop.login1` service and CLI; the DM registers its sessions here |
| `pulseaudio` | initrd | native PulseAudio-protocol playback server over AF_UNIX; `/dev/snd/pcmC0D0p` + `controlC0`, v20 in-band memblocks, resampling, volume/mute, drain/latency; `make test-pulse` |
| `audiosession` | initrd | DM-session audio proof: uid-1000 node opens/EBUSY, native PulseAudio server plus real libpulse and libasound tone clients; `make test-audio-session` |
| `browser` | initrd | in-tree native browser; see [BROWSER.md](BROWSER.md) |
| `desktop` | initrd | legacy framebuffer desktop; `gui` starts `/bin/desktop` |
| `ferrum-desktop` | `/disk/bin/ferrum-desktop` | native Wayland toolkit/shell client on the shipped compositor |
| `js` | `/disk/bin/js` | native Boa-based JavaScript runtime, too large for the initrd |
| `tone`, `audiotone`, `audiocontrol` | initrd | HDA playback smoke client, configurable PCM client, mixer control |
| `bench`, `abibench` | initrd | syscall/memory benchmark and matched native-ABI workload timer |

`user/pulse-client/` builds the bounded Linux-ABI `libpulse.so.0` and
`libpulse-simple.so.0` subset used by `make test-pulse`; the test stages them
into the disposable FFS2 image beside the host's real libpulse, the same way
the ALSA lane stages libasound.  They are not part of the default initrd and
are not the full libpulse API.

Test-only probes (`apitest`, `execprobe`, `fsprobe`, `linuxspawn`,
`nativeabi`, `nettest`, `fragtest`, `userprobe`, `editprobe`, PTY/shell/
security probes) ship in the initrd but are not a stable CLI.  `userprobe`
and `editprobe` exist only for `make test-userland`; they spawn the real
tool/editor binaries and act as their PTY terminal emulator.

### Settings store and GUI

`/bin/settings` and the native desktop **Settings** window share
`user/settings_core.rs` (included once in each binary). The store
is `/disk/etc/ferrum/settings.conf` (bounded key=value, atomic
`settings.conf.tmp` + rename, file 0644, directory 0755) with keys
`hostname`, `net.mode=dhcp|static`, `net.ip`, `net.prefix`, `net.gw`,
`net.dns`, `theme`. Defaults are `hostname=ferrum`, `net.mode=dhcp`,
`10.0.2.15/24 gw 10.0.2.2 dns 10.0.2.3`, `theme=ferrum`.

`settings_core` exposes `Settings::{defaults,load/save via load_settings and
save_settings,get,set}`, `parse_settings`, `serialize_settings`, IPv4/prefix
helpers and `SETTINGS_KEYS`. Runtime application is native-ABI only:
`userlib` `netctl_get`, `netctl_dhcp`, `netctl_set` and `hostname_get`,
`hostname_set` (`SYS_NETCTL` 102 / `SYS_HOSTNAME` 103; fixed 40/64/80-byte
structs). `netd` re-applies persisted hostname/net.mode at boot and performs
one bounded DHCP attempt when carrier is up.

The desktop Settings window (`Super+,` or the launcher tile) has System,
Network, Appearance and About panes.  It validates with the shared
`settings_core` helpers, applies the runtime value **before** writing the
store, and reports a partial failure if the runtime succeeds but the store
write fails.  Revert reloads the store and re-applies it.  Appearance switches
the live Nocturne/**Ember** palette and persists `theme=`.  Text fields are
bounded with caret editing and Ctrl+U clear; Tab/Shift+Tab/Enter/Esc and
clicks operate the window.  This is not an authentication boundary: M1 has no
settings daemon, PAM integration, user separation or policy enforcement; the
console and desktop run as root.  A CLI-written unknown theme is displayed
and shown as unmapped rather than silently invented.

Evidence: `user/desktop/settings.rs`, `user/desktop/theme.rs`,
`user/programs/settings.rs`, `tests/desktop/settings_gui_test.py`,
`tests/net/settings_test.py`, `Makefile` (`test-settings`,
`test-settings-gui`).

## Native terminal and IPC surface

The native ABI exposes the same kernel cores as the Linux ABI, without Linux
syscall numbers. Full layouts and numbers are in
[SYSCALL_ABI.md](SYSCALL_ABI.md); the userland-visible surface and bounds are:

| Surface | Native entry points | Bounds |
|---|---|---|
| PTY / termios | `SYS_OPEN` `/dev/ptmx`, `/dev/pts/N`, `/dev/tty`; `SYS_IOCTL` 58 (`TCGETS`, `TCSETS`, `TIOCSCTTY`, `TIOCGPGRP`, `TIOCSPGRP`, `TIOCGWINSZ`, `TIOCSWINSZ`, `TIOCNOTTY`, `TIOCGPTN`, `TIOCSPTLCK`, `FIONREAD`, `TCFLSH`) | 8 PTYs, 4 KiB queues, 1024-byte canonical lines |
| sessions/signals | `SYS_SETSID` 59, `SYS_GETPGRP` 60, `SYS_GETSID` 61, `SYS_SIGACTION` 62, `SYS_SIGRETURN` 63, `SYS_SIGPROCMASK` 64, `SYS_WAIT_STATUS` 65, `SYS_SETPGID` 67 | numbers 1..64 accepted; 160-byte frame; no RT semantics |
| AF_UNIX | `SYS_SOCKET` 33, `SYS_SOCKETPAIR` 68, `SYS_BIND` 69, `SYS_LISTEN` 70, `SYS_ACCEPT` 71, `SYS_SENDMSG` 72, `SYS_RECVMSG` 73; `send`/`recv` 35/36 | 128 endpoints, 1 MiB queue and 64 segments per endpoint, 200 `SCM_RIGHTS` fds per message, 108-byte name |
| memfd / shared mappings | `SYS_MEMFD_CREATE` 74, `SYS_MMAP_FD` 75, `SYS_FTRUNCATE`/`SYS_LSEEK`/`SYS_FSTAT` 47/45/46 | 256 memfds, 16 MiB each, 4096 mapping references |
| readiness | `SYS_POLL` 76, `SYS_POLLSET_REGISTER` 80, `SYS_POLLSET_WAIT` 81, `SYS_POLLSET_FREE` 82 | 1024 fds per poll, 64 fds per pollset, timeouts capped at 60 s |
| vectors/clipboard | `SYS_READV` 78, `SYS_WRITEV` 79, `SYS_CLIPBOARD_SET` 43, `SYS_CLIPBOARD_GET` 44 | 8 iovecs, 4096 clipboard bytes |

Devices: `/dev/ptmx` and PTYs use the PTY core; `/dev/dri/card0` accepts the
bounded DRM ioctl set and dumb-buffer `mmap_fd`; `/dev/input/event0..` returns
24-byte evdev records. `/dev/tty` resolves the session's controlling PTY and
returns `ENXIO` without one. Native AF_UNIX names are a flat kernel namespace,
so binding creates no filesystem inode, mode or unlink.

Limits: native `fork` gives COW process isolation but there is no native
`vfork`; state is shared only through inherited descriptors or a passed
memfd/SCM_RIGHTS descriptor. No `SO_PEERCRED`/`SCM_CREDENTIALS`, netlink, udev,
dmabuf/GBM/EGL, libinput or PTY packet mode. A `MAP_SHARED` memfd mapping keeps its pages alive after
`munmap`/close until the object's last reference drops.

Evidence: `kernel/src/pty.rs` (`MAX_PTYS`, `QUEUE`, `LINE_MAX`),
`kernel/src/unix_socket.rs` (`MAX_ENDPOINTS`, `MAX_QUEUE_BYTES`,
`MAX_SEGMENTS`, `MAX_FDS_PER_MSG`), `kernel/src/memfd.rs`, `kernel/src/pipe.rs`,
`kernel/src/clipboard.rs`, `kernel/src/native_sig.rs`, `kernel/src/syscall.rs`;
`user/userlib.rs`; `make test-nativepty`, `make test-nativeabi`.

## Basic file tools and the native editor

### File management

`cp`, `mv`, `rm`, `mkdir`, `rmdir`, `touch`, `which`, `find` and `less` are
freestanding native programs using `SYS_OPEN`/`SYS_READ`/`SYS_WRITE`,
`SYS_STAT`, `SYS_MKDIR`, `SYS_UNLINK`, `SYS_RMDIR` and `SYS_RENAME`.  Native
paths are limited to 511 bytes (`vfs::PATH_MAX`) by the path syscall, and one
component may use the full 255-byte VFS/FFS2 limit; a longer path or component
is `ENAMETOOLONG`, never truncated.  Exit status is 0
on success, 1 on an operational failure and 2 on a usage error (the editor
uses 2 for file/tty setup errors as well).

| Command | Behavior and bounds |
|---|---|
| `cp [-f] [-r|-R] SOURCE... DEST` | copies regular files; `-r` copies trees to depth 8 and 512 files.  A destination directory appends the source basename.  Source files are opened `O_NOFOLLOW`, a symlink source/destination is refused, and a directory is never copied into itself.  Permissions/ownership/timestamps are not copied (native `Stat` has no mode/inode). |
| `mv [-f] SOURCE... DEST` | rename first; if the native VFS reports a cross-directory (`-95`) or cross-mount (`-18`) rename, regular files use a checked copy+unlink fallback.  Directories are only moved by a real rename.  A non-directory destination is replaced; an existing directory is never silently overwritten. |
| `rm [-f] [-r|-R] PATH...` | `-r` recurses to depth 16.  Symlinks are detected with `readlink` and unlinked, never followed; a link to a directory is not traversed.  `/`, `.`, `..`, `*/.` and `*/..` are refused.  `-f` suppresses missing-path errors only; a directory still needs `-r`. |
| `mkdir [-p] DIR...` | `-p` creates missing parents and accepts an existing directory.  Without `-p`, userland checks that the parent exists because the VFS `mkdir` itself recursively creates parents (the kernel's documented `mkdir -p` behaviour). |
| `rmdir DIR...` | empty directories only; refuses `/`, `.`, `..` and `*/..`. |
| `touch FILE...` | creates missing files and leaves existing contents intact.  There is no native `utime`/`utimensat`, so an existing file's timestamps are **not** updated. |
| `which [-a] COMMAND...` | searches `$PATH` (default `/bin:/disk/bin`); an explicit path is tested directly.  Native mode bits are not visible to userland, so "executable" means a regular file that opens read-only. |
| `find [PATH...] [-name GLOB] [-maxdepth N] [-type f\|d\|l]` | basename glob (`*`, `?` only), default depth 8 (hard cap 16), 4096 visited entries per run, at most 16 starting paths.  No expression language, `-exec`, `-mtime` or symlink following. |
| `less [FILE...]` | line-oriented forward pager: space next page, Enter one more line, `q` quit.  Keys come from stdin when it is a tty, otherwise from `/dev/tty` so a pipe can be paged; with no controlling terminal it streams unpaged.  No backward paging, search or alternate-screen handling. |

### `edit`

`edit [+LINE[,COLUMN]] [FILE]` is a nano-compatible TUI editor implemented
only with the native ABI: no libc, curses, GTK, external editor or terminal
library.  It uses `TCGETS`/`TCSETS`, ANSI/VT100 cursor addressing, an
alternate screen, a coloured title/status/shortcut layout, line numbers,
reverse-video selection and a scrollable help screen.  A missing file opens
as a new buffer; a directory, over-limit file or non-terminal stdin is
reported with status 2 before the screen is taken over.

Terminal state: fd 0 is put into noncanonical mode with `ICANON|ECHO` off,
`ISIG` kept on and `ICRNL` cleared (so Enter is CR and Ctrl-J is LF).  The
exact saved termios is restored on normal exit, save/open errors, Ctrl-C/^\\
and SIGTERM/SIGHUP (the handler restores and exits 128+signal).  Ctrl-Z is
ignored rather than leaving a stopped process owning a raw terminal.

| Key | Action |
|---|---|
| `Ctrl-O` / `M-S` | write current file / write to a new name |
| `Ctrl-X` | exit; modified buffers ask Yes/No/Cancel |
| `Ctrl-R` | insert a file at the cursor |
| `Ctrl-W` / `M-W` | where-is / search next (literal or regex-lite) |
| `Ctrl-\` | replace with per-hit Yes/No/All/Cancel |
| `Ctrl-_` | go to `LINE[,COLUMN]`; `M-\` first line, `M-/` last line |
| `Ctrl-K` | cut line or selection; `M-6` copy line or selection; `M-T` cut to end |
| `Ctrl-U` | paste the 256 KiB cut buffer |
| `Ctrl-^` / `M-A` / `Ctrl-T` / `Insert` | set/clear the mark; Esc also clears it.  `Ctrl-T` and `Insert` exist because the in-tree Ferrum Terminal drops Alt/Meta keys before the PTY. |
| mouse (left button) | click places the caret; press-drag-release selects the spanned bytes, which `Ctrl-K`/`M-6` then cut or copy.  The editor asks for 1000/1002/1006 reporting on entry and disables it on every exit path. |
| `M-U` / `M-E` | undo / redo |
| `Ctrl-J` | justify the current paragraph |
| `M-}` / `M-{` | indent / unindent the current line or selected lines |
| `M-I` / `M-C` | toggle autoindent / case-insensitive search |
| `Ctrl-G` | scrollable help; `Ctrl-L` redraw; `M-P` position report |
| arrows, Home/End, PgUp/PgDn | cursor movement; `Ctrl-A/E/P/N/F/B/V/Y` are the nano aliases |
| `Ctrl-D`, Backspace, Delete, `M-D`, `M-Backspace`, `Ctrl-I` | delete character/word, tab |

Terminal compatibility: when `TERM=dumb`, the editor emits only
single-parameter CSI (cursor motion is built from home/CR and one-step
up/down/right) and uses reverse/bold instead of colour.  This is required by
the in-tree Ferrum Terminal, whose VT parser accepts only single-digit CSI
parameters and no alternate screen; that terminal also reports two more rows
than its rendered cell area, so the dumb-mode layout reserves two rows for
the status/shortcut bars.  Standard terminals get absolute cursor addressing
and colour.  The same terminal drops Alt/Meta keys before the PTY,
hence the `Ctrl-T` and `Insert` mark alternates.

Bounds and honest gaps: one 256 KiB (262144-byte) buffer, 256 KiB
clipboard, 1 MiB undo journal with grouped typing, 32 KiB justify scratch.
Movement and deletion are UTF-8 code-point aware; replacement ranges are
widened to code-point boundaries.  Display columns count code points as one
cell (no `wcwidth`/combining-character table) and long lines scroll
horizontally rather than soft-wrapping.  Search supports literals plus
`. * + ? [ ] ^ $` and backslash escapes, without groups, alternation or
backreferences.  This alpha has one buffer (no tabs/multiple open files), no
`nanorc`, syntax highlighting, file browser, spell checker, external command
execution, soft wrap, position history, backup files or file locking.  Mouse
support is bounded: left-click caret placement, button-drag selection and the
status-line byte report; there is no wheel scroll, right/middle-button
action, double-click word selection or system clipboard (the cut buffer is
editor-local).  Saving
truncates in place and refuses to follow a symlink (`O_NOFOLLOW`) rather than
being an atomic replace.  These are limits, not claims of GNU nano parity.

Evidence: `user/programs/edit.rs`, `user/programs/{cp,mv,rm,mkdir,rmdir,
touch,which,find,less}.rs`; `tests/userland/userland_test.py` drives the real
binaries and `/bin/edit` through PTYs on BIOS and UEFI (`make test-userland`),
including insert/save/quit, unsaved confirmation, unnamed and save-as paths,
mark/selection, undo/redo, regex search, replace, goto, insert-file, indent,
justify, scrolling, help, error paths and exact termios restoration.

## Service supervision: `svcd` and `svc`

`svcd` is a normal ring-3 native program. It reads a small config, spawns
native (`SYS_SPAWN_EX`) or Linux-ABI (`SYS_SPAWN_LINUX`) children without
`fork`, redirects each child's stdio to a per-service log, reaps children,
applies a bounded respawn backoff, and serves a line protocol over AF_UNIX.
`svc` is the scriptable CLI. It is not an init system: `svcd` is started
manually (`spawn /bin/svcd /disk/svcd.conf`) and does not adopt orphans or run
as PID 1.

Config (`/etc/svcd.conf` by default; one explicit path may be given) is read
once at startup and capped at 8192 bytes:

```text
service NAME native|linux once|respawn PATH [ARGS...]
```

`NAME` is 1..24 bytes of `[A-Za-z0-9_.-]` and unique. `PATH` is an absolute
VFS path of 1..120 bytes with no shell, `PATH` lookup, quoting or escape
processing; `argv[0]` is the path. At most 16 arguments of 1..48 bytes, 24
tokens per line and 8 services. A duplicate name, unknown kind/policy,
over-limit field or malformed line rejects the whole config with
`SVCD-CONFIG-ERROR line=N` and status 2.

Each service receives `SVCD_SERVICE=<name>`, `PATH=/bin:/disk/bin`,
`HOME=/root`, stdin from `/dev/null`, and stdout/stderr on
`/tmp/svcd/<name>.log`. Logs are capped at 8192 bytes by truncating an
oversized file; `svc` reports `log_bytes`, `log_truncated` and
`log_truncations`.

Lifecycle: all services start once at supervisor startup. A `once` service
stays `exited`; a `respawn` service restarts after 200 ms, 400 ms, 800 ms ...
capped at 5 s, and the backoff resets after a run of at least 5 s or a manual
`START`/`RESTART`. States are `stopped`, `running`, `restarting`, `exited`,
`failed`. `STOP` sends `SIGTERM`, waits up to 1 s, sends `SIGKILL`, waits up to
1 s, reaps, and cancels a pending restart. `SHUTDOWN` stops everything, reaps,
then verifies through `SYS_PS` that no child remains live or zombie; the final
line is `SVCD-EXIT services=N zombies=0 live=0`.

Control socket names are `/run/svcd.sock`, then `/tmp/svcd.sock` if the first
cannot be bound and no live supervisor answers. One request line per
connection, at most 127 bytes, case-insensitive command, closed after the
reply: `PING`, `LIST`, `STATUS NAME`, `START NAME`, `STOP NAME`,
`RESTART NAME`, `SHUTDOWN`. `START`/`STOP`/`RESTART` acknowledge before the
action completes; scripts must poll `STATUS`. Any native task that can connect
can control the services; there is no peer authentication.

Native stdio constraint: `SYS_SPAWN_EX` installs stdio from the child's
inherited descriptor table, so a `CLOEXEC` source fails with `EBADF`. `svcd`
opens the log and `/dev/null` without `O_CLOEXEC`, spawns, and closes its own
references; a native child therefore also holds its own log descriptor. Linux
services are reaped by scanning `SYS_PS` for a zombie and calling legacy
native `SYS_WAIT`, because `SYS_WAIT_STATUS` matches native children only.

Evidence: `user/programs/svcd.rs` (`MAX_SERVICES`, `NAME_MAX`, `PATH_MAX`,
`LOG_CAP`, `BACKOFF_*`, parser, `serve_client`, shutdown check),
`user/programs/svc.rs`; `tests/svcd/`; `make test-svcd` requires 27 markers
plus lifecycle assertions on BIOS and UEFI.

Not implemented: dependency ordering/targets, readiness, reload,
cgroups/namespaces/seccomp/uid-per-service, socket activation, watchdog,
journald-style logs, package hooks, D-Bus activation, systemd/runit/s6 parity.

## Packages: `pkg` and `.fpkg`

`pkg` installs, upgrades, downgrades, reinstalls, lists, inspects, verifies,
audits and removes packages using native file syscalls and the VFS.  It reads
**local directory repositories** (`index.json` plus v1 `.fpkg` files) and
verifies the package file SHA-256/size from the index before the install
transaction.  There is no network fetch, signature/trust root, compression,
install script or multi-version installation.

```text
pkg repo add NAME DIR [--root DIR]
pkg repo list|remove NAME [--root DIR]
pkg search [TERM] [--root DIR] [--repo DIR]
pkg list [--available] [--root DIR] [--repo DIR]
pkg install FILE|NAME [--root DIR] [--repo DIR] [--from-repo] [--force]
pkg upgrade FILE|NAME [--root DIR] [--repo DIR] [--from-repo] [--force]
pkg reinstall|downgrade FILE [--root DIR] [--force]
pkg info|verify|remove NAME [--root DIR]
pkg check [--root DIR]
```

The default root is `/disk`; `--root` and `--repo` must be clean absolute
paths.  A bare `install`/`upgrade` argument is a repository package name; an
argument containing `/` or ending `.fpkg` is a local file.  Repository state is
`<root>/var/lib/pkg/repos.db`; `--repo DIR` bypasses it.  `install NAME`
resolves the highest candidate satisfying the dependency constraints and
installs dependencies first.  `upgrade NAME` requires a strictly greater
repository version.  The resolver detects dependency cycles, missing
providers, conflicts and `replaces`, but does not backtrack: two incompatible
constraints on one name are an error.  `remove` refuses while an installed
relation needs the package, including a provided virtual name.

`install` of a local file rejects an already-installed name and names the
explicit mode to use.  `upgrade` requires a strictly greater version,
`reinstall` an equal version, `downgrade` a strictly lower one.  `--force`
only permits overwriting an untracked regular file; it never bypasses
ownership or a version check.  `verify` re-reads every file and checks size
and CRC-32C.  `check` audits manifests and `installed.db` against the
filesystem and prints `pkg: check OK packages=N files=N bytes=N`.

Exit statuses: 0 success, 1 usage/invalid name or root, 2 rejected package,
malformed index or SHA-256/size mismatch, 3 dependency/resolver failure,
4 conflict, 5 inconsistent database, lock contention or failed verification,
6 not installed. `--fault POINT[:N]` is a test-only local-file fault injector
used to prove rollback.

`.fpkg` version 1 is little-endian: `FERRPKG1`, format version 1, flags 0,
bounded name/version/description, dependency names, entries
`(path, mode, size, CRC-32C, payload)`, and the exact trailer `ENDP` followed
by end-of-file. Limits: name 1..48, version 1..32, description 0..256 bytes;
16 dependencies, 512 entries, 384 recorded directories; relative path 1..200
bytes with components 1..63 and `[A-Za-z0-9._+/-]`, no `.`/`..`; anything at
or below `var/lib/pkg` is reserved; mode 0..0777 (0 = do not chmod); 256 MiB
per entry, 2 GiB total payload, 2 GiB + 64 MiB package file (the v1 wire
grammar is unchanged).  `FERRPKG2` is the same entry grammar with a new magic
and format version 2: 8192 entries, 1024 directories, 255-byte components,
the same 256 MiB entry bound, 2 GiB total payload and a 2304 MiB package
file.  The parser selects the bound set from the magic; a v1 manifest
without a `format 2` line is still held to the v1 caps, and v2 records the
format explicitly.  The `Pkg` record and manifest buffer live in a bounded
16 MiB demand-zero mapping because two 8192-entry records do not fit on the
2 MiB user stack.  The index (v3) and
sidecar carry relation objects `{name, op, version}` with `op` in
`>= > = < <=`; the v1 payload carries only the unique names.  Index v2
(string-only relations) remains readable.  Unknown index versions are a
named `index error`.

Install/upgrade/reinstall/downgrade/remove use one
`<root>/var/lib/pkg/.txn-<pid>/` directory with staged payloads, byte backups
of replaced and obsolete files, and an old-manifest copy. Payloads are staged
and CRC-checked twice before the tree is touched; a later failure restores
replaced files, removes committed new files, restores removed obsolete files,
removes created directories deepest-first, and restores the old manifest and
installed database.  The ASCII manifest (`FPMANIFEST 1`) is at most 192 KiB and
remains per package for compatibility.  The authoritative database is the
single `var/lib/pkg/installed.db` (`FPDB 1`, a three-digit `packages NNN`
count, then name/version/relations/files records, bounded at 128 packages and
2 MiB), written to a temporary name and renamed.  `pkg check` parses each
manifest once into a flat mmap-backed index and streams every payload with
`O_DIRECT` + `O_NO_SYMLINKS` in 1 MiB chunks, so a whole-tree CRC audit is
linear in installed bytes and performs one atomic path walk per file.
Mutating
commands take `var/lib/pkg/.lock` with `O_CREAT|O_EXCL`; an owner whose PID is
gone, whose recorded uptime is older than ten minutes, or whose lock is
malformed is stale and is replaced.  A free-space precheck compares the mount
table's `free_bytes` with the new payload, old backup bytes, metadata and 10%
headroom before the transaction; a memfs root with no reported quota skips
the estimate.  A `/disk` install brackets the whole staging/commit/rollback
sequence with native `SYS_FS_TXN` (110), so FFS2 keeps the package's COW
metadata in one in-memory dirty overlay and publishes one superblock for the
package instead of one per file operation; reads inside the batch see their
own writes, and a task exit or kill publishes what was written.  There is no
general `fsync` or automatic crash replay; FFS2's COW commit is the durability
story and `check` reports inconsistencies.

Version ordering is a total order over digit and non-digit runs: numeric runs
compare numerically, non-numeric runs bytewise, a numeric run sorts above a
non-numeric run at the same position, and a shorter version sorts first
(`1.0 < 1.0.0`).

Honest limits: the repository is a local directory, not HTTPS; the index and
package are unsigned; the resolver has no backtracking; installed.db is
bounded at 128 packages / 2 MiB and the manifest fallback uses the 256-entry
readdir window; the free-space check is an estimate; `pkg check`/`verify` use
the native atomic `O_NO_SYMLINKS` path walk, while install/remove still use
the userland parent-prefix readlink check because they also create and unlink
paths; modes
persist on FFS2 but not FAT32; no package signature, multi-user isolation or
apt/rpm/dpkg parity.

Evidence: `user/programs/pkg.rs` and `user/programs/pkg_impl/repo.rs`
(bounds, index parser, resolver, database, lock, version comparison,
transactions); `tests/pkg/fpkg.py`, `tests/pkg/pkg_test.py`,
`tests/pkg/pkg_repo_test.py`; `make test-pkg` runs FFS2 BIOS and UEFI
matrices; `make test-pkg-repo` builds a local repository and drives the guest
client on BIOS/ATA/TCG, including SHA-256 refusal, conflict/cycle/missing
constraint, dependency-removal and lock-contention negatives.

## Native D-Bus

FerrumOS has a from-scratch native D-Bus message bus in `user/dbus/`, using
AF_UNIX, `sendmsg`/`recvmsg`, `SCM_RIGHTS` and `poll` through the native ABI.
The wire protocol is D-Bus 1 little-endian and the broker is interoperable
with the real `libdbus-1.so.3` client through the Linux ABI; the client and
shared libraries are staged only in the disposable gate image, never committed.
The broker is not a security boundary and is not built by the default `make`;
`make test-dbus` / `make test-dbus-full` build and inject it.

| Program | Role | Placement |
|---|---|---|
| `dbusd`, `dbus`, `dbus-demo`, `dbus-selftest` | broker, CLI, demo service, protocol selftest | `build/diskbin`, injected by the test |
| `dbus-test-service` | activatable UNIX_FD/signal test fixture | test image only |
| `logind` | `org.freedesktop.login1` service | initrd |
| `loginctl` | minimal login CLI | initrd |
| `notifyd`, `notify-send` | `org.freedesktop.Notifications` service and client | initrd |
| `netstatus` | `org.ferrum.Network1` read-only network status service | initrd |
| `settingsd` | `org.ferrum.Settings1` settings-store service | initrd |
| `netmanagerd`, `upowerd`, `accountsd`, `polkitd`, `portald`, `colord` | NetworkManager, UPower, AccountsService, PolicyKit1, desktop portal (Settings/NetworkMonitor) and ColorManager | initrd |
| `polkit-agent`, `polkit-verify` | console PolicyKit agent and its out-of-process Argon2id verifier | initrd |
| `org.freedesktop.{login1,Notifications}.service`, `org.ferrum.{Network1,Settings1}.service`, `network-manager`, `upower`, `accounts`, `policykit1`, `portal-desktop`, `colord` | activation metadata | `/usr/share/dbus-1/services` in initrd |
| `system.conf` | bounded system-bus allow/deny policy | `/usr/share/dbus-1/system.conf` in initrd |

Transport: AF_UNIX `SOCK_STREAM`, non-blocking accepted sockets, backlog 16,
one poll loop, 16 clients by default (`--max-clients 1..64`). `dbusd
--system` creates `/run/dbus` and listens on `/run/dbus/system_bus_socket`;
`dbusd --session` creates `/run/user/<uid>` and listens on
`/run/user/<uid>/bus`; `--address` overrides either. Both modes run the same
broker and differ in default policy, service directories and
`DBUS_STARTER_BUS_TYPE`/address environment. Auth is
`AUTH EXTERNAL <hex-ascii-uid>` (the D-Bus encoding: uid 0 is `30`), `DATA`
for a missing initial response, `OK <guid>`, optional `NEGOTIATE_UNIX_FD` and
`BEGIN`; the claimed uid is checked against the kernel's `SYS_PEERCRED`
identity, so the native AF_UNIX peer credentials are real. `AUTH ANONYMOUS`
is rejected. The machine GUID is fixed unless `--machine-id` is supplied.

Wire: little-endian protocol 1, 256 KiB message cap, 8 KiB header fields,
255-byte signature, 32 nesting levels, 16 `UNIX_FD`s per message, 65,536 array
elements. Supported body types are `y b n q i u x t d s o g h`, arrays,
structs, dict entries and variants; `f` (float) and reserved types are not
implemented. Malformed input closes that client only.

Bus semantics: `Hello` (`:1.N`), `RequestName` with
`ALLOW_REPLACEMENT`/`REPLACE_EXISTING`/`DO_NOT_QUEUE`, `ReleaseName`,
`ListNames`, `ListActivatableNames`, owner queries, `AddMatch`/`RemoveMatch`
for `type`/`interface`/`member`/`path`/`path_namespace`/`sender`/`arg0`
filters (16 rules per client; `eavesdrop` is accepted and has no separate
policy), `GetId`, `GetConnectionUnixUser`/`UnixProcessID`/`Credentials`,
`Peer.Ping`, `Introspect`, `org.freedesktop.DBus.Properties`
(`Features` reports `UnixFileDescriptorPassing`; `Interfaces` is honestly
empty), `StartServiceByName`, `UpdateActivationEnvironment`,
`NameAcquired`/`NameLost`/`NameOwnerChanged`, plus the Ferrum-specific
`org.ferrum.DBus1.Stats` and `Shutdown`.

Bus policy is the dbus-daemon `.busconfig` subset in `user/dbus/policy.rs`:
ordered `<policy user=...|group=...|context=default>` blocks with
`<allow>`/`<deny own/send_*/receive_*>` rules and last-match-wins. Group
membership is read from the peer's live `/proc/<pid>/status` `Groups:` line
(primary GID plus `/etc/group` fallback). Unsupported: `<include>`,
`<includedir>`, `<limit>`, `at_console`, `eavesdrop` policies,
`send_requested_reply`/`receive_requested_reply` and SELinux/AppArmor
mediation. A system bus with no config uses a built-in root-allow policy; a
session bus defaults to allow. The policy is an M1 local-bus control, not a
security boundary or a PolicyKit replacement, and there is no per-message
eavesdropping/monitoring policy.

Activation reads `[D-BUS Service]` `Name=`/`Exec=` from the system
`/usr/share/dbus-1/services` plus `/disk/etc/dbus-1/system-services`, or the
session `/usr/share/dbus-1/services` plus `/disk/etc/dbus-1/services`
(`--service-dir` adds more). It spawns the program with
`DBUS_STARTER_ADDRESS`/`DBUS_STARTER_BUS_TYPE` (and
`DBUS_SYSTEM_BUS_ADDRESS`/`DBUS_SESSION_BUS_ADDRESS`), queues the first call
and delivers it when the service owns its name. Exec failure returns
`Spawn.ExecFailed`; a child that exits before owning its name fails pending
calls with `Spawn.ChildExited`; a timeout kills the child and returns
`TimedOut`. Exit releases the name, and a later call starts a fresh process.
`Exec=` is not a shell. There is no systemd unit integration, kdbus, monitor
interface or per-recipient FD duplication.

`logind` owns `/org/freedesktop/login1` (Manager), `seat0` (Seat),
`session/<id>` (Session) and `user/_<uid>` (User), with Peer,
Introspectable and Properties on each. Bounds: 8 sessions, 8 inhibitors,
64-byte names, 128-byte text. `CreateSession` requires a live native pid and a
uid-0 caller because native `ps` does not expose a process uid and a session
leader is later signallable. `x11`/`wayland`/`web` are stored strings, not
proof a display server exists. `seat0` reports `CanGraphical=false`,
`CanTTY=false` and no VT. `Kill`/`Terminate` act on session leaders only
(`whom="all"` is `NotSupported`); there is no process-tree tracking.
`Inhibit` creates a real pipe; a UNIX_FD-negotiated caller receives the write
end and logind releases the inhibitor on `POLLHUP`. `Suspend`/`CanSuspend`
are honest refusals; `PowerOff`/`Reboot` return `NotSupported` unless started
with `--allow-power`, in which case uid 0 and no block inhibitor lead to
`PrepareForShutdown(true)` and the real native shutdown path.

`notifyd` implements `Notify`, `CloseNotification`, `GetCapabilities`,
`GetServerInformation`, `NotificationClosed` (reasons 1 expired, 3 closed)
and `ActionInvoked`, with bounded storage (32) and real expiry. It exports
`org.freedesktop.DBus.Properties` (`ServerInformation`, `Capabilities`),
`org.freedesktop.DBus.ObjectManager.GetManagedObjects` and Introspectable on
`/org/freedesktop/Notifications`. There is no graphical toast surface yet;
`org.ferrum.Notifications1.InvokeAction` is the explicit control path a
desktop UI would call when the user activates an action, and `notify-send`
is the native client. No sound, markup, image, persistence-after-reboot or
desktop-panel integration is claimed.

`netstatus` exports `org.ferrum.Network1` on `/org/ferrum/Network1`:
`GetStatus`/`Refresh` return `a{sv}` and read-only `Present`, `Link`,
`Source`, `Address`, `Prefix`, `Gateway`, `Dns`, `DhcpServer`,
`LeaseRemaining`, `DhcpAttempts`, `DhcpFailures` and `Hostname` properties.
Each read samples `SYS_NETCTL` GET and `SYS_HOSTNAME`; a 2 s poll emits a real
`PropertiesChanged` when the snapshot changes. It does not configure an
interface, run DHCP/VLANs or read `/proc/net`.

`settingsd` exports `org.ferrum.Settings1` on `/org/ferrum/Settings1` with
`Get`/`GetAll`/`Set` and read-write properties `Hostname`, `NetworkMode`,
`NetworkAddress`, `NetworkPrefix`, `NetworkGateway`, `NetworkDns`, `Theme`
and `DesktopTiling`. Reads re-open the shared `settings.conf`; writes use the
same validators and atomic tmp+rename as `/bin/settings`, then emit `Changed`
and `PropertiesChanged`; a poll catches writes made by the CLI/GUI. It does
not apply network settings live, own hostname policy or provide per-user
stores.

`netmanagerd` owns `org.freedesktop.NetworkManager` on the system bus and
builds its object tree from `SYS_NETCTL`/`SYS_NETINFO`/`SYS_HOSTNAME`: one
wired `eth0` Device, Manager State/Connectivity, Settings.Connection
GetSettings, IP4Config/DHCP4Config values and a stable ActiveConnection.
`ActivateConnection` performs a real bounded DHCP renew (or re-applies the
live static address); `AddAndActivateConnection` accepts a bounded manual
IPv4 profile.  There is no persistent system-connections store, so profile
add/update/delete and `DeactivateConnection` return real errors, not success.
`upowerd` reports an empty device list because `kernel/src/acpi.rs` does not
enumerate ACPI power supplies; the mandatory DisplayDevice has
`IsPresent=false` and zero values.  `accountsd` reads `/disk/etc/passwd`
first, writes preference state to
`/disk/etc/accountsservice/users/<uid>.conf`, rewrites the FFS2 passwd
GECOS/shell fields and locks/unlocks the real shadow `!` marker; password,
account-type and rename operations are refused.  `polkitd` implements the
bounded `org.freedesktop.PolicyKit1` authority with the upstream implicit
values for the login1/NetworkManager/accounts/colord actions, verifies
unix-process subjects against the live caller/`/proc`, and delegates
interactive checks to a uid-0 agent over the real
BeginAuthentication/AuthenticationAgentResponse protocol.  `portald` serves
`org.freedesktop.portal.Settings` and `.NetworkMonitor` on the session bus
from the shared settings store and live netctl state; Screenshot, FileChooser,
ScreenCast, Notification and OpenURI are deliberately absent rather than fake.
`colord` reports zero colour devices/profiles.  `polkit-agent`/`polkit-verify` are the intended
console-agent and out-of-process Argon2 path, but the password round-trip is
an explicit non-claim and is not part of `test-dbus-desktop`: the helper does
not complete in the current TCG run, and the 31 MiB work mapping competes with
the 32 MiB native mmap arena in a process that also owns a D-Bus heap.  That
gate covers the authority, root/challenge decisions and the real client
surface, and does not claim a GUI agent.

`loginctl` provides session/user/seat/inhibitor listing, `create-session`,
`get-session`, `show-*`, `session-status`, lock/unlock, `activate`,
`terminate-session`, `kill-session`, `can-*`, `poweroff`/`reboot`/`suspend`,
`inhibit` and `exit`.

Evidence: `user/dbus/*.rs`,
`user/programs/{logind,loginctl,notifyd,notify-send,netstatus,settingsd}.rs`,
`system/dbus-1/services/*.service`, `system/dbus-1/system.conf`,
`user/dbus/build.sh`, `tests/dbus/libdbus_probe.c`,
`tests/dbus/gdbus_probe.c`, `tests/dbus/dbus_full_test.py`,
`tests/dbus/dbus_services_test.py`; `make test-dbus` runs the native broker,
demo, CLI and selftest on BIOS (UEFI when the image/ESP exists), including a
supervised `logind` start/stop under `svcd`. `make test-dbus-full` runs the
real libdbus-1.so.3 client (EXTERNAL auth, Hello, name ownership, signal
delivery) for the core two-process proof, the same libdbus built statically
for the bounded activation/Properties/ObjectManager/notification helper
calls, and native clients on BIOS. The static link uses only two unreachable
libsystemd socket-activation stubs (`tests/dbus/libdbus_stubs.c`); the dynamic
`.so` path is the compatibility claim. `make test-dbus-desktop` runs the NetworkManager/UPower/Accounts/PolicyKit/
ColorManager/portal surface on BIOS and UEFI with GDBus and static libdbus
clients; `make test-dbus-services` boots BIOS
with a NIC, runs independent system/session brokers, a `.busconfig` policy
with user/group own/send/receive denials, a real GLib/GDBus C client,
bidirectional UNIX_FD passing, failed-Exec/ChildExited activation errors,
login1 listing/lock over GDBus, and the Network1/Settings1 bridges; it checks
both broker exits are 0 and services exit when the bus closes.

## Development tooling: OpenMail

OpenMail is the project's external email service and is **not** part of the
OS userland. No guest program sends or receives mail, and no build, initrd,
image or test depends on it. The only in-tree component is the host-side
webhook receiver `tools/openmail_webhook.py`: it binds `127.0.0.1:8787` (port
and path overridable), verifies `X-Signature` as HMAC-SHA256 over
`X-Timestamp + "." + raw_body`, rejects timestamps outside 300 s,
deduplicates `X-Event-Id`, caps the body at 1 MiB, appends accepted JSON to
`events.jsonl`, and never logs the secret or signature. It reads
`OPENMAIL_WEBHOOK_SECRET` from the environment; account keys and webhook
secrets live outside the repository. The account address, inbox id and tunnel
URL are deployment data, not OS features; treat inbound mail as untrusted
input, not a command channel.

Evidence: `tools/openmail_webhook.py` (secret handling, HMAC, replay window,
dedup, body cap); the tree contains no guest OpenMail client.

## What runs only through the Linux ABI

| Program / surface | How it runs | Native equivalent |
|---|---|---|
| real `dash`, BusyBox `sh` | Linux ABI, glibc or static | `/bin/sh` |
| GNU bash + loadable builtins | Linux ABI, glibc `dlopen` | none |
| zsh 5.9 + `zmodload` modules | Linux ABI, glibc `dlopen` | none |
| Firefox/Zen (partial), GTK3/GTK4, Blitz | Linux ABI | native browser/desktop are separate |
| dynamic glibc programs, `ld.so` | Linux ABI | native programs are static |
| Linux `fork`/`clone`/threads, epoll, io_uring, namespaces, seccomp | Linux ABI | native has no fork or threads |
| optional OpenTUI flex (`tests/tui/opentui-flex`) | Linux ABI, static musl Rust + upstream Zig native archive | `/bin/flex` (native, default) |

The OpenTUI experiment is deliberately separate and is not in the image.
Upstream OpenTUI's TypeScript/React/Solid path needs Bun 1.3.14+ or Node.js
26.4+ with FFI; FerrumOS has neither runtime.  The Rust binding needs no
JavaScript runtime, but it links OpenTUI's Zig-built Linux archive and uses
Linux termios/poll, so it runs only as a Linux task.  `make test-flex-opentui`
builds the crate in `tests/tui/opentui-flex` when `OPENTUI_LIB_DIR` names an
extracted `opentui-native-v0.9.12-linux-x64-musl` archive (or
`OPENTUI_FLEX_BIN` names a prebuilt static binary) and drives it through the
native `otuiprobe` PTY parent on BIOS.  `OPENTUI_TEST_MODES=bios,uefi` adds the
UEFI boot.  The shipping `/bin/flex` remains the native-ABI implementation:
OpenTUI is larger, adds a Linux ABI dependency and has no native renderer, so
it is not the default.

These are compatibility surfaces, not the native userland. Native programs
never link `ld.so`, libc or a Linux `.so`, and `make test-nativeabi` drives
the native IPC/device path through native entries only. The
`linux`/`linux-spawn`/`linux-dyn` commands and the `/bin/sh` spawn fallback are
the only ways a native program starts a Linux task.

The native tool set is deliberately small but now includes a real editor and
basic file tools: there is no archive, mail, package-repository or userland
network-configuration tool.  The native ABI does provide `fork`, threads and
futex; `user/programs/forkprobe.rs` and `threadprobe.rs` are the native probes
(`make test-nativefork`), not general-purpose userland services.

Evidence: `AGENTS.md` boundary rules; `kernel/src/linux.rs`;
`user/programs/sh.rs` (`spawn_linux_child`); `user/build.sh`;
`tests/nativeabi/nativeabi_test.py`; [COMPAT.md](COMPAT.md).

## Related documents

Shell and job control: [SHELL.md](SHELL.md). Syscalls and structures:
[SYSCALL_ABI.md](SYSCALL_ABI.md). VFS/storage: [FILESYSTEM.md](FILESYSTEM.md).
Desktop: [DESKTOP.md](DESKTOP.md). Browser/JS: [BROWSER.md](BROWSER.md).
Linux compatibility: [LINUX_ABI.md](LINUX_ABI.md), [COMPAT.md](COMPAT.md).
