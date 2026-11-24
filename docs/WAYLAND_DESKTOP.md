# Wayland, Hyprland and Linux desktop environments

**Status: none of Hyprland, Sway, Weston, GNOME, KDE, Xfce or GTK applications
run on FerrumOS today.** The working desktop is the in-tree, ring-3
`/bin/desktop` (software-rendered, no allocator). It is not a Wayland or X11
compositor and cannot host Linux desktop binaries.

**Native desktop M1 update:** a bounded native FerrumOS toolkit and shell now
run as ordinary Wayland clients on the native `wl_shm`/xdg-shell compositor;
see `docs/DESKTOP.md` and the protocol delta at the end of this document.
That is a FerrumOS-native desktop, not GTK/Qt/Hyprland/Wayland-session
compatibility.

Updated 2026-11-22: the Unix-socket/memfd/PTY/epoll blockers, the
evdev/devtmpfs layer and DRM/KMS M1 (dumb buffers/page flip) are **merged**.
A59 additionally exposed AF_UNIX/`SCM_RIGHTS`, `memfd_create`, `mmap_fd`,
native DRM/evdev ioctls and `poll` through the **native** `int 0x80` table.
The G6 `wl_shm`/xdg-shell compositor core now has a freestanding native build
(`/bin/wayland-native`, `make test-wayland-native`) as well as the original
Linux-ABI build.  This still does not make Hyprland, Sway, Weston, GTK or a
Linux desktop session run: GBM/EGL, libinput/udev sessions, D-Bus/logind,
wlroots/smithay and toolkit clients are absent, and the compositor remains a
bounded minimal core rather than a desktop.

This document records the measured dependency surface and the order in which
the blockers have to be removed. It is a plan, not a claim.

## 1. What FerrumOS actually provides

| Layer | Current state |
|---|---|
| Framebuffer | 32 bpp linear framebuffer, one full-screen backbuffer |
| Input | PS/2 keyboard/mouse and virtio-tablet absolute pointer, private `InputEvent` queue |
| Userspace | freestanding Rust, `int 0x80`, static ET_EXEC |
| Linux ABI | static/dynamic/PIE glibc, in-tree ld.so, low 4–16 MiB window |
| Filesystem | FFS2 (RO/RW/snapshots) and FAT32 via the mount table; initrd, heap `/tmp` |
| Networking | polled e1000, IPv4, ARP/ICMP/UDP/DNS/TCP client; AF_UNIX + `SCM_RIGHTS` |
| Graphics API | none (no DRM, no GBM, no EGL/GLES, no Vulkan); VBE framebuffer only |
| Device model | `/dev` devtmpfs + `/dev/input/event*` evdev and `/dev/null`/`zero`/`full`/`random`/`urandom`/`ptmx` **merged**; no udev/netlink; no `/dev/dri` yet |
| IPC | pipes, Unix sockets, `SCM_RIGHTS`, memfd, PTY, epoll/eventfd/timerfd; no D-Bus |

## 2. Measured dependency inventory

### Hyprland

Hyprland is not packaged in Ubuntu 24.04 (noble), so this uses the upstream
dependency list and its own subprojects:

* Core: `aquamarine` (DRM/GBM/EGL backend), `hyprutils`, `hyprlang`,
  `hyprgraphics`, `hyprcursor`, `hyprwayland-scanner`, `hyprwire`,
  `hyprtoolkit`/Qt utils.
* Graphics: `libdrm`, `libgbm`, `EGL`, `GLESv2`, `pixman`, `libliftoff`,
  `libdisplay-info`, `vulkan` (optional renderer), `glslang`.
* Wayland: `wayland-server`, `wayland-client`, `wayland-protocols`,
  `wayland-scanner`.
* Input/session: `libinput`, `libevdev`, `libudev`, `libseat` (+ `seatd` or
  logind), `libxkbcommon`, `xkb-data`.
* Text/UI: `cairo`, `pango`, `pangocairo`, `fontconfig`, `freetype`.
* Compatibility: XWayland/XCB libraries for X11 clients.

That is not a single binary: it is a compositor plus a userspace stack that
expects a Linux session bus, logind, udev events, DRM master, GBM buffers and
an EGL implementation.

### Measured package sizes on the host (Ubuntu 24.04, `apt-cache show`)

| Package | Installed size |
|---|---|
| `sway` | 927 KiB |
| `weston` | 4,805 KiB |
| `libinput10` | 371 KiB |
| `libdrm2` | 124 KiB |
| `libgbm1` | 110 KiB |
| `libegl1` | 99 KiB |
| `libgles2` | 105 KiB |
| `libxkbcommon0` | 309 KiB |
| `libseat1` | 83 KiB |
| `libudev1` | 314 KiB |
| `wayland-protocols` | 657 KiB |

These are only the small shim libraries. Mesa's DRI/GBM/EGL drivers,
fontconfig/freetype, Pango/Cairo, D-Bus and the compositor itself add hundreds
of megabytes, which is why the old 16 MiB image was a blocker. The data
filesystem is now a 384 MiB FFS2 partition without the old 256 MiB per-file
cap, so storage is no longer the first-order wall; the missing kernel/display
stack still is.

### Sway / Weston

Both are far smaller targets than Hyprland and both have a headless backend:

* `weston --backend=headless-backend.so --width=1024 --height=768` needs
  Wayland server, `wl_shm`, EGL/GLES (or the pixman renderer), libinput for
  real input, xkbcommon.
* `WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 sway` needs wlroots,
  libinput, libdrm/GBM/EGL for its renderer, xkbcommon, udev.

A headless compositor rendered into shared memory is the realistic first
Linux-DE milestone. It does not require a DRM driver: it can present through
`wl_shm` and a FerrumOS-side screen-copy path. A DRM/KMS backend comes next.

## 3. Kernel/ABI blockers, in dependency order

1. **Processes and threads** — `clone`, real `futex`, per-thread TLS/FS base,
   `exit_group`, robust futex, `tgkill`. Work is in progress; nothing else in
   this list is meaningful without it.
2. **Large VM** — high/file-backed `mmap` for libxul-sized objects. Work is in
   progress.
3. **Unix-domain sockets** — `AF_UNIX`, `SOCK_STREAM`/`SOCK_SEQPACKET`,
   `SCM_RIGHTS`, `SO_PEERCRED`, abstract namespace. Wayland's protocol is a
   Unix socket; D-Bus and logind use it too.
4. **Polling primitives** — `epoll_create1`/`epoll_ctl`/`epoll_wait`,
   `eventfd2`, `timerfd_create`/`settime`/`gettime`, `signalfd4`, `poll`/`ppoll`.
5. **Shared memory** — `memfd_create`, `MAP_SHARED`, file sealing, and a way
   for two processes to share the same physical pages. `wl_shm` and GTK/Cairo
   depend on this.
6. **DRM/KMS** — `/dev/dri/card0` with `DRM_IOCTL_MODE_GETRESOURCES`,
   `GETCONNECTOR`, `GETCRTC`, `CREATE_DUMB`, `MAP_DUMB`, `ADDFB`,
   `PAGE_FLIP`, plus GEM handles. Hyprland's Aquamarine and wlroots' DRM
   backend will not initialize without it.  **M1 exists** (virtio-gpu,
   resources/connector/CRTC/encoder, dumb mmap, DIRTYFB and synchronous
   SETCRTC/PAGE_FLIP); see `docs/DRM_KMS.md`.  `ADDFB`/GEM handles, flip
   events, master/auth, GBM and physical GPU drivers are still missing.
7. **evdev + udev** — `/dev/input/eventN` with `EVIOCGBIT`/`EVIOCGABS`/
   `EVIOCGRAB`, and a netlink `NETLINK_KOBJECT_UEVENT` source so libinput can
   enumerate devices. A static `/dev` without hotplug is not enough for
   libinput's udev backend.
8. **Session layer** — `seatd` or logind over D-Bus, `XDG_RUNTIME_DIR`, DRM
   master handoff, `sd_notify`.
9. **Signals and job control** — `rt_sigaction`, `rt_sigprocmask`, `signalfd`,
   `wait4`, `execve`, process groups/sessions. Compositors spawn and reap
   clients and handle SIGCHLD/SIGUSR1.
10. **Graphics userspace** — Mesa software rasterizer exposed through
    GBM/EGL/GLES, or a tiny EGL/GLES implementation. `llvmpipe` still needs a
    GBM/DRM surface; a pure `wl_shm` compositor avoids it initially.

## 4. Staged gates and acceptance tests

Each gate must produce a command transcript in this repository before it can
be called done.

| Gate | Deliverable | Acceptance evidence |
|---|---|---|
| G0 | `clone`/futex/TLS | **PASS** — static pthread test prints `THREADS-OK 40000` and exits 0 |
| G1 | high/file-backed mmap | **PASS** — 64 MiB anonymous + 2 MiB file map above 4 GiB, checksum OK |
| G2 | Unix sockets + memfd | **PASS** — two Linux processes exchange a 1 MiB `memfd` over `AF_UNIX` with `SCM_RIGHTS` |
| G3 | epoll/eventfd/timerfd | **PASS** — one process multiplexes a pipe, timer and socket; no busy loop |
| G4 | evdev + udev | evdev **PASS and merged** (`2114fb5e`); udev/netlink still absent |
| G5 | DRM dumb buffer | **PASS and merged** (`5e13e1c6`) — virtio-gpu 1280x800 dumb buffer, mmap, SETCRTC/DIRTYFB/flip, QMP-verified quadrants |
| G6 | minimal Wayland compositor | **PASS and merged** (`8fd26159`) — hand-written `wl_shm`/xdg-shell wire server; QMP-verified 1280x800 composited client pixels, two clients, scale/attach, evdev input and no-DRM fallback; Linux-ABI static compositor/client. **Native ABI port** (`nativewayland`): the same core builds `no_std` at 1 TiB with only `int 0x80`/native syscalls (AF_UNIX 33/69/70/71, `sendmsg`/`recvmsg`+`SCM_RIGHTS` 72/73, `memfd` 74, `mmap_fd` 75, `poll` 76, `ioctl` 58, `open`/`read`/`close`), serving a native Rust wire client and the real `libwayland-client`; `make test-wayland-native` verifies DRM/QMP pixels, native evdev input and the no-DRM fallback. |
| G7 | Weston/Sway + real libwayland client | **M1 PASS** (`0d6661a3`) — a real `libwayland-client` `wl_shm`/xdg-shell client maps at 16,16 640x480 on the G6 compositor with QMP-verified quadrants (`make test-libwayland`; also served by the native compositor in `make test-wayland-native`). Weston/Sway, GBM/EGL, GTK, Hyprland and toolkit clients are not started. |
| G8 | GTK3 | not started — `gtk3-demo` or a GTK hello window maps and paints |
| G9 | Hyprland | not started — Hyprland creates an output and accepts a terminal client |
| G10 | Firefox | version-only — `firefox-bin --version` passes; headless rendering/windowed UI do not |

## 5. Why Hyprland is the hardest target

* It does not use wlroots; it uses its own Aquamarine backend, which assumes
  DRM/GBM/EGL and a seat/session manager.
* It pulls the Hypr ecosystem libraries (`hyprlang`, `hyprutils`,
  `hyprgraphics`, `hyprcursor`, `hyprwire`, `hyprtoolkit`) on top of the
  standard GTK/Pango/Cairo/fontconfig stack.
* Its configuration language and runtime expect a writable home directory,
  `XDG_RUNTIME_DIR`, D-Bus, portals and a login session.
* Even with a working DRM device, Mesa's GBM/EGL path must be ported or
  replaced; a raw framebuffer is not enough.

Sway/Weston are the correct first Linux compositors: they are smaller, have
headless backends, and exercise the same Wayland/xkb/libinput/shm surface that
Hyprland needs. Once Sway runs, Hyprland's remaining gaps are its private
libraries and Aquamarine, not the basic Wayland model.

## 6. What will not be claimed

* Running Hyprland is **not** "support for Hyprland" until the G9 acceptance
  test passes on FerrumOS.
* The in-tree desktop is not a Wayland compositor, even after it gains
  taskbars and window controls.
* QEMU is only the test machine. No Linux VM, container or compatibility
  layer is used to run these binaries.

## 7. References

* Hyprland installation/dependency list:
  <https://wiki.hypr.land/getting-started/installation>
* Hyprland `meson.build` (Aquamarine, hyprutils, hyprlang, hyprgraphics):
  <https://code.hyprland.org/hyprwm/Hyprland/src/tag/v0.46.0/meson.build>
* wlroots backends (DRM, libinput, headless):
  <https://gitlab.freedesktop.org/wlroots/wlroots>
* Wayland `wl_shm` protocol and `wayland-server`:
  <https://wayland.freedesktop.org/docs/html/>
* Linux DRM/KMS ioctl reference:
  <https://www.kernel.org/doc/html/latest/gpu/drm-kms.html>

---

# Native desktop M1: implemented protocol and policy delta

Updated for the native desktop milestone.  The feasibility analysis above
still applies to Hyprland/Sway/Weston/GNOME/KDE/GTK and Linux desktop
sessions.  What *is* now implemented and tested is a bounded native
FerrumOS toolkit and shell on the G6 compositor; see `docs/DESKTOP.md` for
the user-facing description and evidence.

## Unchanged wire surface

No global was added and no non-standard protocol exists.  The desktop uses:

| Global | Version | Use |
|---|---:|---|
| `wl_compositor` | 4 | surfaces, regions; no subsurfaces |
| `wl_shm` | 1 | ARGB8888/XRGB8888 memfd pools |
| `wl_seat` | 5 | pointer + keyboard; no touch events |
| `wl_output` | 3 | one output's mode/scale |
| `xdg_wm_base` | 1 | xdg_surface + xdg_toplevel; no popups |

`xdg_surface.get_popup` remains an implementation error.  There is no
layer-shell, xdg-decoration, xdg-activation, foreign-toplevel, data-device,
primary-selection, screencopy, viewporter or fractional-scale protocol.

## Deliberate policy changes

### Stable z-order

G6 assigned a fresh z on every commit, so a clock/panel redraw could jump
above windows.  M1 assigns z only on first map or explicit raise.  A mapped
surface's `WAYLAND-COMMIT ... z=N` stays constant; `WAYLAND-RAISE` logs an
intentional change.  A role-less shell layer is never raised by a click, so
clicking wallpaper or the panel cannot hide application windows.

### Click-to-raise and focus

A pointer press hit-tests the topmost mapped surface, sets keyboard focus and,
only if the surface has an xdg_toplevel role, assigns a fresh z and redraws.
A newly mapped toplevel receives `wl_keyboard.enter`.  If the focused surface
is destroyed or its client disconnects, the compositor focuses the highest
mapped surface.  This keeps shell shortcuts alive when only the panel remains.
This is compositor policy; no request or event was added.

### Interactive move grab

`xdg_toplevel.move(seat, serial)` (opcode 5) is accepted only when a left
button is down, pointer focus is the requesting client's surface, and that
surface has the requesting toplevel role.  The compositor stores a bounded
`(client, surface, dx, dy)` grab, moves the surface with pointer motion
(clamped to keep 64x32 px reachable), keeps pointer focus on the grabbed
surface, redraws and logs `WAYLAND-MOVE`.  Left release clears the grab and
logs `WAYLAND-GRAB-END`.  There is no resize grab, edge detection or
focus-follows-mouse.

### Maximize/unmaximize/fullscreen configure

`set_maximized`/`set_fullscreen` save the position, move the toplevel to
`(0,0)`, send `xdg_toplevel.configure(output_w, output_h, [state])` followed
by `xdg_surface.configure(serial)`, and redraw.  The unset counterpart
restores the saved position and sends `configure(0, 0, [])`.  There is no
server-side titlebar, decoration geometry, drag-to-edge tiling or edge resize.
The client must ack and resize its shm buffer; the desktop toolkit does so and
is tested through `Meta+M`.

### Keyboard snapping

On the focused mapped xdg_toplevel the compositor consumes only
`Super+Left`, `Super+Right`, `Super+Up` and `Super+Down`.  It keeps one saved
floating rectangle and a snap state per toplevel.  Left/Right move the
surface to `(0,0)`/`(output_w/2,0)` and configure `output_w/2 x output_h`
with no maximized state.  Up moves to `(0,0)` and configures the full output
with `XDG_STATE_MAXIMIZED`.  Down restores the saved position and size with
no states.  The saved rectangle survives Left/Right/Up transitions, so Down
returns to the pre-snap floating window.  `xdg_toplevel.move` (and a client
`resize` request) clears the snap state.  Non-arrow keys and all other Super
chords are still forwarded to the focused client; both the consumed arrow
press and its matching release are swallowed.  There is no drag-to-edge
snap, multi-output placement or compositor workspace protocol.

### Unmap and stale pixels

Attach-NULL no longer clears `mapped` before commit.  Commit with no buffer
clears it and redraws if the surface was mapped.  Destroying a buffer that is
still attached also redraws.  This is required for close boxes and for
unmapping the launcher overlay; the test checks the revealed pixels.

### Initial placement

`xdg_surface.get_toplevel` reserves the top 48 logical pixels for a shell panel
and cascades at `(16 + 32*(i%4), 48 + 32*(i%4))`.  The index is the
compositor's toplevel counter; clients cannot set toplevel positions.  After
that, the standard move grab is the only reposition operation.  The older
G6/libwayland sentence "maps it at 16,16" predates this policy; those tests
read `WAYLAND-MAP` dynamically and still pass.

## Desktop client sequence

Per window: `get_registry`/`sync`, bind globals, `create_surface`,
`get_xdg_surface`, `get_toplevel`, `set_title`/`set_app_id`, no-buffer commit,
receive toplevel + xdg configure, `ack_configure`, create a memfd, pass it in
`wl_shm.create_pool` with `SCM_RIGHTS`, `create_buffer` XRGB8888,
`attach`/`damage_buffer`/`commit`, then `wl_buffer.release` and redraw in
place.  The toolkit also handles subsequent nonzero configure sizes by
allocating a new shm buffer, and `0,0` by restoring the window's base size.

`wl_pointer.enter`/`motion` carry surface-local `wl_fixed_t`; titlebar press
sends `xdg_toplevel.move(seat, serial)`, close-box press unmaps/destroys the
toplevel, and `wl_keyboard.enter`/`leave` drives active-window highlighting.
Keys are raw evdev codes with the G6 shift/control/alt/super modifier mask;
there is no libxkbcommon keymap.

## Launcher overlay (not a popup, not layer-shell)

The launcher is a role-less `wl_surface` at `(0,0)` with a full-screen
ARGB8888 buffer, mapped after existing windows so it receives the newest z.
A `wl_region` input region equal to the menu rectangle lets clicks outside
the menu pass through to the window below.  Transparent pixels (`alpha == 0`)
outside the menu show the desktop.  The shell unmaps/destroys the layer when
an item is chosen or a click lands outside.  There is no keyboard grab,
popup positioning, nested menu or dismiss-on-focus-loss event.

## Bounds added by the toolkit

| Bound | Value |
|---|---:|
| windows per desktop | 4 |
| desktop objects | 256 |
| desktop shm buffer | 16 MiB |
| desktop RX buffer | 256 KiB |
| pending fds | 8 |
| event queue | 256 |
| text input | 48 bytes |
| text console lines | 10 |

A protocol error prints `DESKTOP-PROTOCOL-ERROR` and exits nonzero; a missing
configure is bounded by a 5 s timeout.  Every shm size/dimension and every
canvas pixel write is bounds-checked.

## What this does not change

Hyprland, Sway, Weston, GNOME, KDE, Xfce, GTK, Qt and X11 still do not run:
there is no GBM/EGL/GLES/Vulkan, dmabuf/PRIME, libinput/udev session,
D-Bus/logind, wlroots/smithay, layer-shell, xdg-decoration, clipboard/
data-device, IME/accessibility, multi-output/hotplug or session manager.
Composition is CPU-side into one XRGB8888 dumb buffer.  QEMU is the test
machine, not a physical-hardware or GPU claim.
