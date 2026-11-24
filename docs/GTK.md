# GTK3, GTK4, WebKitGTK and the Firefox prerequisite stack

This document separates **proven on FerrumOS** from **not attempted** and
**blocked**.  Nothing here claims that Firefox, Zen or WebKitGTK runs with a
window.  The GTK programs in the guest are the host's real dynamically-linked
GTK3/GTK4 ELF files, loaded by FerrumOS's own Linux ABI; QEMU TCG is only the
test machine.  The compositor is the shipped `user/wayland` binary, not a
test fixture.

## Result in one table

| item | state | evidence / first failure |
|---|---|---|
| GTK3 ELF + `ldd` closure (69 entries) | **proven** | `gtk3-hello` loads through the in-tree ld.so and resolves every library |
| GTK4 ELF + closure (69 entries) | **proven** | same, `gtk4-hello` |
| GTK3 on the **shipped compositor**, BIOS | **proven** | `WAYLAND-KEYMAP ... format=1`, `GTK3-MAP-OK`, 480x240 commit, `GTK3-MAIN-EXIT`; QMP pixels |
| GTK3 on the **shipped compositor**, UEFI | **proven** | same markers under OVMF; QMP pixels |
| GTK4 on the **shipped compositor**, BIOS | **proven** | `WAYLAND-BIND ... wl_data_device_manager version=3`, `GTK4-INIT-OK`, map/commit/exit; QMP pixels |
| GTK4 on the **shipped compositor**, UEFI | **proven** | same under OVMF; two configure serials acknowledged without a mismatch |
| Host GTK baseline | **skipped on this host, by design** | the shipped compositor opens the absolute guest path `/disk/share/xkb/us.xkb`; see below |
| X11 backend | **blocked at the display server** | no X server, no `/tmp/.X11-unix/X0`; `GTK3-INIT-FAIL` with `GDK_BACKEND=x11` |
| Broadway backend | **blocked** | `broadwayd` needs an AF_INET `bind`/`listen`/`accept` server; FerrumOS has AF_INET client sockets but no AF_INET server path |
| D-Bus session/logind/portals | **not present as a desktop service** | the probes set `DBUS_SESSION_BUS_ADDRESS=disabled:`; GTK3/4 render without a bus, but settings/portals/accessibility/logind are not claimed |
| WebKitGTK 4.1 / WebKit2 | **not attempted** | 91 MiB `libwebkit2gtk-4.1.so`, 64 direct `DT_NEEDED`, 128-line closure, Web/Network/GPU processes, GBM/EGL, seccomp and namespaces |
| Firefox / Zen window | **not claimed** | GTK3 is one prerequisite; the browser still needs the items below |

## Measured guest window (BIOS, shipped compositor)

```text
WAYLAND-DRM card0 mode=1280x800 pitch=5120 fb=1
WAYLAND-KEYMAP-FILE path=/disk/share/xkb/us.xkb size=64756
WAYLAND-READY socket=/run/wayland-0 mode=1280x800 drm=1 keyboard=1 pointer=1
WAYLAND-BIND client=0 name=6 interface=wl_data_device_manager version=3 id=8
WAYLAND-SEAT client=0 caps=3 pointer=true keyboard=true
WAYLAND-KEYMAP client=0 format=1 size=64756 fd=8
GTK3-INIT-OK display=/run/wayland-0 type=GdkWaylandDisplay
GTK3-SHOW-OK visible=1
GTK3-MAP-OK 480x240
WAYLAND-TOPLEVEL client=0 id=18 surface=16 x=16 y=48
WAYLAND-CONFIGURE client=0 toplevel=18 xdg=17 serial=5 0x0 states=[]
WAYLAND-ACK client=0 xdg=17 serial=5
GTK3-DRAW-OK 1 480x214
WAYLAND-COMMIT client=0 surface=16 buffer=19 480x240 attach=0,0 pos=16,48 z=1 serial=7
WAYLAND-MAP client=0 surface=16 x=16 y=48 w=480 h=240 scale=1
GTK3-MAIN-EXIT draw=2 mapped=1
```

GTK4 against the same compositor, on the same boot after GTK3 exits:

```text
WAYLAND-BIND client=0 name=6 interface=wl_data_device_manager version=3 id=8
WAYLAND-KEYMAP client=0 format=1 size=64756 fd=8
GTK4-INIT-OK display=/run/wayland-0 type=GdkWaylandDisplay
GTK4-MAP-OK
WAYLAND-TOPLEVEL client=0 id=17 surface=15 x=48 y=80
WAYLAND-CONFIGURE client=0 toplevel=17 xdg=16 serial=14 0x0 states=[]
WAYLAND-CONFIGURE client=0 toplevel=17 xdg=16 serial=15 0x0 states=[]
WAYLAND-ACK client=0 xdg=16 serial=14
WAYLAND-ACK client=0 xdg=16 serial=15
GTK4-DRAW-OK 1 480x222
WAYLAND-COMMIT client=0 surface=15 buffer=18 480x240 attach=0,0 pos=48,80 z=2 serial=17
GTK4-MAIN-EXIT draw=1 mapped=1
```

The UEFI boot produces the same GTK3/GTK4 markers through OVMF.  In every run
the test rejects `pool resize beyond mapping`, `pool resize remap failed`,
`ack_configure serial mismatch`, GTK4's `does not provide one or more of the
required interfaces`, and any `WAYLAND-ERROR`.

## What the shipped compositor now provides

G6 was the earlier bounded `wl_shm`/xdg-shell compositor.  The shipped
compositor used by `make test-wayland` now has the four toolkit-facing pieces
that used to require a test-only fixture patch:

* **`wl_shm_pool.resize`** remaps the client pool from the retained fd and
  validates the new size.  `libwayland-cursor` grows its short-lived cursor
  pool; GTK3 no longer stops during `gtk_init_check`.
* **`wl_data_device_manager` v3** is exported.  `create_data_source` and
  `get_data_device` are accepted as bounded inert objects; no clipboard or DnD
  payload is exchanged.  GTK4 treats the global as required and now reaches
  `GTK4-INIT-OK`.
* **A real XKB_V1 keymap** is opened from `/disk/share/xkb/us.xkb` at startup
  and sent with `format=1` and a real ancillary fd.  The image stages the
  64,756-byte `tests/gtk/fixtures/us.xkb`.  If the file is absent the
  compositor falls back to `NO_KEYMAP`; the GTK test would then fail the
  `format=1` assertion instead of treating a blank keymap as success.
* **Multiple pending xdg configure serials** are tracked.  GTK4 may ack an
  older configure after a newer one was sent; the shipped compositor accepted
  two serials in the measured run instead of disconnecting.

The guest test asserts the keymap file load, the per-client `format=1`
keymap, GTK3 map/draw/commit/exit, GTK4's `wl_data_device_manager` bind,
map/draw/commit/exit, and the QMP pixels.  There is no fixture build and no
patch to `user/wayland` in `tests/gtk/` any more.

## Host baseline

`tests/gtk/gtk_test.py --mode host` is an optional protocol baseline.  The
shipped compositor hardcodes the absolute guest path
`/disk/share/xkb/us.xkb`; it has no keymap-path option.  On this host `/disk`
does not exist and cannot be created without root, and unprivileged user
mount namespaces are disabled by the host policy.  The test therefore skips
the host phase with a printed reason rather than creating a bind mount,
editing `user/wayland`, or adding an `LD_PRELOAD` shim.  If a host already has
a valid `/disk/share/xkb/us.xkb`, and `/dev/dri/card0` is not writable (there
is no `--headless` flag), the same shipped binary and the same GTK probes run
on the host.  The BIOS and UEFI runs are the authoritative evidence either
way.

No `MALLOC_MMAP_THRESHOLD_` (or other malloc) workaround is used.  The kernel
`brk` cap below the in-tree ld.so at `0xE00000` is the real fix, and the
launcher uses a normal glibc heap.

## What is already sufficient for a GTK window

* glibc 2.39, ld.so, static/dynamic/PIE loading, TLS, pthreads, futex.
* Linux `mmap` (high arena, file-backed private mappings), `mprotect`,
  `munmap`, `brk`, `memfd_create`, `SCM_RIGHTS`, AF_UNIX sockets,
  `epoll`/`eventfd`/`timerfd`, `poll`.
* DRM/KMS dumb buffers and scanout through `virtio-gpu-pci`
  (`/dev/dri/card0`); QMP screenshots at 1280x800.
* GTK3/GTK4's **cairo** rendering path over `wl_shm`; no EGL/GBM/GL is
  needed for the proven window.  `GDK_GL=disable` and `GSK_RENDERER=cairo`
  are set by the launcher.
* fontconfig + freetype + the curated DejaVu/Noto/Droid collection, staged
  under `/disk/fonts`, with `/disk/etc/fonts/fonts.conf` aliases for
  sans-serif, serif, monospace and system-ui.
* xkb-data for GTK3's initial `xkb_keymap_new_from_names("evdev","pc105","us")`,
  plus the compositor's real XKB_V1 keymap.
* glibc gconv modules for the log/iconv path (`GCONV_PATH=/disk/lib/gconv`).
* `C` locale (`LANG=C`, `LC_ALL=C`); there is no locale-archive in the guest.
  GTK renders ASCII labels correctly; non-ASCII locale support is not claimed.
* D-Bus is disabled (`DBUS_SESSION_BUS_ADDRESS=disabled:`).  The window path
  does not need a session bus.  This is not a D-Bus/portal claim.

The guest uses a static test launcher because the kernel shell has no
per-command environment; it sets `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`,
`HOME`, `FONTCONFIG_FILE`, `XKB_CONFIG_ROOT`, `GCONV_PATH` and the documented
environment, then `execve`s the real GTK binary.

## WebKitGTK (WebKit2) assessment

Inspected on the host, not run on FerrumOS:

* `libwebkit2gtk-4.1.so.0` is **91 MiB** with **64 direct `DT_NEEDED`**
  entries and a **128-line `ldd` closure**.
* Direct dependencies include GTK3/GDK3, `libsoup-3.0`, JavaScriptCore,
  `libgbm`, `libdrm`, `libwayland-server`, `libwayland-egl`, `libEGL`
  (through the graphics stack), `libseccomp`, `libsecret`, `libmanette`,
  GStreamer (`gstgl`, `gstvideo`, `gstaudio`), ICU 74, libxml2, libxslt,
  SQLite, WebP, JPEG/PNG and `libsystemd`.
* The installed `WebKitWebProcess`, `WebKitNetworkProcess` and
  `WebKitGPUProcess` launchers are small, but each execs a 91 MiB WebKit
  image and expects a multi-process sandbox.
* FerrumOS now has the GTK3 window prerequisite on the shipped compositor,
  but WebKit additionally needs a larger file-backed page cache,
  `clone3`/process spawning at browser scale, seccomp BPF filters,
  user/PID/net namespaces, `/proc` and `/sys` content, a writable
  profile/cache, D-Bus portals and logind (or a documented unsandboxed
  path), plus EGL/GBM or a proven software GL path.  FerrumOS has strict
  seccomp/no-new-privs but **no filter BPF and no namespaces**; WebKit's
  normal sandbox cannot be claimed.
* WebKitGTK is therefore **not started** here.

## Firefox / Zen prerequisite list

Already demonstrated for a GTK3 window (shipped compositor, real kernel
`brk` fix, no malloc workaround):

| prerequisite | state |
|---|---|
| glibc/PIE/ld.so + 69-library GTK closure | proven for GTK3; Firefox's `libxul` is 181.6 MiB and needs demand paging/file cache |
| Wayland client + `wl_shm`/xdg-shell + toolkit globals | GTK3 and GTK4 proven on the shipped compositor |
| fontconfig/freetype/DejaVu+Noto+Droid | proven in the GTK window; six families plus CJK fallback |
| profile/writable storage | FFS2 writable; Firefox headless already writes a profile/screenshot in `docs/FIREFOX.md` |
| GTK3 | proven on the shipped compositor |
| X11 | **absent**; Firefox must use its Wayland/GTK path, not X11 |
| D-Bus session/logind/portals | **absent**; Firefox can start with sandbox/portal disables but not as a desktop browser |
| NSS CA store/certificates | **not provided**; a real profile needs a writable NSS DB and CA bundle |
| locale/timezone | C locale only; no locale-archive/tzdata claim |
| seccomp/namespaces/sandbox | seccomp/no-new-privs only; no BPF filters, no user namespaces |
| EGL/GBM/WebRender | no EGL/GBM/GL; GTK cairo works, Firefox WebRender's GPU path does not |
| process spawning/IPC | fork/exec/SCM_RIGHTS/AF_UNIX exist; Chromium IPC at Firefox scale is not proven |

The measured Firefox material remains `compat/docs/FIREFOX_FEASIBILITY.md`
and `compat/artifacts/` (331 MiB bundle, 90 libraries, 181.6 MiB `libxul`,
100 syscalls in the host headless run).  The GTK window does **not** change
the Firefox verdict.

## Reproduce

Host packages: `gcc`, `pkg-config`, `libgtk-3-dev`, `libgtk-4-dev`,
`xkb-data`, `python3`, QEMU, OVMF for UEFI.

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
make test-gtk                 # BIOS + UEFI; host baseline skipped here
python3 tests/gtk/gtk_test.py --mode host
python3 tests/gtk/gtk_test.py --mode bios
python3 tests/gtk/gtk_test.py --mode uefi
```

Evidence written by the test:

* `build/gtk-test.log` — orchestration and PASS/FAIL lines;
* `build/gtk-bios.log`, `build/gtk-uefi.log` — full serial transcripts;
* `build/gtk3-{bios,uefi}.{ppm,png}`, `build/gtk4-{bios,uefi}.{ppm,png}`;
* `build/gtk-host.log` — host baseline when it is not skipped.

The guest pixel check uses the window origin reported by `WAYLAND-MAP` (the
shipped compositor cascades toplevels: GTK3 at 16,48 and GTK4 at 48,80), then
checks the red/green/blue cairo bands and the magenta centre square.  A
screenshot is not treated as success unless those pixels are present.

## Honest limits

* The proven window is 480x240 on a 1280x800 virtio-GPU scanout; there is no
  resize, maximize, popup, subsurface, clipboard, DnD, IME, cursor plane,
  multi-output or GPU path claim.  The data-device manager is a minimal inert
  implementation, not a clipboard.
* GTK's keyboard handling is exercised only by binding the seat and
  delivering the XKB_V1 keymap; no key event is injected into the GTK window
  in this test.
* No X11/XWayland, Broadway server, D-Bus session, logind or portal.
* No EGL/GBM/GL; cairo software rendering only.
* No WebKitGTK or Firefox window; no Zen.
* QEMU TCG only on this machine; physical x86_64 hardware is not claimed by
  this test.  The old `MALLOC_MMAP_THRESHOLD_=0` crutch is gone.
