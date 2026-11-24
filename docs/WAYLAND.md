# FerrumOS Wayland: bounded `wl_shm`, subcompositor, popup, viewporter core

This document describes the **bounded `wl_shm` compositor core** in
`user/wayland/` and the wire-level clients in `tests/wayland/`.  The core now
implements `wl_data_device_manager` version 3 M1 (selection offers,
pipe-backed clipboard transfers, drag-and-drop with data offers),
`wl_subcompositor`/`wl_subsurface` M1 (synchronized/desynchronized child
surfaces, parent/sibling stacking and parent-relative composition),
`xdg_popup`/`xdg_positioner` version 1 (anchor/gravity/offset placement,
flip/slide/resize constraint adjustment, explicit grab and `popup_done`
dismissal), `wp_viewporter` (crop and destination scaling),
`wp_fractional_scale_v1` (`preferred_scale` 120/120 for the 1x output) and an
honest `wl_touch` path driven only by a real evdev multi-touch node.  It is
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
| `wl_seat` | 5 | `get_pointer`, `get_keyboard`, `get_touch`, `release`; `capabilities` (TOUCH only with a real evdev MT node), `name` |
| `wl_pointer` | 5 | `set_cursor` (accepted, no cursor plane), `release`; `enter`, `leave`, `motion`, `button`, `axis`, `frame` |
| `wl_keyboard` | 5 | `release`; `keymap` (`no_keymap` / format 0), `enter`, `leave`, `key`, `modifiers`, `repeat_info` |
| `wl_output` | 3 | `release`; `geometry`, `mode`, `scale`, `done` |
| `xdg_wm_base` | 1 | `destroy`, `create_positioner`, `get_xdg_surface`, `pong`; `ping` |
| `xdg_positioner` | 1 | `destroy`, `set_size`, `set_anchor_rect`, `set_anchor`, `set_gravity`, `set_constraint_adjustment`, `set_offset`; copied by `get_popup` and applied to popup placement |
| `xdg_surface` | 1 | `destroy`, `get_toplevel`, `get_popup`, `set_window_geometry`, `ack_configure`; `configure` |
| `xdg_toplevel` | 1 | `destroy`, `set_parent`, `set_title`, `set_app_id`, `show_window_menu`, `move`, `resize`, `set_max_size`, `set_min_size`, `set_maximized`, `unset_maximized`, `set_fullscreen`, `unset_fullscreen`, `set_minimized`; `configure`, `close` |
| `xdg_popup` | 1 | `destroy`, `grab`; `configure`, `popup_done` (v3 `reposition` is rejected: the global is version 1) |
| `wl_subcompositor` | 1 | `destroy`, `get_subsurface`; `bad_surface`, `bad_parent` |
| `wl_subsurface` | 1 | `destroy`, `set_position`, `place_above`, `place_below`, `set_sync`, `set_desync`; `bad_surface` |
| `wl_data_device_manager` | 3 | `create_data_source`, `get_data_device`; `dnd_action` enum values copy/move/ask |
| `wl_data_source` | 3 | `offer`, `destroy`, `set_actions`; `target`, `send`, `cancelled`, `dnd_drop_performed`, `dnd_finished`, `action` |
| `wl_data_device` | 3 | `start_drag`, `set_selection`, `release`; `data_offer`, `enter`, `leave`, `motion`, `drop`, `selection` |
| `wl_data_offer` | 3 | `accept`, `receive`, `destroy`, `finish`, `set_actions`; `offer`, `source_actions`, `action` |
| `wp_viewporter` | 1 | `destroy`, `get_viewport`; `viewport_exists` (0) |
| `wp_viewport` | 1 | `destroy`, `set_source`, `set_destination`; errors 0..3 (`bad_value`, `bad_size`, `out_of_buffer`, `no_surface`) |
| `wp_fractional_scale_manager_v1` | 1 | `destroy`, `get_fractional_scale`; `fractional_scale_exists` (0) |
| `wp_fractional_scale_v1` | 1 | `destroy`; `preferred_scale` (120) |
| `wl_touch` | 5 | `release`; `down`, `up`, `motion`, `frame`, `cancel` only from a real evdev MT node |

`xdg_positioner` requests are all validated: `set_size`/`set_anchor_rect`
must be positive, anchor/gravity are 0..8, and the constraint mask is 0..0x3f.
An incomplete positioner raises `xdg_wm_base.invalid_positioner` (5).  The
version-3 `set_reactive`, `set_parent_size`, `set_parent_configure` and
`xdg_popup.reposition` requests are rejected as unknown methods because the
advertised version is 1; they are never silently accepted (see the
`positioner-v3` probe).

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
* A popup's first commit without a buffer sends `xdg_popup.configure(x,y,w,h)`
  followed by `xdg_surface.configure(serial)`; the position and size come from
  the copied positioner rules and constraint adjustment.  A popup buffer
  committed before configure/ack is rejected with
  `xdg_surface.unconfigured_buffer` (3).

## xdg_popup / xdg_positioner M1

`xdg_wm_base.create_positioner` creates a mutable rule set; `get_popup`
snapshots it, so later positioner changes or `destroy` have no effect on an
existing popup.  Placement is parent-window-relative:

* The anchor rectangle is in the parent surface's window-coordinate space.
  `anchor` selects none(center), top, bottom, left, right or a corner;
  `gravity` selects the popup edge that extends from that anchor point;
  `set_offset` is added to the anchor point.
* The unconstrained position is clamped by the positioner's
  `constraint_adjustment` in protocol order: flip (4/8), slide (1/2), then
  resize (16/32).  The work area is the whole output; flip mirrors both anchor
  and gravity on that axis, and only takes effect if the mirrored position
  fits.  Resize shrinks the configured size to the output.  The final size,
  not the attached buffer size, is what the client receives in
  `xdg_popup.configure`.
* `xdg_popup.grab(seat, serial)` is accepted only before the popup is mapped,
  with a serial from the current pointer-button, key or touch press, and (for
  a nested popup) only when the parent popup itself holds an explicit grab.
  The topmost grabbing popup receives keyboard focus.  A press outside the
  popup subtree, ESC, or an explicit destroy dismisses it; the compositor
  sends `xdg_popup.popup_done` for user dismissal and unmaps the popup and its
  nested popups.
* Popup trees are bounded by the same 512-object cap.  Destroying a popup
  that still has a child popup raises `xdg_wm_base.not_the_topmost_popup` (2).
  Duplicate roles are `xdg_surface.already_constructed` (2), a parent without
  a mapped xdg role is `xdg_wm_base.invalid_popup_parent` (3), an incomplete or
  unknown positioner is `xdg_wm_base.invalid_positioner` (5), and a late grab
  is `xdg_popup.invalid_grab` (0).  `xdg_positioner` input errors use
  `invalid_input` (0) on the positioner object.
* Popups are separate root surfaces with a higher z than their parent; they
  are not clipped to the parent and have no server-side shadow.  Repositioning
  runs before each composition, so moving the parent or maximizing it carries
  its popup tree.

## Crop/scale and fractional-scale M1

`wp_viewporter.get_viewport(surface)` attaches one viewport per surface
(`viewport_exists` 0 on a duplicate).  `set_source` is 24.8 fixed-point
surface-local coordinates (all `-1.0` unsets); `set_destination` is integer
surface-local pixels (both `-1` unsets).  The state is double-buffered and
validated on `wl_surface.commit`: negative/zero values are `bad_value` (0),
fractional source without a destination is `bad_size` (1), a source rectangle
outside the attached buffer is `out_of_buffer` (2), and a request after the
surface was destroyed is `no_surface` (3).  Rendering crops the source
rectangle and nearest-neighbour scales it into the destination; a destination
size also changes the surface's logical size for composition and hit testing.

`wp_fractional_scale_manager_v1.get_fractional_scale(surface)` sends
`preferred_scale(120)` immediately and on creation only, i.e. 1.0 for the
output's `wl_output.scale` 1.  The compositor does not invent fractional
output scaling.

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
  stale offer is an `invalid_offer` protocol error if used.  Replacing or
  clearing a selection sends `wl_data_source.cancelled` to the previous
  owner (unless that source object is the one being destroyed) so ownership
  handoff is explicit; the old source must not be reused.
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
capped at 16.

`wl_region` objects are copied when `set_input_region`/`set_opaque_region` is
called, so the client may destroy the region immediately (and a later
`wl_region.add` does not retroactively change the surface).  Hit testing uses
each surface's copied input region and intersects it with every subsurface
ancestor's region: a child with no region inherits its parent's clip, and an
empty region accepts no input at that surface so the hit falls through to the
next surface in the stack.  Popup parents do not clip their popups because a
popup is a separate window.  This is the compositor's inheritance policy on
top of the core per-surface input-region state, not a new wire request.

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
  compositor computes the logical size from the buffer scale and the applied
  `wp_viewport` destination/source (`destination` if set, else the source
  rectangle size, else `buffer_width/scale`) and assigns a monotonically
  increasing z-order on the first map.
* Commits are coalesced per poll iteration and the server presents **once**.
  An ordinary commit adds the union of the old and new surface rectangles to
  a screen-space damage region; the wallpaper and every mapped surface that
  intersects that region are recomposited bottom-to-top, and pixels outside
  it are left untouched. New maps/unmaps, raises, popup placement changes and
  interactive moves mark the whole output because they change stacking or can
  move pixels outside the surface rectangle. `wl_surface.damage` and
  `damage_buffer` are validated and currently coalesced to the committed
  surface's rectangle (M1 does not yet apply sub-surface damage rectangles).
  Composition uses a nearest-neighbour source-to-destination blit, honours
  alpha for ARGB8888, applies surface offsets and buffer scale, and a clipped
  item starts its source mapping at the clipped destination index.
* The scanout is one XRGB8888 dumb buffer created through
  `/dev/dri/card0` (`CREATE_DUMB`, `MAP_DUMB`, `mmap(MAP_SHARED)`,
  `SETCRTC`). Each present calls `DIRTYFB`; `SETCRTC` binds the initial
  framebuffer. The DRM UAPI call has no clip list in this tree, so DIRTYFB
  still transfers the whole scanout buffer to the host even when only the
  damage rectangle was recomposited on the CPU. There is no page-flip event,
  fence, dmabuf or GPU command stream.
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

Pointer motion is delivered in `wl_fixed_t` coordinates relative to the
attached buffer's top-left (this matches the existing shell layer behaviour
for non-zero `wl_surface.attach` offsets; compare with strict surface-local
coordinates, which include the attach offset).  Enter/leave follow the
topmost mapped surface under the cursor; the effective input region is the
surface's own copied add/subtract rectangle list intersected with its
subsurface ancestors'.  A button press sets keyboard focus and emits
`wl_keyboard.enter`/`modifiers`. Key events carry raw evdev key codes.
Modifier state is the minimal shift/control/alt/super mask derived from key
down/up state. `wl_keyboard` declares `NO_KEYMAP` (format 0) and passes an
empty `/dev/null` fd, which the test client closes; no libxkbcommon keymap is
generated or claimed.

`wl_touch` is implemented only from a real multi-touch evdev node: `probe()`
classifies a node with `ABS_MT_POSITION_X/Y` as `Touch`, keeps
`ABS_MT_SLOT`/`ABS_MT_TRACKING_ID` state, and emits
`down`/`motion`/`up`/`frame` per `SYN_REPORT` (plus `cancel` when a touch
surface is destroyed or the touch object is released).  `WL_SEAT_CAPABILITY_TOUCH`
is set only when such a node exists.  QEMU's `virtio-tablet-pci` is a single
absolute pointer, not a multi-touch device, so the QEMU gate proves the
honest negative: no TOUCH capability and no synthesized touch events.  No
hardware multi-touch device has been validated in this repository; do not
claim touch support beyond that protocol-level evidence.

There is no cursor plane (`set_cursor` is accepted and ignored), no grab
beyond `xdg_popup.grab`, no hotplug, no multiple seats and no keyboard repeat
timer.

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
| popup tree | counted in the 512-object cap; nested popups require a parent grab; destroy is topmost-first |
| popup size / position | 1..16384 per axis (positioner), constrained to the output; no negative-size configure |
| viewport destination | 1..8192 per axis; source 1..16384 surface-local pixels (24.8 fixed) |
| touch slots | 10 evdev MT slots; one active point per slot; no touch device is synthesized |

There are no locks in the compositor event loop; all state is single-threaded
BSP userspace. Malformed/truncated messages are rejected without panics.

## Test

```
make test-wayland
make test-wayland-native
make test-wayland-clipboard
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
6. `/bin/wlclient --popup-test` opens three real xdg popups from a mapped
   toplevel by QMP button presses: basic anchor/gravity/offset at `(130,80)`,
   `flip_y` against the output bottom, and `slide_x` against the output right
   edge.  Each stage asserts the `xdg_popup.configure` values, a QMP pixel at
   the real parent-relative position, a press inside the popup that must not
   dismiss the grab, an outside click that produces `popup_done` and destroys
   the popup, and the parent pixels reappearing afterwards;
7. `/bin/wlclient --region-test` proves subsurface input-region inheritance:
   the parent starts with a left-half input region and a child at x=250
   receives no enter (no `WL-REGION-ENTER` at all), the parent accepts enter,
   the full parent region lets the child receive enter, and an empty child
   region makes the hit fall through to the parent at a point inside the
   child rectangle;
8. `/bin/wlclient --viewport-test` maps a 200x200 half-red/half-green buffer
   and asserts QMP pixels for crop `(0,0,100,100)` scaled to 300x200, a
   destination-only change to 200x100, and both unset (full buffer); a
   `wp_fractional_scale_v1.preferred_scale` of 120 is asserted;
9. `/bin/wlclient --touch-test` binds `wl_seat`, verifies the QEMU tablet
   advertises no TOUCH capability, accepts `get_touch`, observes no event for
   one second and releases it, with the compositor log reporting
   `has_touch=0`.  No touch device is faked;
10. a second client with a different palette, buffer scale 2 and attach offset
    4,8, plus the first client still visible outside the overlap;
11. evdev pointer enter/motion/button, `KEY_A` through `wl_keyboard`, ESC ->
    `xdg_toplevel.close`, clean client exit and server survival;
12. 23 protocol/shm/data/subsurface/popup/viewport/touch probes (unknown
    object, unknown opcode, bad message size, bad stride, out-of-bounds buffer,
    unsupported format, invalid DnD action mask, xdg role on a subsurface
    child, self-parent, non-sibling stack reference, positioner size/anchor
    and version-3 requests, incomplete positioner, invalid popup parent,
    duplicate role, non-topmost popup destroy, late popup grab, duplicate
    viewport/fractional-scale, bad viewport destination, unknown wl_touch
    request and a bad `ack_configure` serial) with expected error object/code
    values; and an xdg states probe;
13. abrupt client disconnect followed by a third client on the same server;
14. a second boot with `-vga std` and no virtio-gpu: `WAYLAND-NODRM`,
    headless commit, buffer release, client exit 0, VBE console still renders.

Evidence is written to `build/wayland-client1.{ppm,png}`,
`build/wayland-client2.{ppm,png}`, `build/wayland-client3.{ppm,png}`,
`build/wayland-subsurface-*.{ppm,png}`, `build/wayland-popup-*.{ppm,png}`,
`build/wayland-viewport-*.{ppm,png}`, `build/wayland-headless.ppm` and
`build/wayland-test.log`.  The log records `WL-DATA-CLIPBOARD-OK`,
`WL-DATA-DND-ENTER`, `WL-DATA-DND-ACCEPT`, `WL-DATA-PAYLOAD`,
`WL-DATA-DND-FINISHED`, `WL-DATA-ALL-OK`, every `WL-SUB-CHECK`/
`WL-SUB-ALL-OK`, `WL-POPUP-CHECK`/`WL-POPUP-DONE`/`WL-POPUP-ALL-OK`,
`WL-REGION-ENTER`/`WL-REGION-ALL-OK`, `WL-VIEWPORT-CHECK`/
`WL-VIEWPORT-OUTSIDE`/`WL-VIEWPORT-ALL-OK` and `WL-TOUCH-NONE`/
`WL-TOUCH-OK`, plus the compositor's `WAYLAND-DATA-*`/`WAYLAND-DND-*`,
`WAYLAND-SUBSURFACE-*`, `WAYLAND-POPUP-*`, `WAYLAND-VIEWPORT-*`,
`WAYLAND-FRACTIONAL-SCALE` and `WAYLAND-TOUCH*` lines; no payload or pixel is
accepted from a log-only assertion.

### Clipboard handoff and desktop test: `make test-wayland-clipboard`

`tests/wayland/clipboard_test.py` boots the native compositor plus
`ferrum-desktop` with `virtio-gpu-pci`/`virtio-tablet-pci` and runs:

1. `wl_shm_client --clipboard-self` proves the focused client that calls
   `set_selection` still receives its own `data_offer`/`selection` (the
   in-flight `wl_data_device` is visible to selection delivery), then reads
   back exactly `ferrum-clipboard-payload`;
2. `wl_shm_client --clipboard-test`, which owns two independent AF_UNIX
   connections in one process.  A sets `ferrum-selection-a`; B receives
   `data_offer`/`selection` and reads exactly those bytes through a
   compositor-forwarded pipe.  A is then refocused by an xdg-shell unmap/remap,
   B takes selection ownership with `ferrum-selection-b`, A receives the new
   offer and exact bytes, A's old source receives `wl_data_source.cancelled`,
   and B's clear produces `wl_data_device.selection(NULL)` for A plus
   `cancelled` for B's source.  The client prints `WL-CLIPBOARD-A-TO-B-OK`,
   `WL-CLIPBOARD-B-TO-A-OK`, `WL-CLIPBOARD-CANCEL-OK`,
   `WL-CLIPBOARD-CLEAR-OK` and `WL-CLIPBOARD-HANDOFF-OK`, and exits 0 only if
   every byte compares equal;
3. the desktop's `Clipboard Notes` toplevel (Meta+N) is typed to `alpha` with
   QMP key events; Ctrl+A/Ctrl+C creates a real `wl_data_source`, Ctrl+V
   forwards `wl_data_source.send` to the same client over a pipe and the
   serial state must become exactly `alphaalpha`; a QMP screendump also checks
   the Notes content pixel.  The desktop enables `SYS_GUI` while it runs so
   the kernel console no longer interprets the same keyboard stream.

`build/wayland-clipboard-notes.{ppm,png}` and
`build/wayland-clipboard-test.log` are the evidence.  The test asserts exact
payload strings and process exit codes, not just event presence.  It is a
text-only selection M1: the desktop has no DnD UI, primary selection, images,
MIME conversion, clipboard history/manager, foreign toolkit or X11 path.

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
9. the same native compositor serves `--popup-test` (three QMP-driven popup
   placements, grab, inside press, outside dismissal and `popup_done`),
   `--region-test` (subsurface input-region inheritance and fall-through),
   `--viewport-test` (crop/destination/unset QMP pixels and
   `preferred_scale` 120) and `--touch-test` (no TOUCH capability and no
   synthesized events);
10. a second boot with `-vga std` and no virtio-gpu prints `WAYLAND-NODRM`,
    serves the native client headlessly (`WAYLAND-HEADLESS-COMMIT`), releases
    the buffer, exits 0, and the VBE console still renders.

Evidence: `build/wayland-native-client.{ppm,png}`,
`build/wayland-native-libwayland.{ppm,png}`,
`build/wayland-native-headless.ppm`, the
`build/wayland-subsurface-*.{ppm,png}`, `build/wayland-popup-*.{ppm,png}`,
`build/wayland-viewport-*.{ppm,png}` captures and
`build/wayland-native-test.log`.

One observed native-ABI gap: `SYS_OPEN` (8) still returns Linux `ENOENT`
(-2) for a missing VFS path, which shares the native `ENOMEM` value instead of
native `ENOENT` (-3).  The compositor uses that value only for the optional
`/dev/dri/card0` probe and treats it as "no DRM" (headless fallback); the
kernel translation is not fixed by this change.

**Explicit non-claims for the native build:** it is still the same bounded
minimal `wl_shm`/xdg-shell core.  It is not Weston, Sway, Hyprland, GNOME,
KDE, GTK or X11, does not run those binaries, and has no GBM/EGL/GLES/Vulkan,
dmabuf/PRIME, explicit sync/fences, page-flip events, layer-shell,
xdg-decoration, primary selection, IME, multiple seats/outputs, hotplug, DRM
master/auth, decorations or window-management policy.  It has the same
version-1 `xdg_popup`/`xdg_positioner`, `wp_viewporter`,
`wp_fractional_scale_v1` and shm-only `wl_touch` implementation as the Linux
build; fractional scaling is fixed at 120/120 and QEMU exposes no
multi-touch node, so no hardware touch claim is made.  Subsurface M1 is
shm-only, depth-bounded and has no dmabuf/YUV offload.  The data-device M1 is
selection + one DnD operation with fd payload forwarding, not a clipboard
manager.  All composition is CPU-side into one XRGB8888 dumb buffer.  The
libwayland proof is one client library, not arbitrary toolkit compatibility;
QEMU is the test machine, not a physical-GPU claim.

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
  position, destroy).  Popups are version-1 xdg-shell only: no
  `xdg_popup.reposition`/`set_reactive`, no layer-shell, xdg-decoration,
  pointer constraints, relative pointer, tablet protocols or
  presentation-time.  The compositor implements input-region inheritance for
  subsurfaces as a policy, but there is no clipping of child pixels, no
  window-geometry-based popup placement beyond surface-local positioners and
  no server-side decoration.
* `wp_viewporter` and `wp_fractional_scale_v1` exist for 1x shm surfaces;
  there is no fractional output mode, no dmabuf viewport, no
  `set_buffer_transform`/scale combination beyond nearest-neighbour, and no
  guarantee that toolkits with their own fractional-scale policy will agree
  with 120/120.
* `wl_touch` is implemented for a real evdev MT node only.  QEMU's
  virtio-tablet is not one, so the gate proves the no-capability/no-event
  path; no physical touch hardware has been validated and there is no
  gesture, palm-rejection or multi-device touch policy.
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
* No libinput, no udev, no device grab; touch exists only for a real evdev
  MT node and no touch hardware has been validated.
* Popup placement is M1: the work area is the whole output, nested popups are
  shm-only, and there is no server-side menu shadow/animation.  Maximized
  layout still only stores the state bits and sends the output size.
* No damage tracking (full redraw), no multi-buffer queue, no frame pacing;
  release is synchronous immediately after the CPU copy.
* No session manager, D-Bus, logind, XWayland, X11, Wayland socket
  permissions/umask or filesystem socket node. FerrumOS AF_UNIX names live in
  the in-memory kernel namespace, so `/run/wayland-0` is a namespace key, not
  a VFS socket inode. Clients that insist on `stat()`-ing the socket path
  would need a VFS socket object, which does not exist yet.
