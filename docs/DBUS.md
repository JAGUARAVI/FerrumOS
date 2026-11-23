# FerrumOS native D-Bus M1

FerrumOS has a bounded, from-scratch **native D-Bus M1** message bus.  It is a
real broker and wire codec used by native ring-3 programs through the native
ABI (`int 0x80`/native `syscall`, `Task.abi == 0`); it is **not** a drop-in
replacement for libdbus, GDBus, GLib, systemd or kdbus, and it does not claim
interoperability with them.

The implementation lives in `user/dbus/`:

| file | purpose |
| --- | --- |
| `wire.rs` | little-endian D-Bus framing, signature parser, type encoder/decoder, strict bounds/alignment validation |
| `os.rs` | native AF_UNIX, `sendmsg`/`recvmsg`, `SCM_RIGHTS`, `poll`, memfd/lseek helpers |
| `conn.rs` | native client connection: `AUTH EXTERNAL`, `NEGOTIATE_UNIX_FD`, `BEGIN`, `Hello`, calls/replies/signals |
| `broker.rs` | single-threaded broker: clients, names, matches, routing, cleanup |
| `dbusd.rs` | `dbusd` daemon entry point |
| `dbus.rs` | `dbus` busctl-like CLI |
| `dbus-demo.rs` | `org.ferrum.Demo` service with methods, signals and FD passing |
| `dbus-selftest.rs` | multi-connection protocol/selftest used by `make test-dbus` |
| `login1.rs` | typed client helpers for the logind M1 subset (CLI/selftest) |
| `../programs/logind.rs` | bounded `org.freedesktop.login1` M1 service |
| `../programs/loginctl.rs` | minimal `loginctl` CLI for that service |

`make test-dbus` boots a disposable BIOS (and UEFI when the OVMF artifacts
exist) image, injects the four broker binaries into FerrumFS, and runs the
broker, demo service, CLI and selftest.  `logind` and `loginctl` are built by
the normal userland pass and come from the embedded initrd.  The test also
starts `logind` once under `svcd` (see `docs/SERVICE.md`) before running the
direct-service protocol and CLI checks.  `tests/dbus/dbus_test.py` is the gate;
the serial transcript is written to `build/dbus-test.log`.

This is M1: it intentionally exposes a small, documented subset.  It is not
Firefox/GLib/systemd D-Bus parity and it is not a security boundary.

## Build and run

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
make test-dbus
```

The test starts:

```text
spawn /disk/bin/dbusd --address /run/dbus/system_bus_socket --max-clients 16
spawn /disk/bin/dbus-demo --address /run/dbus/system_bus_socket
run   /disk/bin/dbus --address /run/dbus/system_bus_socket list
run   /disk/bin/dbus-selftest --address /run/dbus/system_bus_socket
```

For an interactive boot, use the default address and:

```text
spawn /disk/bin/dbusd --address /run/dbus/system_bus_socket
spawn /disk/bin/dbus-demo --address /run/dbus/system_bus_socket
run /disk/bin/dbus --address /run/dbus/system_bus_socket list
run /disk/bin/dbus --address /run/dbus/system_bus_socket call \
    org.ferrum.Demo /org/ferrum/Demo org.ferrum.Demo.Echo s:hello
run /disk/bin/dbus --address /run/dbus/system_bus_socket call \
    org.ferrum.Demo /org/ferrum/Demo org.ferrum.Demo.GetInfo
run /disk/bin/dbus --address /run/dbus/system_bus_socket monitor \
    --count 1 --interface org.ferrum.Demo --member Pinged
run /disk/bin/dbus --address /run/dbus/system_bus_socket call \
    org.ferrum.Demo /org/ferrum/Demo org.ferrum.Demo.Kick s:ping
run /disk/bin/dbus --address /run/dbus/system_bus_socket shutdown
```

`dbusd` defaults to `/run/dbus/system_bus_socket`; if binding that name fails
and no explicit `--address` was given, it tries
`/tmp/dbus/system_bus_socket`.  AF_UNIX names in FerrumOS are kernel names (not
VFS files), so the `/run` and `/tmp` directories do not need to exist.

## Transport and authentication

* Listener: `AF_UNIX`, `SOCK_STREAM`, `SOCK_NONBLOCK`, backlog 16.
* Accepted sockets use `MSG_DONTWAIT` on every `recvmsg`/`sendmsg`; the broker
  never blocks on a client.  Auth deadline 10 s, partial-message deadline 30 s,
  output deadline 15 s.  The listener and all clients are serviced by
  `poll(2)` in one thread.
* Clients per bus: 16 by default (`--max-clients 1..64`).
* Wire messages are capped at **256 KiB** (body about 248 KiB after header space);
  header fields at 8 KiB, signature at 255 bytes, nesting at 32 levels,
  UNIX_FDs at 16 per message.
* Queue limits: 64 outgoing messages per client, 64 receive segments/1 MiB in
  the kernel AF_UNIX implementation.

Authentication is the native subset of the D-Bus auth protocol:

```text
client: \0
client: AUTH EXTERNAL <hex-uid>\r\n
server: OK <32-hex-guid>\r\n
client: NEGOTIATE_UNIX_FD\r\n
server: AGREE_UNIX_FD\r\n
client: BEGIN\r\n
```

`AUTH ANONYMOUS`, `AUTH` without a mechanism, `DATA` and unknown commands get
`REJECTED EXTERNAL` or `ERROR`.  `CANCEL` returns `REJECTED EXTERNAL`.  The
broker accepts any syntactically valid uid hex value; FerrumOS has no native
`SO_PEERCRED`/`SCM_CREDENTIALS` path in this ABI, so EXTERNAL is
**trust-on-connect** rather than kernel-verified here.  Do not treat the uid
recorded by `GetConnectionUnixUser` as a security credential.

`NEGOTIATE_UNIX_FD` is optional.  A client that did not negotiate it may not
send or receive `h` (UNIX_FD) values; a method call carrying one gets
`org.freedesktop.DBus.Error.InvalidArgs` with an explicit message.  Signals
carrying FDs are not delivered to clients that did not negotiate.

The machine GUID is fixed at `0123456789abcdef0123456789abcdef` for M1 unless
`--machine-id` is supplied.  `Peer.GetMachineId` and `org.freedesktop.DBus.GetId`
return it.

## Wire codec

The codec accepts **little-endian** messages only (`'l'`, protocol version 1).
It validates the fixed 16-byte header, the endian marker, message type,
flags, non-zero serial, body length, header-field array length, field
alignment, variant signatures, duplicate fields, zero padding and required
fields per message type.  Malformed input closes that client; the broker keeps
running and other clients are unaffected.

Supported header fields:

* `PATH` (`o`), `INTERFACE` (`s`), `MEMBER` (`s`), `ERROR_NAME` (`s`),
  `REPLY_SERIAL` (`u`), `DESTINATION` (`s`), `SENDER` (`s`, set by the bus),
  `SIGNATURE` (`g`), `UNIX_FDS` (`u`).

Supported body types:

* basic: `y`, `b`, `n`, `q`, `i`, `u`, `x`, `t`, `d`
* `s` (UTF-8, no interior NUL), `o` (validated object path), `g` (signature)
* `h` (UNIX_FD index; requires SCM_RIGHTS and negotiation)
* `a` arrays of any supported element type, including `a{sv}`
* `(...)` structs and `{kv}` dict entries (only as array elements), `v` variants

Not implemented: `UNIX_FD` outside negotiated connections, `f` (32-bit float),
`m`/`*`/`?`/`r`/`e`/reserved types, multiple complete types inside a variant,
message compression/encryption, and the reference implementation's 128 MiB
limit.  There is no general libdbus compatibility test.

## Bus semantics

The broker implements:

* `org.freedesktop.DBus.Hello` — assigns a unique name `:1.N` (monotonic).
* `RequestName` (`su`) with `ALLOW_REPLACEMENT=1`, `REPLACE_EXISTING=2`,
  `DO_NOT_QUEUE=4`; replies `PRIMARY_OWNER=1`, `IN_QUEUE=2`, `EXISTS=3`,
  `ALREADY_OWNER=4`.  Queueing and replacement are bounded by the fixed client
  table; queued owners are promoted on release/disconnect.
* `ReleaseName`, `ListNames`, `ListActivatableNames` (empty), `GetNameOwner`,
  `NameHasOwner`, `ListQueuedOwners`.
* `AddMatch`/`RemoveMatch` with exact filters `type`, `interface`, `member`,
  `path`, `sender`.  Up to 16 rules per client; unsupported keys such as
  `arg0` are rejected with `InvalidArgs`; missing rules produce
  `MatchRuleNotFound`.
* `GetId`, `GetConnectionUnixUser` (declared auth uid), `StartServiceByName`
  (`ServiceUnknown`, no activation), `UpdateActivationEnvironment`
  (`NotSupported`).
* `org.freedesktop.DBus.Peer.Ping` and `GetMachineId`.
* `org.freedesktop.DBus.Introspectable.Introspect` for the bus object.
* `org.ferrum.DBus1.Stats` and `Shutdown` (M1 test/admin extension).

Signals implemented by the bus: `NameAcquired` and `NameLost` (unicast) and
`NameOwnerChanged` (broadcast, subject to match rules).  Client method calls
are routed to the unique owner of a unique/well-known destination; the broker
rewrites `SENDER` to the caller's unique name and `DESTINATION` to the target's
unique name, validates `UNIX_FDS`, and preserves the caller's serial so the
reply can be matched.  Method returns/errors are routed back to their
destination.  Broadcast signals are delivered only to clients with a matching
rule; unicast signals go to the named owner.  `NO_REPLY` is preserved and
`NO_AUTO_START` is accepted (activation does not exist).  Disconnect releases
owned names, promotes queued owners, drops match rules and closes queued
descriptors.

No policy, service files, activation, `.service`/`.busconfig`, systemd, kdbus
or capability checks exist.  Any client can request any well-formed
non-reserved name, including names it does not "own" on a real system.  There
is no eavesdropping/monitor interface and no rich match-rule language
(`arg0namespace`, `eavesdrop`, path namespaces, etc.).

`GetConnectionUnixUser` accepts the standard optional bus-name argument; with
no argument it returns the caller's declared auth uid.  The uid remains
trust-on-connect, not kernel-verified.  There is still no
`GetConnectionUnixProcessID` because native AF_UNIX exposes no peer pid.

## logind M1 (`org.freedesktop.login1`)

`user/programs/logind.rs` is a bounded native service on the in-tree broker
(native ABI only); `user/programs/loginctl.rs` is the matching CLI.  It owns
real session records derived from live native tasks and deliberately does not
talk to PAM, a display manager, a VT switcher, systemd, cgroups or polkit.

Objects and interfaces:

* `/org/freedesktop/login1` — `org.freedesktop.login1.Manager`
* `/org/freedesktop/login1/seat/seat0` — `org.freedesktop.login1.Seat`
* `/org/freedesktop/login1/session/<id>` — `org.freedesktop.login1.Session`
* `/org/freedesktop/login1/user/_<uid>` — `org.freedesktop.login1.User`
* `org.freedesktop.DBus.Peer`, `org.freedesktop.DBus.Introspectable` and
  `org.freedesktop.DBus.Properties` on all of the above

Manager methods: `GetSession`, `GetSessionByPID`, `GetUser`, `GetUserByPID`,
`GetSeat`, `ListSessions`, `ListUsers`, `ListSeats`, `ListInhibitors`,
`CreateSession`, `ReleaseSession`, `ActivateSession`, `LockSession`,
`UnlockSession`, `LockSessions`, `UnlockSessions`, `KillSession`,
`TerminateSession`, `TerminateUser`, `TerminateSeat`, `CanPowerOff`,
`CanReboot`, `CanSuspend`, `PowerOff`, `Reboot`, `Suspend`, `Inhibit`.
Manager properties: `NCurrentSessions`, `NCurrentInhibitors`,
`SessionsMax=8`, `InhibitorsMax=8`, `BlockInhibited`, `DelayInhibited`,
`PreparingForShutdown`, `PreparingForSleep`.

Session methods: `Terminate`, `Activate`, `Lock`, `Unlock`, `SetLockedHint`,
`Kill`.  Session properties: `Id`, `User`, `Name`, `Timestamp`,
`TimestampMonotonic`, `VTNr`, `Seat`, `TTY`, `Display`, `Remote`,
`RemoteHost`, `RemoteUser`, `Service`, `Desktop`, `Scope`, `Leader`, `Audit`,
`Type`, `Class`, `Active`, `State`, `CanIdle`, `CanLock`, `LockedHint`.
Seat methods: `Terminate`, `ActivateSession`, `SwitchTo`, `SwitchToNext`,
`SwitchToPrevious`.  Seat properties: `Id`, `ActiveSession`, `CanTTY`,
`CanGraphical`, `CanMultiSession`, `Sessions`.  User methods: `Terminate`,
`Kill`.  User properties: `UID`, `GID`, `Name`, `Timestamp`,
`TimestampMonotonic`, `RuntimePath`, `Service`, `Slice`, `Display`, `State`,
`Sessions`, `Linger`.

Signals: Manager `SessionNew`, `SessionRemoved`, `UserNew`, `UserRemoved` and
`PrepareForShutdown`, Session `Lock`/`Unlock`, and `PropertiesChanged` on the
objects above.  `Set` is implemented only for `Session.LockedHint`; every
other property is `PropertyReadOnly`.

Bounds and identity: at most **8 sessions** and **8 inhibitors**; names are
limited to 64 bytes and free text to 128 bytes.  `CreateSession` requires a
live native pid and a **uid-0 caller** (the standard privileged display-
manager path).  Native `ps` exposes no process uid, so the service cannot
verify that the leader belongs to the requested `uid`; permitting an
unprivileged caller would let it register another user's process and then
terminate it.  The caller uid itself is the broker's declared `AUTH
EXTERNAL` uid, not a kernel-verified credential; do not treat this as a
security boundary.  A session is an account of a caller-declared
service/type/class/desktop; the `x11`/`wayland`/`web` type strings are stored
metadata, not proof that a display server exists.  Dead session leaders are
noticed on the next service wakeup (normally bus activity) and removed with
`SessionRemoved`/`UserRemoved`; the idle poll's own timer does not currently
wake a spawned native task (see the scheduler limitation below).  Seat and
user objects exist only while at least one real session exists; `seat0`
advertises `CanGraphical=false`, `CanTTY=false` and no VT.

Power: `CanSuspend` is `"na"` and `Suspend` returns
`org.freedesktop.login1.NotSupported` (there is no S3/S4 path).  `PowerOff`
and `Reboot` return `NotSupported` unless logind was started with
`--allow-power`; with it, for uid 0, and with no block `shutdown` inhibitor,
they emit `PrepareForShutdown(true)`, reply, and call the real native
`SYS_SHUTDOWN` path (ACPI poweroff/reboot).  There is no fake success:
`CanPowerOff`/`CanReboot` answer `"no"` without `--allow-power` and
`"inhibited"` while a block inhibitor is held.  `make test-dbus` exercises the
default refusal path and honest `Can*` answers; it does not power off the test
machine, so the `--allow-power` branch is wired but not covered by that gate.

`Inhibit` creates a real pipe: the caller receives the write end (the
connection must have negotiated `UNIX_FD`) and logind keeps/polls the read
end, releasing the inhibitor on `POLLHUP` when the caller closes it.  Modes
`block`, `delay` and `block-weak` and the standard `what` names are accepted;
`ListInhibitors` reports pid 0 because peer pid lookup is unavailable.
`Kill`/`KillSession` accept only `whom="leader"`; `"all"` is
`NotSupported` because there is no cgroup or process-tree tracking.  For the
same reason `Terminate*` signals the session leader(s), `GetSessionByPID` /
`GetUserByPID` match session leaders rather than every process, and
`User.Kill` signals the leaders of that user's sessions.  Callers that need
whole-tree control must track their own processes or use process groups.

SIGTERM/SIGINT close the bus connection through the normal exit path
(`LOGIND-SIGNAL stop`, `LOGIND-EXIT code=0`), so `svc stop`/`svc shutdown` are
clean.  `org.ferrum.Login1.Exit` (a Ferrum-specific test/admin method) does
the same.

`loginctl` implements `list-sessions`, `list-users`, `list-seats`,
`list-inhibitors`, `create-session PID [SEAT [SERVICE]]` (a Ferrum M1 helper;
the standard CLI has no create verb), `show-session`/`show-user`/`show-seat`,
`session-status`, `lock-session`, `unlock-session`, `activate`,
`terminate-session`, `kill-session` (leader only),
`can-poweroff`/`can-reboot`/`can-suspend`, `poweroff`/`reboot`/`suspend`,
`inhibit` and `exit`.

`make test-dbus` starts `logind` under `svcd` once (see `docs/SERVICE.md`),
then runs the protocol selftest and the CLI lifecycle.  The selftest creates
sessions for real spawned tasks, checks the 8-session bound and slot reuse,
locks/unlocks with real signals and `LockedHint`, holds a real inhibitor fd
until close, terminates a leader and verifies it was reaped, and checks
`PowerOff`/`Reboot`/`Suspend` refusal plus the honest `Can*` answers.

## Client library and CLI

`conn.rs` is the small native client API used by the CLI, demo and selftest:

```rust
let mut c = Conn::connect(b"/run/dbus/system_bus_socket", &Options::new())?;
let n = c.request_name("org.example.Service", 0)?;
let r = c.call("org.example.Service", "/org/example/Obj",
               "org.example.Iface", "Echo", "s", &[Value::String("hi".into())])?;
c.emit("/org/example/Obj", "org.example.Iface", "Pinged", "s",
       &[Value::String("payload".into())])?;
let m = c.recv(1000)?;
c.reply(&call, "u", &[Value::U32(42)])?;
c.reply_error(&call, "org.example.Error.Nope", "text")?;
```

`dbus` commands:

```text
dbus [--address PATH] list
dbus [--address PATH] call DEST PATH INTERFACE.MEMBER [TYPE:VALUE ...]
dbus [--address PATH] call-no-reply DEST PATH INTERFACE.MEMBER [TYPE:VALUE ...]
dbus [--address PATH] emit PATH INTERFACE.MEMBER [TYPE:VALUE ...]
dbus [--address PATH] monitor [--count N] [--timeout SEC]
     [--interface I] [--member M] [--path P] [--sender S]
dbus [--address PATH] name list|owner|acquire|release [NAME]
dbus [--address PATH] ping|id|introspect|stats|shutdown
```

CLI argument syntax is `TYPE:VALUE` (`s:hello`, `i:2`, `u:7`, `b:true`,
`o:/path`, `g:s`).  Arrays can be written as `as:a,b,c`; general nested
structures and variants should be built with the client API/selftest.  The CLI
prints values as `VALUE <rendered>` and exits 1 on a D-Bus error reply.

`dbus-demo` exports at `/org/ferrum/Demo`:

* `Echo(s) -> s`, `Add(ii) -> i`, `Describe() -> (sub)`,
  `GetInfo() -> a{sv}`, `MakeVariant(s) -> v`;
* `GetFd() -> h` (memfd containing `FERRUM-DBUS-FD\n`);
* `Fail()` -> `org.ferrum.Demo.Error.Boom`;
* `Kick(s)` -> `org.ferrum.Demo.Pinged` signal + empty reply;
* `Exit()` -> empty reply, process exits 0.

## Test evidence

`make test-dbus` runs `tests/dbus/dbus_test.py`, which boots the image and
checks:

1. broker start and ready marker;
2. demo `Hello` + `RequestName`;
3. CLI `list`, `name owner`, `call` (string, two int32s, struct, `a{sv}`,
   error), `ping`, `id`, `introspect`;
4. cross-process monitor/`AddMatch` + `Kick` signal delivery;
5. `dbus-selftest` (multiple independent AF_UNIX clients): unique names,
   ownership queue/replace/release, unknown destination, unknown method,
   64 KiB large messages, a 48 KiB message split into partial writes,
   `NO_REPLY`, signal filters (interface/member/path/sender), match removal,
   `NameOwnerChanged`, `NameAcquired`/`NameLost`, UNIX_FD send/receive and
   non-negotiated rejection, disconnect cleanup/promotion, Peer/Introspectable,
   malformed auth, unknown types, oversized bodies, bad header fields, bad
   body alignment, short messages and a broker-survival check;
6. the same selftest's `org.freedesktop.login1` section: introspection,
   `seat0`, honest `CanPowerOff`/`CanSuspend`, `PowerOff`/`Reboot`/`Suspend`
   refusal, real `CreateSession` for live tasks, Manager and Session signals,
   session/seat/user properties, `LockedHint` Set, lock/unlock signals, the
   8-session bound plus slot reuse, a real Inhibit pipe released on close, and
   leader termination with reap and empty cleanup;
7. `logind` started by `svcd` and stopped with SIGTERM in the supervised smoke
   phase (clean `LOGIND-EXIT`/`SVCD-EXIT`);
8. `loginctl` list/show/can/refusal, `create-session` for a live leader,
   `session-status`/`get-session`, `show-user`, `lock`/`unlock` with
   `LockedHint`, terminate, a foreground inhibitor fd create/close, and clean
   `Exit`;
9. demo and broker clean exit 0.

The PASS line is `DBUS: PASS` (BIOS + UEFI) and the log is
`build/dbus-test.log`.  Each individual check is printed by the guest as
`DBUS-TEST-PASS <name>`; `DBUS-SELFTEST: PASS checks=124` is the guest summary
for M1.  The host prints `PASS native AF_UNIX auth, Hello, names, calls,
errors, signals, FDs, limits`, `PASS malformed/oversized/short input rejected;
disconnect cleanup; exit 0` and `DBUS: PASS`.

The companion gates used for this milestone were `make test-svcd`
(`SVCD: PASS`, 27 markers and lifecycle assertions per firmware), `make test`
(36/36 BIOS and 36/36 UEFI) and `make verify` (21/21 checks per image).  They
are evidence that adding `logind`/`loginctl` to the initrd and the D-Bus
changes did not regress the supervisor, core serial suite or image layout;
they are not D-Bus compatibility tests.

## Explicit gaps

* Not libdbus/GDBus/GLib-compatible and not tested against them.  No
  `dbus-daemon`, `dbus-broker`, `sd-bus`, `GVariant` or introspection-driven
  bindings.
* No policy/authorization, credentials beyond `AUTH EXTERNAL`, no kernel peer
  credential check, no SELinux/AppArmor/LSM.
* No service activation, `.service` files, `/etc/dbus-1`, systemd, kdbus,
  capabilities, xattrs or ACLs.  A bounded native `org.freedesktop.login1` M1
  exists (above), but there is no D-Bus activation of it and no PAM,
  polkit, seat/VT manager, cgroup/process-tree tracking, user manager,
  idle/sleep policy or suspend/hibernate support.  `loginctl inhibit
  --hold-ms` holds the fd in the foreground; a *spawned* background loginctl
  currently does not wake from its timed sleep because spawned native
  sleepers do not receive the sleep-timer wakeup in this kernel revision
  (pre-existing scheduler limitation, outside the D-Bus milestone).  The
  inhibitor still disappears when that process is reaped, and the protocol
  selftest covers a held inhibitor on a live connection.
* No monitoring/eavesdropping, no arg-based match rules, no namespaces, no
  message limits negotiation.
* No full D-Bus type coverage, no UNIX_FD on non-negotiated connections, no
  FD duplication per broadcast recipient (SCM_RIGHTS shares the open file
  description, including its offset).
* No physical-hardware validation of the bus; QEMU is the test machine.
