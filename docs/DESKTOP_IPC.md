# FerrumOS desktop IPC

FerrumOS is building a native desktop stack (native Wayland compositor core,
native GUI programs and the in-tree browser) without GLib, GIO, systemd or
D-Bus libraries.  This note records what native IPC exists today, what the
D-Bus M1 broker provides to desktop services, and the concrete gaps to close
before a Linux-like desktop session can run unchanged.

## What exists

* **Native AF_UNIX + SCM_RIGHTS** — `socketpair`/`bind`/`listen`/`accept`/
  `sendmsg`/`recvmsg` and memfd/mmap are native syscalls (`int 0x80`/native
  `syscall`, numbers 68–76).  The names are kernel AF_UNIX names, not VFS
  nodes.  `docs/NATIVE_IPC.md` is the ABI reference; `make test-nativeabi`
  covers it.
* **Native Wayland compositor core** — a bounded `wl_shm`/xdg-shell compositor
  over those syscalls, tested by `make test-wayland` / `make test-libwayland`.
  It is not Weston/Sway/Hyprland/GTK and has no GBM/EGL/dmabuf, D-Bus, portal
  or toolkit support.
* **Native D-Bus M1** — `make test-dbus`: broker, client library, CLI and a
  demo service over native AF_UNIX/SCM_RIGHTS.  See `docs/DBUS.md`.  This is
  the IPC service intended for desktop session/name/notification-style
  components.
* **In-tree browser** — HTML/CSS/`file://`/HTTP/HTTPS with a small ES5 page
  script subset; not Firefox/Zen and not a desktop IPC client.

## Desktop IPC model (M1)

A desktop component connects to the broker at
`/run/dbus/system_bus_socket` (or an explicit `--address`), authenticates with
`AUTH EXTERNAL`, negotiates `UNIX_FD` if needed, sends `Hello`, and then uses:

```text
org.freedesktop.DBus.RequestName     -> own a session/component name
org.freedesktop.DBus.AddMatch        -> subscribe to signals
METHOD_CALL / METHOD_RETURN / ERROR  -> service requests
SIGNAL                               -> events (state, focus, notifications)
UNIX_FD (SCM_RIGHTS)                 -> memfd/shm payloads where negotiated
```

The demo service in `user/dbus/dbus-demo.rs` is the reference shape for a
native desktop service: request a well-known name, export methods that take
and return typed values, emit a signal, pass a memfd, and clean up on
disconnect.  The CLI (`dbus list|call|emit|monitor|name`) is the bring-up and
debugging tool.

The bus deliberately does **not** know about Wayland objects, windows or DRM.
It is an IPC transport for desktop services; the native compositor remains the
display server.  A future desktop shell can use the bus for a session manager,
notification service, settings service or portal-like broker, while the
compositor keeps its own wl_surface/protocol path.

## Service lifecycle (`svcd`, additive M1)

`svcd`/`svc` provide the process-lifecycle layer that the D-Bus broker and
desktop session can use alongside this IPC transport; they are **not** part of
the bus and do not claim broker integration.  The supervisor is documented in
`docs/SERVICE.md`.

```
desktop / D-Bus broker / admin CLI
                |
        AF_UNIX line protocol
                |
             /run/svcd.sock
                |
              svcd
          /      |      \
     service   service   service
   (native)  (native)  (Linux ABI)
```

* Control: native AF_UNIX stream at `/run/svcd.sock` (fallback
  `/tmp/svcd.sock`); one request line per connection.  `PING`, `LIST`,
  `STATUS NAME`, `START NAME`, `STOP NAME`, `RESTART NAME`, `SHUTDOWN`.
* The supervisor reads a bounded `/etc/svcd.conf` (or an explicit path at
  startup), spawns each service with `SYS_SPAWN_EX`/`SYS_SPAWN_LINUX`,
  redirects stdio to a capped `/tmp/svcd/NAME.log`, applies a bounded respawn
  backoff, reaps children and prints `SVCD-EXIT ... zombies=0 live=0` on a
  clean shutdown.
* `START`/`STOP`/`RESTART` acknowledge asynchronously; a client must poll
  `STATUS`.  `SHUTDOWN` responds after reaping.
* Test: `make test-svcd` on BIOS and UEFI (native service, Linux-ABI service,
  auto-start, LIST/STATUS, respawn, once exit, STOP cancellation,
  START/RESTART, bounded logs, clean shutdown).

This layer deliberately has no D-Bus name activation, no `SCM_RIGHTS` socket
handoff, no readiness/name-ownership notification, no peer credentials, no
dependency graph and no cgroups/namespaces/seccomp.  A future broker can use
`STATUS` as a pre-flight process check, but it must still connect to the
service's own D-Bus endpoint and implement activation itself.  See
`docs/SERVICE.md` for the exact config grammar, line protocol, PASS evidence
and the full gap list.

## Gaps before a Linux desktop stack runs unchanged

1. **No libdbus/GDBus/GLib integration.**  Firefox/Zen, GTK, Qt, systemd,
   logind, NetworkManager and PipeWire expect libdbus/GDBus or sd-bus
   semantics.  M1 only speaks the subset in `docs/DBUS.md`; there is no
   `libdbus-1.so`, no GIO, no `GDBusConnection`, no event-loop integration and
   no introspection-driven bindings.
2. **No policy or activation.**  No `.service` files, `.busconfig`, D-Bus
   policy, name activation, systemd, logind, polkit or portal interfaces.
   Any client can request any well-formed name; there is no kernel-verified
   peer credential.  This is not a security boundary.
3. **No kdbus, no memfd sealing, no FD duplication.**  SCM_RIGHTS is real, but
   a broadcast with FDs shares one open file description (and offset) with all
   recipients.  Desktop shm clients must account for that.
4. **No full D-Bus type/match coverage.**  Basic types, strings, paths,
   signatures, arrays, dict entries, variants and UNIX_FD are supported; floats,
   arg0-style match rules, namespaces, eavesdropping and rich policy are not.
5. **No session bus**.  M1 has one broker per AF_UNIX name; there is no
   per-user session/system split, runtime directory or autolaunch.
6. **Wayland/toolkit separation.**  The native compositor has no D-Bus
   integration, no xdg-desktop-portal, no input-method protocol over D-Bus and
   no clipboard/data-device.  These are separate workstreams; do not call the
   current desktop "Wayland with D-Bus".

## Honest claims

* Safe: "FerrumOS has a tested native D-Bus M1 broker/client/CLI over its
  native AF_UNIX/SCM_RIGHTS ABI."
* Not safe: "FerrumOS runs D-Bus applications", "GLib/GIO works", "Firefox can
  use the bus", "systemd/logind/polkit work", or "this is a drop-in D-Bus".

The next smallest steps are: a GDBus-compatible introspection and
`org.freedesktop.DBus.Properties` subset, arg-based match rules and a session
bus address/runtime convention; then a libdbus-compatible C shim backed by the
native client, tested with one real GLib/GDBus probe.  Until that is measured,
desktop IPC parity with Linux is not claimed.
