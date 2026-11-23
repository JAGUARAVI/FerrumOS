# FerrumOS service supervisor (`svcd`) and `svc`

Status: **native-ABI M1, implemented and tested on BIOS and UEFI** by
`make test-svcd`.  This is a bounded service-supervision layer for the native
desktop/D-Bus stack, not an init system and not systemd/runit/s6 parity.

`svcd` is a normal ring-3 native program.  It reads a small service config,
spawns native (`SYS_SPAWN_EX`) or Linux-ABI (`SYS_SPAWN_LINUX`) children
without `fork`, redirects each child's stdio to its own log, reaps children,
applies a bounded respawn backoff, and serves a line protocol over an AF_UNIX
socket.  `svc` is the scriptable native CLI.

There is no PID 1 init, no dependency graph, no cgroup/namespace/seccomp
sandbox, no socket activation, no privilege separation and no service
repository.  The exact gaps are listed at the end.

## Programs and build

| path | purpose |
|------|---------|
| `user/programs/svcd.rs` | supervisor daemon and control server |
| `user/programs/svc.rs` | `LIST`/`STATUS`/`START`/`STOP`/`RESTART`/`SHUTDOWN`/`PING` CLI |
| `tests/svcd/dummy.rs` | test fixture: a real native service (`tick`, `hold`, `spam`) |
| `tests/svcd/svcd_test.py` | BIOS + UEFI harness and lifecycle assertions |
| `tools/test_qemu.py` | `--serial-log` records the complete serial trace |

Both programs are built by the normal `make` userland pass and embedded in
the initrd as `/bin/svcd` and `/bin/svc`.

## Config grammar

Default path: `/etc/svcd.conf`.  `svcd [CONFIG]` accepts one explicit path
(used by the test as `/disk/svcd.conf`).  The file is read once at startup; it
is capped at 8192 bytes and there is no reload command.

```
# comment (only whole-line '#' is special)
service NAME native|linux once|respawn PATH [ARGS...]
```

* `NAME`: 1-24 bytes of `[A-Za-z0-9_.-]`; unique.
* Kind: exactly `native` or `linux`.
* Policy: exactly `once` or `respawn`.
* `PATH`: absolute VFS path, 1-120 bytes.  There is no shell, no `$PATH`
  lookup, no quoting and no escape processing.  `ARGV[0]` is `PATH`.
* `ARGS`: at most 16 tokens, 1-48 bytes each.
* At most **8 services**; at most 24 whitespace-separated tokens per line.
* Any duplicate name, unknown kind/policy, over-limit field or malformed line
  rejects the whole config with `SVCD-CONFIG-ERROR line=N` and exit status 2.
  There is no partial start from a bad config.

Example:

```
service alpha  native respawn /disk/bin/alpha --verbose
service once   native once    /disk/bin/once
service helper linux  once    /disk/bin/linux-helper
```

Every service is enabled; there is no `enabled` flag or target/dependency
ordering.  A missing default config is fatal (`SVCD-CONFIG-ERROR`), it does
not silently start with zero services.

## Spawn and stdio

The supervisor does **not** fork.  For a native service it calls
`SYS_SPAWN_EX`; for a Linux-ABI service it calls `SYS_SPAWN_LINUX`.  Both get:

* `ARGV`: the configured path plus configured args;
* `ENV`: `SVCD_SERVICE=<name>`, `PATH=/bin:/disk/bin`, `HOME=/root`;
* stdin: `/dev/null`;
* stdout and stderr: the service's own log file.

`svcd` owns log redirection; the service never inherits the control socket
(it is `SOCK_CLOEXEC`) or another service's log.

### Native stdio ABI constraint

`SYS_SPAWN_EX` first copies the supervisor's non-`CLOEXEC` descriptors into
the child, then `dup2`s the requested stdio source **from the child table**.
A `CLOEXEC` stdio source therefore fails with `EBADF`.  `svcd` works around
this by opening the service log and `/dev/null` without `O_CLOEXEC`, spawning,
and closing its own references immediately.  Consequence: a native child
also holds its own log descriptor (and `/dev/null`) in addition to fd 1/2.  This is a real
native ABI limitation, not a supervisor feature; the workaround is tested.

## Logs

Logs live at `/tmp/svcd/NAME.log`.  `/tmp` is volatile and heap-backed; logs
do not survive reboot.  Each service log is capped at **8192 bytes**:

* the child opens/writes stdout/stderr with `O_APPEND`;
* `svcd` checks the file size every loop and, when it exceeds the cap, opens
  the file `O_TRUNC` and closes it;
* because the child's descriptor is append-only, its next write starts at
  offset zero, so the file stays bounded;
* supervisor events (`[svcd] start ...`, `[svcd] exit ...`,
  `[svcd] spawn-failed ...`) go through short-lived `O_APPEND` descriptors;
  after a truncating exit event the bounded file may contain only that event.

Truncation is reported as `log_truncated=1` and `log_truncations=N` in
`STATUS`.  `log_bytes` is the current on-disk size.  This is a bounded
window, not a complete journal: old bytes are discarded.

## Lifecycle and restart semantics

States: `stopped`, `running`, `restarting`, `exited`, `failed`.

* On startup all configured services are spawned once (`starts=1`).
* A `once` service that exits stays `exited`; `exits` increments, `restarts`
  stays zero and it is never respawned automatically.
* A `respawn` service that exits enters `restarting` and is spawned again
  after a delay of 200 ms, 400 ms, 800 ms, ... capped at 5 s.  The backoff
  level resets after a run of at least 5 seconds, or on a manual
  `START`/`RESTART`.  `restarts` counts automatic respawns, `starts` counts
  all successful spawns, `exits` counts observed exits, `failures` counts
  spawn failures.  Spawn failures follow the same respawn policy.
* Exit status is recorded as `last_exit` (`128+signal` for a fatal native
  signal) and `last_signal`; a service that has never exited reports
  `last_exit=none`.
* `STOP` sends `SIGTERM`, waits up to 1 s, then `SIGKILL`, waits up to 1 s,
  reaps the child and cancels any pending respawn.  A stopped service stays
  `stopped`.
* `START` on a stopped/exited/restarting service spawns it now.  `START` on a
  running service replies `OK already running`.
* `RESTART` stops (if needed) and spawns again; operator restarts increment
  `starts`, not `restarts`.
* `SHUTDOWN` stops every running service and pending restart, reaps all
  children, verifies that no child of the supervisor is still live or a
  zombie, then replies and exits.  The final serial line is
  `SVCD-EXIT services=N zombies=0 live=0`.  A non-clean result returns exit
  status 1.
* `SIGTERM`/`SIGINT` delivered to `svcd` trigger the same clean shutdown.
  `SIGCHLD` is handled but lifecycle polling uses `SYS_WAIT_STATUS(WNOHANG)`
  (native) rather than relying on signal delivery.

Child collection uses real kernel state.  Native children are reaped with
`SYS_WAIT_STATUS(pid, WNOHANG)`.  A native task cannot call Linux `wait4`, and
native `SYS_WAIT_STATUS` deliberately matches only native children, so a
Linux-ABI service is detected by scanning the task table (`SYS_PS`) for its
zombie state and then reaped with the legacy native `SYS_WAIT`.  This is
tested for the static Linux fixture, but it is not equivalent to a proper
cross-ABI nonblocking wait.

## Control protocol

Socket names, in order:

1. `/run/svcd.sock`
2. `/tmp/svcd.sock` only if `/run/svcd.sock` cannot be bound **and** no live
   supervisor answers there.

On this kernel AF_UNIX pathname binding is a flat endpoint namespace; no
filesystem socket inode, mode, owner or unlink is created.  There is no
`SO_PEERCRED`/`SCM_CREDENTIALS` authentication in the native ABI.  Any native
task that can connect can control the configured services.  Treat this as a
single-user/root desktop control channel, not a security boundary.

One request line per connection, UTF-8/ASCII, at most 127 bytes before the
newline.  The server closes the connection after the response.  Commands are
case-insensitive; service names are exact and must be configured names.

| request | success response |
|---------|------------------|
| `PING` | `PONG\n` |
| `LIST` | `OK <n>\n<name> <state> pid=<pid> policy=<p> restarts=<n>\n...END\n` |
| `STATUS NAME` | `OK\nname=... state=... pid=... policy=... restarts=... starts=... exits=... failures=... last_exit=... last_signal=... log=/tmp/svcd/NAME.log log_bytes=... log_truncated=0|1 log_truncations=...\nEND\n` |
| `START NAME` | `OK start requested\n` (spawn happens after the socket closes; observe `STATUS`) |
| `STOP NAME` | `OK stop requested\n` (SIGTERM/KILL/reap runs after the response; observe `STATUS`) |
| `RESTART NAME` | `OK restart requested\n` |
| `SHUTDOWN` | `OK shutdown stops=<n> unreaped=<n>\n` after cleanup |

Errors are one line beginning `ERR`: `ERR unknown service`,
`ERR unknown command`, `ERR usage: ...`, `ERR request too long`,
`ERR request timeout`, `ERR invalid request`, `ERR response overflow`.
Unknown names and path-like strings never execute anything; the only
executable paths are the configured ones.  A direct `START ../../etc/passwd`
is rejected by the CLI's name validation and, even if a raw client sent it,
the server would answer `ERR unknown service`.

`STOP`/`START`/`RESTART` acknowledge before the action completes because the
accepted request socket must be closed before any spawn (it is not
`CLOEXEC`).  Scripts must poll `STATUS`; the acknowledgement is not a
completion barrier.  `SHUTDOWN` is synchronous and its response is only sent
after reaping.

## `svc` CLI

```
svc [-s SOCKET] LIST
svc [-s SOCKET] STATUS NAME
svc [-s SOCKET] START NAME
svc [-s SOCKET] STOP NAME
svc [-s SOCKET] RESTART NAME
svc [-s SOCKET] SHUTDOWN
svc [-s SOCKET] PING
```

`-s` overrides the socket name; `SVCD_SOCKET` in the environment is also
consulted before the default list.  `LIST` prints only its data rows (the
`OK`/`END` envelope is removed); `STATUS` prints the single key=value line;
other commands print their response line.  Exit status: 0 success, 1 server
`ERR`, 2 usage/connection failure.  Example:

```
ferrum:/# spawn /bin/svcd /disk/svcd.conf
spawn: pid 2
ferrum:/# run /bin/svc list
alpha running pid=3 policy=respawn restarts=0
once exited pid=0 policy=once restarts=0
ferrum:/# run /bin/svc stop alpha
OK stop requested
```

## Test and evidence

```
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
make test-svcd
```

The harness builds a disposable BIOS and UEFI image, injects `/svcdummy`
(`tests/svcd/dummy.rs`), `/svcd.conf`, an intentionally over-limit
`/bad.conf` and the existing static Linux fixture `/linux-hello` into the
FerrumFS2 data partition, boots, and drives the real CLI.  It checks config
rejection, auto-start, `LIST`/`STATUS`, an intentional `once` exit,
automatic respawn + backoff counters, STOP with no later respawn,
START/RESTART, log contents, log truncation and size, Linux-ABI service
execution, unknown-name refusal, a path-traversal attempt, clean `SHUTDOWN`,
and a post-shutdown `ps` with no supervisor child or zombie.

Observed PASS lines (this tree):

```
PASS bios: PASS (27 markers, lifecycle assertions, svcd-bios.log, svcd-bios-serial.log)
PASS uefi: PASS (27 markers, lifecycle assertions, svcd-uefi.log, svcd-uefi-serial.log)
SVCD: PASS (BIOS + UEFI, 27 markers and lifecycle assertions each)
```

Evidence files:

* `build/svcd-bios.log` / `build/svcd-uefi.log` — per-command transcript;
* `build/svcd-bios-serial.log` / `build/svcd-uefi-serial.log` — complete raw
  serial trace, including background supervisor markers (`--serial-log`);
* `build/svcd-bios.img` / `build/svcd-uefi.img` — disposable fixture images;
* `build/svcd-dummy.elf`, `build/svcd.conf` — built/injected fixture inputs.

Representative serial markers:

```
SVCD-CONFIG path=/disk/svcd.conf services=5
SVCD-READY socket=/run/svcd.sock pid=2 services=5
SVCD-START name=alpha pid=3 auto=0 starts=1
SVCD-START name=alpha pid=4 auto=1 starts=3
SVCD-SERVICE-EXIT name=once code=0 sig=0 state=exited
SVCD-SERVICE-EXIT name=hold code=143 sig=15 state=stopped
SVCD-SHUTDOWN stops=1 unreaped=0
SVCD-EXIT services=5 zombies=0 live=0
OK shutdown stops=1 unreaped=0
```

Regression gates that must also pass when touching this area:
`make test-svcd`, `make test-dbus`, `make test`, `make test-shelljobs`,
`make test-nativepty`, `make test-linux`, `make verify`.

### Supervised `logind` smoke phase

`make test-dbus` additionally starts the native `org.freedesktop.login1` M1
service (`/bin/logind`, see `docs/DBUS.md`) under `svcd` with a one-service
config (`service logind native respawn /bin/logind --address
/test/system_bus_socket`), verifies `LOGIND-READY` in
`/tmp/svcd/logind.log`, `svc status logind` reporting `state=running`, and a
clean `svc shutdown` (`LOGIND-SIGNAL stop`, `LOGIND-EXIT code=0`,
`SVCD-EXIT services=1 zombies=0 live=0`).  `logind` handles SIGTERM/SIGINT
through its normal exit path, so the supervisor stop is a graceful daemon
shutdown rather than a killed bus connection.  This proves `logind` is an
ordinary supervised native service; the supervisor has no session, seat or
activation awareness of it.

## Explicit gaps

This is not an init system and must not be described as one.

* **Not PID 1/init.**  There is no orphan adoption, no boot-to-user
  handoff, no system target, no getty/login, no shutdown/reboot policy and no
  supervision of unrelated processes.  `svcd` is started manually (or by a
  future init).
* **No dependency ordering or targets.**  Services start in config order,
  all at once, with no `Wants`/`After`/`Requires`, no readiness protocol, no
  health check and no reload (`SIGHUP` is not special).
* **No sandbox.**  No cgroups, namespaces, seccomp filters, per-service
  uid/gid, rlimits, CPU/memory accounting, OOM policy or fd limits.  Services
  run with the supervisor's credentials (normally root) and share the kernel
  ABI.
* **No privilege separation/login.**  The control socket has no peer
  credentials/authentication (native AF_UNIX lacks `SO_PEERCRED` here), and
  there is no `su`/PAM/session or audit trail beyond the serial log and
  service log.
* **No socket activation/inetd.**  `svcd` cannot pass a listening socket to a
  service via `SCM_RIGHTS`, has no `LISTEN_FDS`, no inetd mode and no
  per-connection spawning.
* **No service repository/package integration.**  There is no `svc enable`,
  no unit generators, no templates, no drop-ins, no config reload and no
  package-manager hook.  The fixed config path and eight-service bound are
  intentional M1 limits.
* **No watchdog, coredump handling, restart-rate quota beyond the 5 s
  backoff cap, or notification/readiness state.**  A permanently crash-looping
  service retries every 5 s forever by design.
* **Logs are volatile and lossy.**  `/tmp` is not persistent; truncation
  discards the old window.  There is no journal, rotation history, syslog
  forwarding or clock-correlated record format.
* **Native stdio ABI gap.**  `SYS_SPAWN_EX` cannot use a `CLOEXEC` stdio
  source; native children therefore retain their own log descriptor.  This
  should be fixed in the ABI (accept parent-side fds) rather than worked
  around long-term.
* **Linux-ABI child reaping is polling-based.**  A native task has no
  `wait4` for Linux children; `SYS_WAIT_STATUS` matches only native children.
  The `SYS_PS` zombie scan + `SYS_WAIT` path is real and tested, but it is not
  a general nonblocking cross-ABI wait and it has no pidfd/event primitive.
  The gate proves Linux-ABI spawn/exit/reap for the static fixture; it does
  not separately exercise `STOP`/`SIGTERM` on a long-running Linux-ABI
  service.
* **Not systemd/runit/s6/OpenRC parity.**  No parallel dependency graph,
  cgroup accounting, journald, tmpfiles, udev, D-Bus activation, watchdog,
  reload, socket units, timers or user managers.  A bounded native logind M1
  exists as a regular supervised service (`docs/DBUS.md`), but the supervisor
  does not track sessions/seats and does not activate services on bus demand.
* **No physical-hardware claim.**  Tested under QEMU BIOS and UEFI only.
  AF_UNIX is an in-kernel namespace, not a filesystem socket with Unix
  permissions.
