# Wayland, Hyprland and Linux desktop environments

**Status: none of Hyprland, Sway, Weston, GNOME, KDE, Xfce or GTK applications
run on FerrumOS today.** The working desktop is the in-tree, ring-3
`/bin/desktop` (software-rendered, no allocator). It is not a Wayland or X11
compositor and cannot host Linux desktop binaries.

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
| Filesystem | FerrumFS1, FAT32 and FFS2 (RO/RW/snapshots) via the mount table; initrd, heap `/tmp` |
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
of megabytes, which is why the old 16 MiB FerrumFS image was a blocker. The
filesystem is now 384 MiB with a 256 MiB per-file cap, so storage is no longer
the first-order wall; the missing kernel/display stack still is.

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
