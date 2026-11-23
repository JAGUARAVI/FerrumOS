# FerrumOS Wayland: bounded `wl_shm` + data-device + subcompositor core

This document describes the **bounded `wl_shm` compositor core** in
`user/wayland/` and the wire-level clients in `tests/wayland/`.  The core now
also implements a real `wl_data_device_manager` version 3 M1 (selection
offers, pipe-backed clipboard transfers, drag-and-drop with data offers) and
`wl_subcompositor`/`wl_subsurface` M1 (synchronized/desynchronized child
surfaces, parent/sibling stacking and parent-relative composition).  It is
still a minimal Wayland wire implementation, not a desktop.

**It is not Weston, Sway, Hyprland, GNOME, KDE, GTK or X11.** The compositor
does not link libwayland, libdrm, libinput, libxkbcommon, GBM/EGL/GLES/Vulkan;
it does not run Mutter, KWin, wlroots, smithay, toolkits, Firefox or Zen.  A
real `libwayland-client` client is tested against it as a client, which is not
a libwayland-server/toolkit compatibility claim.

![Native Wayland compositor client](screenshot-wayland-native.png)

*QMP capture from `make test-wayland-native`: the native-ABI compositor
serving its Rust wire client through shared shm buffers.  The same core also
serves a real Linux-ABI `libwayland-client`; it remains a minimal core, not a
toolkit/desktop parity claim.*

## Two builds from one core: Linux ABI and native ABI

`user/wayland/` contains one protocol/compositor/DRM/input core and two
frontends:

| Build | Frontend | Backend | Syscall path | Test |
|---|---|---|---|---|
| Linux ABI | `main.rs` | `sys_linux.rs` (static glibc) | `syscall`/`sysret` | `make test-wayland`, `make test-libwayland` |
| Native ABI | `native_main.rs` | `sys_native.rs` (`no_std` + `alloc`) | `int 0x80` / native `syscall` | `make test-wayland-native` |

`wire.rs`, `compositor.rs`, `drm.rs` and `input.rs` are shared by both
builds.  They call the small `crate::sys` surface (`open`, `read`, `close`,
`ioctl`, `mmap_shared`, `munmap`, `sendmsg`, `recvmsg`, `now_ms`) and never
call libc directly.  `sys_native.rs` implements that surface with the A59
native table only; there is no Linux syscall fallback in the native binary.
`native_alloc.rs` provides the `no_std` heap (1 MiB `SYS_MMAP` chunks,
address-sorted free list, coalescing) for `alloc::Vec`/`BTreeMap`/`Arc`.

The Linux build is retained because the hand-written static C client and the
real dynamic `libwayland-client` client are Linux-ABI programs.  The four
binaries are produced by `user/wayland/build.sh`:

* `build/diskbin/wayland` — `-static -no-pie` Linux-ABI Rust/glibc ELF linked
  at `0x400000`, executed through the kernel's `syscall`/`sysret` path.  The
  Linux task loader accepts user images only in `[0x400000, 0x1000000)`.
* `build/diskbin/wayland-native` — freestanding `no_std` native ELF linked at
  `0x10000400000` with `user/user.ld`, no PT_INTERP and no libc.
* `build/diskbin/wlclient-native` — the native Rust wire client.
* `build/diskbin/wl_shm_client` — the hand-written static Linux-ABI C client.

`libwayland`, libdrm, libinput and libxkbcommon are not linked into either
compositor.  The wire protocol is encoded by hand, DRM UAPI structs live in
`user/wayland/drm.rs`, and raw evdev events are read in
`user/wayland/input.rs`.  No Linux kernel, VM, KVM or compatibility layer is
involved.

### Exact native ABI used by `wayland-native`

| nr | syscall | use in the compositor |
|---:|---|---|
| 8 | `open` | `/dev/dri/card0`, `/dev/input/event0..5`, `/dev/null` |
| 2 | `read` | 24-byte `input_event` records from evdev |
| 58 | `ioctl` | `DRM_IOCTL_VERSION/GET_CAP/GETRESOURCES/GETCONNECTOR/SETCRTC/CREATE_DUMB/MAP_DUMB/DIRTYFB/DESTROY_DUMB`; `EVIOCGBIT`/`EVIOCGABS` |
| 33 | `socket` | AF_UNIX stream listener |
| 69 | `bind` | `/run/wayland-0` name in the kernel's AF_UNIX namespace |
| 70 | `listen` | backlog 8 |
| 71 | `accept` | client connections |
| 72 | `sendmsg` | protocol events and `SCM_RIGHTS` keymap fd |
| 73 | `recvmsg` | protocol requests and `SCM_RIGHTS` shm pool fds |
| 74 | `memfd_create` | native client shm pool |
| 75 | `mmap_fd` | `MAP_SHARED` shm pools and the DRM dumb buffer (`MAP_DUMB` offset) |
| 76 | `poll` | listener, client sockets and evdev descriptors |
| 23 | `mmap` | bounded `no_std` heap chunks (native prot 1 = write) |
| 24 | `munmap` | pool mappings at client teardown |
| 6 | `uptime` | `wl_pointer`/`wl_keyboard` millisecond timestamps |
| 9 | `close` | descriptors |

`int 0x80` supplies all five argument registers used by these calls.  A
Linux-ABI client can connect to the native compositor because AF_UNIX
endpoints, queues and `SCM_RIGHTS` delivery live in the kernel and are shared
by both ABIs; the native compositor never enters the Linux syscall path.

## Implemented wire objects and requests

All object IDs are client-allocated in the client's namespace; the server
validates `id >= 2`, uniqueness and a 512-object cap. Every request is
length-checked before dispatch. Unknown object, unknown opcode, truncated
payload and oversized message are protocol errors: the server sends
`wl_display.error`, flushes it and disconnects only that client.

| Object | Version | Implemented requests/events |
|---|---|---|
| `wl_display` (1) | core | `sync`, `get_registry`; `error`, `delete_id` |
| `wl_registry` | core | `bind`; `global` |
| `wl_callback` | core | `done` |
| `wl_compositor` | 4 | `create_surface`, `create_region` |
| `wl_surface` | 4 | `destroy`, `attach`, `damage`, `frame`, `set_opaque_region`, `set_input_region`, `commit`, `set_buffer_transform`, `set_buffer_scale`, `damage_buffer` |
| `wl_region` | core | `destroy`, `add`, `subtract` (bounded add/sub rect lists) |
| `wl_shm` | 1 | `create_pool` (memfd/file fd via `SCM_RIGHTS`); `format` (ARGB8888, XRGB8888) |
| `wl_shm_pool` | core | `create_buffer`, `destroy`, `resize` (within the original mapping) |
| `wl_buffer` | core | `destroy`; `release` |
| `wl_seat` | 5 | `get_pointer`, `get_keyboard`, `get_touch` (no events), `release`; `capabilities`, `name` |
| `wl_pointer` | 5 | `set_cursor` (accepted, no cursor plane), `release`; `enter`, `leave`, `motion`, `button`, `axis`, `frame` |
| `wl_keyboard` | 5 | `release`; `keymap` (`no_keymap` / format 0), `enter`, `leave`, `key`, `modifiers`, `repeat_info` |
| `wl_output` | 3 | `release`; `geometry`, `mode`, `scale`, `done` |
| `xdg_wm_base` | 1 | `destroy`, `create_positioner`, `get_xdg_surface`, `pong`; `ping` |
| `xdg_positioner` | 1 | `destroy` and all `set_*` requests accepted/validated; positioning is not applied to toplevels |
| `xdg_surface` | 1 | `destroy`, `get_toplevel`, `set_window_geometry`, `ack_configure`; `configure` |
| `xdg_toplevel` | 1 | `destroy`, `set_parent`, `set_title`, `set_app_id`, `show_window_menu`, `move`, `resize`, `set_max_size`, `set_min_size`, `set_maximized`, `unset_maximized`, `set_fullscreen`, `unset_fullscreen`, `set_minimized`; `configure`, `close` |
| `wl_subcompositor` | 1 | `destroy`, `get_subsurface`; `bad_surface`, `bad_parent` |
| `wl_subsurface` | 1 | `destroy`, `set_position`, `place_above`, `place_below`, `set_sync`, `set_desync`; `bad_surface` |
| `wl_data_device_manager` | 3 | `create_data_source`, `get_data_device`; `dnd_action` enum values copy/move/ask |
| `wl_data_source` | 3 | `offer`, `destroy`, `set_actions`; `target`, `send`, `cancelled`, `dnd_drop_performed`, `dnd_finished`, `action` |
| `wl_data_device` | 3 | `start_drag`, `set_selection`, `release`; `data_offer`, `enter`, `leave`, `motion`, `drop`, `selection` |
| `wl_data_offer` | 3 | `accept`, `receive`, `destroy`, `finish`, `set_actions`; `offer`, `source_actions`, `action` |

`xdg_surface.get_popup` is deliberately rejected with an implementation
error: xdg popups are not implemented.  Child surfaces use the separate
`wl_subcompositor`/`wl_subsurface` role described below.

### Serial / configure flow

* `wl_display.sync(new_id)` sends `wl_callback.done(serial)` followed by
  `wl_display.delete_id(new_id)`.
* The first commit of an xdg surface without a buffer sends
  `xdg_toplevel.configure(width,height,states)` then
  `xdg_surface.configure(serial)`. `ack_configure(serial)` records the ack;
  a mismatched serial is an `xdg_surface` error (`invalid_serial`, 3).
* `set_maximized`/`set_fullscreen` set minimal state bits and emit a new
  configure at the output size; their unset counterparts emit `0,0` with no
  states. There are no decorations, no window menu and no real compositor
  policy behind those states.
* `set_title`/`set_app_id` are stored and logged. ESC on a focused toplevel
  sends `xdg_toplevel.close`.

## Clipboard and drag-and-drop M1

The previous implementation created inert `wl_data_source`/`wl_data_device`
objects so GTK4 could bind the global.  That is replaced by real payload
routing:

* A `wl_data_source` stores its offered MIME types (16 maximum, 255 bytes
  each) and, for DnD, its `copy|move|ask` action mask.  `set_actions` is
  accepted once and only before the source is used for selection or a drag.
* `wl_data_device.set_selection(source, serial)` records the selection.  The
  compositor sends `wl_data_device.data_offer` + `wl_data_offer.offer` +
  `wl_data_device.selection` to the data device of the keyboard-focused
  client, and re-sends the current selection when that client next receives
  keyboard focus.  Cleared/replaced selections mark old offers inactive; a
  stale offer is an `invalid_offer` protocol error if used.
* `wl_data_offer.receive(mime, fd)` removes the fd from the request and
  forwards it as `wl_data_source.send(mime, fd)` to the source client.  The
  compositor never reads or synthesizes clipboard bytes; the source writes
  into the requesting client's pipe and closes it, and the receiver reads to
  EOF.  Unknown MIME types, inactive offers and missing/unknown sources are
  rejected or closed explicitly.
* `wl_data_device.start_drag(source, origin, icon, serial)` requires the
  serial of the most recent input event and an active left-button press on the
  origin.  The compositor hit-tests the surface under the pointer, emits
  `wl_data_device.data_offer`/`offer`/`source_actions`/`enter`, then
  `motion` while inside and `drop` on release.  The source receives
  `target` (nullable) when the destination accepts, `dnd_drop_performed` on
  drop, and `dnd_finished` after the destination calls
  `wl_data_offer.finish`.  Destroying the source/offer or leaving the target
  cancels the operation and sends `wl_data_source.cancelled`.
* A non-NULL DnD icon surface is mapped as a role-less surface at the pointer
  and excluded from hit testing.  It has no hotspot (the protocol places its
  top-left at the cursor) and no cursor-plane rendering.
* Only one selection and one active DnD operation exist per compositor (one
  seat).  Primary selection, MIME conversion/sniffing, content negotiation
  agents, DnD timeouts and drag icons with hotspots are not implemented.
  Selection delivery follows keyboard focus; the serial argument to
  `set_selection` is logged but not matched to an implicit grab.

## Subcompositor M1

`wl_subcompositor` exposes `get_subsurface(child, parent)` with real role and
tree validation:

* the child must be a `wl_surface` with no xdg, toplevel, drag-icon or existing
  subsurface role (`bad_surface` 0);
* the parent must be a different `wl_surface` and must not be one of the
  child's descendants (`bad_parent` 1); adding an edge that would exceed the
  16-level tree bound is rejected;
* the new association starts synchronized and is double-buffered: it enters
  the parent's pending stack and becomes visible on the parent's next commit.

`wl_subsurface.set_position` stores a pending parent-relative offset that is
adopted by the next parent commit. `place_above`/`place_below` edit a pending
copy of the parent's stack; the sibling must be the parent or a direct sibling
of the same parent (`bad_surface` 0). Stack and offset changes are independent
of the child's sync mode, as required by the protocol.

A synchronized child's `wl_surface.commit` snapshots buffer, attach offset,
scale, transform, regions and frame callbacks instead of presenting; the
parent commit applies the cached state immediately and then recursively
applies grandchildren. `set_desync` makes later child commits immediate (when
no ancestor is synchronized) and applies an existing cache immediately; frame
callbacks and `wl_buffer.release` follow the applied state. `destroy` removes
the role and parent-stack entry and unmaps the child immediately.

Composition walks each compound window's stack bottom-to-top, so a child can
be below or above its parent and siblings. Child coordinates are parent
origin + `set_position` offset + attach offset; they are not clipped to the
parent. Hit testing follows the same stack, and a parent move/raise/maximize
carries its whole subtree because positions are computed from the root.
Subsurfaces are counted by the normal 512-object, 8-client bounds; nesting is
capped at 16. This is single-level shm composition: no dmabuf, YUV overlay,
popup, viewporter, input-region inheritance or hardware plane is claimed.

## Rendering

* One `wl_shm` pool per `create_pool`: the fd is received through
  `SCM_RIGHTS`, `mmap(PROT_READ, MAP_SHARED)` is taken, and the fd is closed.
  The mapping is kept alive by `Arc` until the pool **and every buffer**
  created from it are gone.
* Pool size is bounded to 16 MiB (`memfd` maximum on FerrumOS). Buffer
  width/height are 1..4096, stride is 4-byte aligned and at least `width*4`,
  offset is 4-byte aligned, and `offset + stride*height` must fit the pool.
  ARGB8888 (0) and XRGB8888 (1) are the only formats.
* `wl_surface.attach` stores the buffer and attach offset. On `commit` the
  compositor computes `buffer_width/scale` by `buffer_height/scale`, assigns
  a monotonically increasing z-order, and redraws the whole scanout
  (background + all mapped surfaces). Damage is accepted as a hint but M1
  treats every commit as full-surface damage.
* The scanout is one XRGB8888 dumb buffer created through
  `/dev/dri/card0` (`CREATE_DUMB`, `MAP_DUMB`, `mmap(MAP_SHARED)`,
  `SETCRTC`). Each commit copies pixels with the CPU, honouring alpha for
  ARGB8888, nearest-neighbour scale and surface offsets, then calls
  `DIRTYFB`; `SETCRTC` binds the initial framebuffer. There is no page-flip
  event, fence, dmabuf or GPU command stream.
* After the copy the server sends `wl_buffer.release` and completes pending
  `wl_surface.frame` callbacks. Release is immediate because the copy is
  synchronous and CPU-side.
* If `/dev/dri/card0` is absent (or its init fails), the compositor prints
  `WAYLAND-NODRM` and serves the same protocol in headless mode: commits are
  validated, buffers are released and `WAYLAND-HEADLESS-COMMIT` is logged,
  but nothing is scanned out. The VBE console remains the display.

## Input

`/dev/input/event0..5` are opened `O_RDONLY|O_NONBLOCK|O_CLOEXEC`.
`EVIOCGBIT` classifies the first keyboard and one pointer; an absolute
tablet is preferred over a relative mouse. `EVIOCGABS` gives the tablet
range, which is mapped to the output. `wl_seat.capabilities` is derived from
the devices actually opened (`POINTER`/`KEYBOARD`), so a missing device is
reported honestly.

Pointer motion is delivered in surface-local `wl_fixed_t` coordinates.
Enter/leave follow the topmost mapped surface under the cursor; an input
region, when set, is honoured as an add/subtract rectangle list. A button
press sets keyboard focus and emits `wl_keyboard.enter`/`modifiers`. Key
events carry raw evdev key codes. Modifier state is the minimal
shift/control/alt/super mask derived from key down/up state. `wl_keyboard`
declares `NO_KEYMAP` (format 0) and passes an empty `/dev/null` fd, which the
test client closes; no libxkbcommon keymap is generated or claimed.

No touch device is present, so `get_touch` returns an object that never emits
events. There is no cursor plane (`set_cursor` is accepted and ignored), no
grab, no hotplug, no multiple seats and no keyboard repeat timer.

## Hard bounds

| Bound | Value |
|---|---|
| clients | 8 |
| objects per client | 512 |
| message size | 65532 bytes (wire `u16`), client buffer 128 KiB |
| shm pool / memfd | 16 MiB |
| buffer dimensions | 4096 x 4096 |
| region rectangles | 64 per region |
| SCM_RIGHTS per receive | 16 |
| string / array argument | 4096 bytes |
| data-source MIME types | 16, each at most 255 bytes |
| data offers | counted in the 512-object client cap; no unbounded hidden queue |
| subsurface tree depth | 16 (parent + descendants); `get_subsurface` rejects deeper trees |
| subsurface stack | bounded by the 512-object cap; pending stack is a `Vec` bounded by parent children |

There are no locks in the compositor event loop; all state is single-threaded
BSP userspace. Malformed/truncated messages are rejected without panics.

## Test

```
make test-wayland
make test-wayland-native
```

`tests/wayland/wayland_test.py` boots a copy of `ferrum-bios.img` with
q35 + `virtio-gpu-pci` + `virtio-tablet-pci`, injects
`/bin/wayland` and `/bin/wlclient` into a FerrumFS copy, and checks:

1. registry globals, bind, sync callback, xdg configure/ack, title/app_id and
   maximize/unmaximize/fullscreen configure states;
2. memfd + `SCM_RIGHTS` shm import, ARGB8888 alpha blend, XRGB8888 opaque
   copy, buffer release and frame callback;
3. QMP `screendump` pixels for the four quadrants and the centre marker;
4. two independent connections in `/bin/wlclient --data-test`: a
   `wl_data_source` from client A is offered to the keyboard-focused client B,
   B accepts `text/plain;charset=utf-8` and receives the real
   `ferrum-clipboard-payload` through a pipe descriptor forwarded by the
   compositor; then QMP presses on A, calls `start_drag`, enters B, negotiates
   `copy`, receives `ferrum-dnd-payload`, drops, finishes and reaches
   `WL-DATA-DND-FINISHED`;
5. `/bin/wlclient --sub-test` maps a 640x480 xdg parent plus two 64x64 shm
   children. QMP checks prove: synchronized child cached until the parent
   commit, parent-relative position then move, child below/above the parent,
   second-child top stacking, sibling `place_above`/`place_below`,
   `set_desync` buffer commit without a parent commit, and immediate unmap on
   `wl_subsurface.destroy`; each stage round-trips before the screenshot;
6. a second client with a different palette, buffer scale 2 and attach offset
   4,8, plus the first client still visible outside the overlap;
7. evdev pointer enter/motion/button, `KEY_A` through `wl_keyboard`, ESC ->
   `xdg_toplevel.close`, clean client exit and server survival;
8. ten protocol/shm/data/subsurface probes (unknown object, unknown opcode,
   bad message size, bad stride, out-of-bounds buffer, unsupported format,
   invalid DnD action mask, xdg role on a subsurface child, self-parent,
   non-sibling stack reference) with expected `wl_display.error` object/code
   values; and an xdg states probe;
9. abrupt client disconnect followed by a third client on the same server;
10. a second boot with `-vga std` and no virtio-gpu: `WAYLAND-NODRM`,
    headless commit, buffer release, client exit 0, VBE console still renders.

Evidence is written to `build/wayland-client1.{ppm,png}`,
`build/wayland-client2.{ppm,png}`, `build/wayland-client3.{ppm,png}`,
`build/wayland-subsurface-*.{ppm,png}`, `build/wayland-headless.ppm` and
`build/wayland-test.log`.  The log records `WL-DATA-CLIPBOARD-OK`,
`WL-DATA-DND-ENTER`, `WL-DATA-DND-ACCEPT`, `WL-DATA-PAYLOAD`,
`WL-DATA-DND-FINISHED`, `WL-DATA-ALL-OK` and every `WL-SUB-CHECK`/
`WL-SUB-ALL-OK`, plus the compositor's `WAYLAND-DATA-*`/`WAYLAND-DND-*` and
`WAYLAND-SUBSURFACE-*` lines; no payload or pixel is accepted from a log-only
assertion.

### Native ABI test: `make test-wayland-native`

`tests/wayland/native_test.py` injects the freestanding
`/bin/wayland-native` and `/bin/wlclient-native` plus the existing
`/bin/wlclient-libwayland` and its runtime into a disposable FerrumFS image,
then boots BIOS q35 with `virtio-gpu-pci` and `virtio-tablet-pci`.  It proves:

1. `WAYLAND-READY ... abi=native` after `WAYLAND-DRM card0` (native
   `open`/bounded DRM ioctl/`mmap_fd` of the dumb buffer);
2. the native wire client connects over native AF_UNIX, receives registry
   globals, binds compositor/shm/seat/output/xdg_wm_base, gets an xdg
   configure and acks it;
3. a native memfd is passed with native `SCM_RIGHTS`, mapped with
   `mmap_fd(MAP_SHARED)`, composited ARGB8888 into the DRM scanout; QMP
   screendump verifies red/green/blue/white quadrants and the magenta centre;
4. native `wl_buffer.release` and `wl_surface.frame` callback arrive;
5. native evdev absolute motion produces `wl_pointer.enter`/`motion`, a button
   press produces `wl_pointer.button`, QMP key `a` produces `wl_keyboard.key`
   with evdev code 30, and ESC produces `xdg_toplevel.close`; the client exits
   0 (`run: pid N exited (0)`);
6. the same native compositor serves the **real Linux-ABI
   `libwayland-client`** 640x480 xdg toplevel, verified through QMP pixels and
   `LIBWAYLAND-CLIENT-DONE`;
7. the native compositor also serves the static Linux-ABI two-connection
   data-device client: clipboard and QMP-driven DnD payloads flow through
   native `int 0x80` `SCM_RIGHTS` forwarding;
8. the same native compositor serves `--sub-test` and the QMP sub-surface
   stage checks (sync cache, parent/sibling stack, desync, destroy);
9. a second boot with `-vga std` and no virtio-gpu prints `WAYLAND-NODRM`,
   serves the native client headlessly (`WAYLAND-HEADLESS-COMMIT`), releases
   the buffer, exits 0, and the VBE console still renders.

Evidence: `build/wayland-native-client.{ppm,png}`,
`build/wayland-native-libwayland.{ppm,png}`,
`build/wayland-native-headless.ppm`, the
`build/wayland-subsurface-*.{ppm,png}` captures and
`build/wayland-native-test.log`.

One observed native-ABI gap: `SYS_OPEN` (8) still returns Linux `ENOENT`
(-2) for a missing VFS path, which shares the native `ENOMEM` value instead of
native `ENOENT` (-3).  The compositor uses that value only for the optional
`/dev/dri/card0` probe and treats it as "no DRM" (headless fallback); the
kernel translation is not fixed by this change.

**Explicit non-claims for the native build:** it is still the same bounded
minimal `wl_shm`/xdg-shell core.  It is not Weston, Sway, Hyprland, GNOME,
KDE, GTK or X11, does not run those binaries, and has no GBM/EGL/GLES/Vulkan,
dmabuf/PRIME, explicit sync/fences, page-flip events, popups, layer-shell,
xdg-decoration, fractional scale, primary selection, IME, touch, multiple
seats/outputs, hotplug, DRM master/auth, decorations or window-management
policy.  Subsurface M1 is shm-only, depth-bounded and has no dmabuf/YUV
offload.  The data-device M1 is selection + one DnD operation with fd payload
forwarding, not a clipboard manager.  All composition is CPU-side into one
XRGB8888 dumb buffer.  The libwayland proof is one client library, not
arbitrary toolkit compatibility; QEMU is the test machine, not a
physical-GPU claim.

## G7 M1: real libwayland-client

`make test-libwayland` builds `tests/wayland/libwayland_shm_client.c` against
vendored libwayland 1.22 and generated xdg-shell client bindings, links the
host `libwayland-client.so.0`, injects it plus libffi/libc/loader into a
FerrumFS test image, and runs it against the G6 compositor.  A standard
`wl_compositor`/`wl_shm`/`xdg_wm_base` client creates a memfd shm pool and a
640x480 xdg toplevel; the compositor maps it at 16,16 and the test verifies
the quadrants and centre through QMP pixels.  Evidence:
`build/libwayland-client.{ppm,png}` and `build/libwayland-test.log`.

This validates the G6 wire server with the real client library.  It is not
Weston/Sway/GTK/Hyprland or arbitrary toolkit compatibility.

## Deliberate gaps (not implemented, not claimed)

* The hand-written wire client and a real `libwayland-client` `wl_shm`/
  xdg-shell client are tested.  No libwayland **server** or toolkit
  (Weston/Sway/GTK/Hyprland) compatibility claim; arbitrary generated
  protocol stubs and toolkit clients are not tested.
* No GBM, EGL, GLES, Vulkan, virgl, GPU acceleration or zero-copy.
* No dmabuf, PRIME, explicit sync, fences, deadlines or page-flip events.
* Subsurface M1 exists for shm parent/child stacks (sync/desync, stack,
  position, destroy).  There are no xdg popups, layer-shell, xdg-decoration,
  fractional scale, viewporter, pointer constraints, relative pointer,
  tablet protocols or presentation-time; subsurface windows are not
  automatically clipped or given independent input regions.
* Data-device M1 exists (selection, DnD, fd forwarding) but there is no
  clipboard manager/history, primary selection, MIME conversion, input
  method, text-input or accessibility protocol.  The native Ferrum desktop
  shell does not yet expose copy/paste UI, and DnD has no hotspot or timeout.
* No multiple seats/outputs, hotplug, output configuration, VRR, HDR or
  cursor plane.
* No DRM master/auth/lease, mode setting beyond the connector's preferred
  mode, gamma, overlays or planes.
* No window decorations, server-side title bars, window menu, move/resize
  policy, edge resizing or focus-follows-mouse policy.
* No touch events, no libinput, no udev, no device grab.
* No xdg_positioner placement, no xdg popup, no constrained/maximized layout
  beyond storing the state bits and sending the output size.
* No damage tracking (full redraw), no multi-buffer queue, no frame pacing;
  release is synchronous immediately after the CPU copy.
* No session manager, D-Bus, logind, XWayland, X11, Wayland socket
  permissions/umask or filesystem socket node. FerrumOS AF_UNIX names live in
  the in-memory kernel namespace, so `/run/wayland-0` is a namespace key, not
  a VFS socket inode. Clients that insist on `stat()`-ing the socket path
  would need a VFS socket object, which does not exist yet.
