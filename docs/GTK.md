# GTK3, GTK4, WebKitGTK and the Firefox prerequisite stack

This document separates **proven on FerrumOS** from **host-only fixture
evidence** and from **blocked**.  Nothing here claims that Firefox, Zen or
WebKitGTK runs with a window.  The GTK program in the guest is the host's
real dynamically-linked GTK3/GTK4 ELF, loaded by FerrumOS's own Linux ABI;
QEMU TCG is only the test machine.

## Result in one table

| item | state | evidence / first failure |
|---|---|---|
| GTK3 ELF + `ldd` closure (69 entries, 32.3 MiB) | **proven** | `gtk3-hello` loads through the in-tree ld.so; `ld.so --list` resolves every library |
| GTK4 ELF + closure (69 entries, 36.8 MiB) | **proven** | same, `gtk4-hello` |
| GTK3 against **shipped G6** compositor | **blocked** | `WAYLAND-ERROR ... "pool resize beyond mapping"`; GTK never maps a window |
| GTK4 against **shipped G6** | **blocked** | `Gdk-WARNING: The Wayland compositor does not provide one or more of the required interfaces` (`wl_data_device_manager` missing) |
| GTK3 against the **test-fixture** compositor | **proven, BIOS + UEFI** | `GTK3-INIT-OK`, `GTK3-MAP-OK`, `WAYLAND-COMMIT ... 480x240`, `GTK3-MAIN-EXIT`; QMP pixels red/green/blue/magenta |
| GTK4 against the **test-fixture** compositor | **proven, BIOS + UEFI** | `GTK4-INIT-OK`, `GTK4-MAP-OK`, `WAYLAND-COMMIT ... 480x240`, `GTK4-MAIN-EXIT`; QMP pixels red/green/blue/magenta |
| GTK host baseline | **proven** | same probes against the fixture on the host, no QEMU |
| X11 backend | **blocked at the display server** | no X server, no `/tmp/.X11-unix/X0`; `GTK3-INIT-FAIL` (guest, `GDK_BACKEND=x11`) |
| Broadway backend | **blocked** | `broadwayd` needs an AF_INET `bind`/`listen`/`accept` server; FerrumOS Linux ABI has AF_INET client sockets but no AF_INET server path |
| D-Bus session/logind/portals | **not present as a desktop service** | the GTK probes set `DBUS_SESSION_BUS_ADDRESS=disabled:`; GTK3/4 render without a bus, but settings/portals/accessibility/logind are not claimed |
| WebKitGTK 4.1 / WebKit2 | **not attempted** | 91 MiB `libwebkit2gtk-4.1.so`, 64 direct `DT_NEEDED`, 128-line closure, Web/Network/GPU processes, GBM/EGL, seccomp and namespaces |
| Firefox / Zen window | **not claimed** | GTK3 prerequisite is now demonstrated; browser still needs the blockers below |

### Measured guest window (BIOS, fixture compositor)

```text
GTK3-BEFORE-INIT argc=4
WAYLAND-SEAT client=0 caps=3 pointer=true keyboard=true
WAYLAND-KEYMAP client=0 format=1 size=64756 fd=8
GTK3-INIT-OK display=/run/wayland-0 type=GdkWaylandDisplay
GTK3-SHOW-OK visible=1
GTK3-MAP-OK
WAYLAND-TITLE client=0 id=18 title="FerrumOS GTK3"
GTK3-DRAW-OK 1 480x214
WAYLAND-COMMIT client=0 surface=16 buffer=19 480x240 attach=0,0 pos=16,16 z=1
GTK3-MAIN-EXIT draw=3 mapped=1
```

GTK4 against the same fixture:

```text
GTK4-BEFORE-INIT
GTK4-INIT-OK display=/run/wayland-0 type=GdkWaylandDisplay
GTK4-MAP-OK
GTK4-SHOW-OK visible=1
WAYLAND-TITLE client=0 id=17 title="FerrumOS GTK4"
GTK4-DRAW-OK
WAYLAND-COMMIT client=0 surface=15 buffer=18 480x240 attach=0,0 pos=16,16 z=1
GTK4-MAIN-EXIT draw=1 mapped=1
```

Shipped G6:

```text
WAYLAND-ERROR client=0 object=8 code=3 msg="pool resize beyond mapping"
WAYLAND-CLIENT-GONE id=0 reason=protocol-error

(process:3): Gdk-WARNING: The Wayland compositor does not provide one or
more of the required interfaces, not using Wayland display
GTK4-INIT-FAIL (gtk_init_check returned FALSE)
```

## The two real blockers found

### 1. Kernel `brk` collides with the in-tree ld.so at `0x600000`

The Linux loader maps `lib64/ld-linux-x86-64.so.2` at `LD_BASE=0x0060_0000`.
A PIE main image starts its `brk` just above `0x400000`, and `sys_brk` accepts
any address up to `LOW_END` (16 MiB) without checking the loader or other low
mappings.  A real GTK process grows its glibc heap past 2 MiB, overwrites
ld.so, and then fails in arbitrary ways.

`tests/gtk/probes/brk_probe.c` proves it in the guest:

```text
BRK-PROBE main=0x0 loader=0x600000 initial=0x404000
BRK-PROBE grown=0x704000 errno=0
...
[user fault] #PF page fault error=0x15 rip=0x605380 cr2=0x605380
```

(On the normal kernel without the debug stack print, the last line is the
same fault at a `0x60xxxx` RIP.)  Before this probe, the GTK3 guest runs showed
`undefined symbol: gtk_progress_get_type (fatal)`, a `malloc.c:2599
(sysmalloc)` assertion, or a jump to `0x20`, depending on which loader/heap
bytes were overwritten.  All three are the same collision.

**Workaround in `tests/gtk`:** the launcher sets
`MALLOC_MMAP_THRESHOLD_=0` and `MALLOC_TRIM_THRESHOLD_=0`, forcing glibc's
allocator to use `mmap` instead of growing `brk` into ld.so.  The GTK window
proof depends on this workaround.  It is not a fix and is deliberately
visible in `tests/gtk/gtk_launch.c`.

**Smallest kernel next step:** make `sys_brk` refuse to map over
`[brk_start, LD_BASE)`, or move `LD_BASE`/dynamic-loader mappings above the
brk growth limit (and add a `brk`-past-2-MiB regression to `make test-linux`).
Do not claim a general dynamic-binary heap until this is fixed.

### 2. The shipped G6 compositor lacks four toolkit-facing features

`make test-wayland` / `make test-libwayland` prove `wl_shm` and xdg-shell for
a hand-written client and one real `libwayland-client` client.  A toolkit
needs more:

* **`wl_shm_pool.resize`** — `libwayland-cursor` creates a 24x24 pool and
  grows it for the fallback cursor theme.  G6 maps only the initial size and
  rejects growth (`pool resize beyond mapping`).  GTK3 cannot finish
  `gtk_init_check`.  A compositor fix must remap the pool after the client's
  `ftruncate` (or map a bounded maximum and validate it).
* **`wl_data_device_manager`** — GTK4's `_gdk_wayland_display_open` treats a
  missing data-device manager as a required-global failure.  GTK3 tolerates
  it, GTK4 does not.  G6 exports no such global.
* **A real XKB_V1 keymap** — G6 sends `NO_KEYMAP` with size 0.  GTK3 then
  creates a default keymap from xkb-data and, on receipt of the keyboard
  event, needs a valid keymap; the probe fixture sends a 64,756-byte
  `xkbcli compile-keymap --layout us` file (`tests/gtk/fixtures/us.xkb`).
* **Multiple xdg configure serials** — GTK4 can ack a configure serial after
  the compositor has already emitted the next one.  G6 keeps one serial and
  disconnects with `ack_configure serial mismatch`.  A real compositor must
  track a small set of pending serials.

`tests/gtk/wayland-fixture.patch` applies exactly these four test-only
extensions to a copy of `user/wayland` under `build/gtk/`; the shipped source
is not modified.  The fixture also has `--no-seat`/`--no-input` flags for
isolation.  It is not Weston/Sway and is not proposed as the production
compositor.

## What is already sufficient for a GTK window

* glibc 2.39, ld.so, static/dynamic/PIE loading, TLS, pthreads, futex.
* Linux `mmap` (high arena, file-backed private mappings), `mprotect`,
  `munmap`, `brk` (but see the collision above), `memfd_create`,
  `SCM_RIGHTS`, AF_UNIX sockets, `epoll`/`eventfd`/`timerfd`, `poll`.
* DRM/KMS dumb buffers and scanout through `virtio-gpu-pci`
  (`/dev/dri/card0`); QMP screenshots at 1280x800.
* GTK3/GTK4’s **cairo** rendering path over `wl_shm`; no EGL/GBM/GL is
  needed for the proven window.  `GDK_GL=disable` and `GSK_RENDERER=cairo`
  are set by the launcher.
* fontconfig + freetype + DejaVu Sans, staged under `/disk/fonts`, with a
  minimal `/disk/etc/fonts/fonts.conf`.
* xkb-data for GTK3’s initial `xkb_keymap_new_from_names("evdev","pc105","us")`;
  the fixture’s XKB_V1 keymap replaces it once the seat is bound.
* glibc gconv modules for the log/iconv path (`GCONV_PATH=/disk/lib/gconv`).
* `C` locale (`LANG=C`, `LC_ALL=C`); there is no locale-archive in the guest.
  GTK renders ASCII labels correctly; non-ASCII locale support is not claimed.
* D-Bus is disabled (`DBUS_SESSION_BUS_ADDRESS=disabled:`).  The window path
  does not need a session bus.  This is not a D-Bus/portal claim.

The guest uses a static test launcher because the kernel shell has no
per-command environment; it sets `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`,
`HOME`, `FONTCONFIG_FILE`, `XKB_CONFIG_ROOT`, `GCONV_PATH` and the malloc
workaround, then `execve`s the real GTK binary.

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
* FerrumOS already has the GTK3 window prerequisite (with the fixture), but
  **WebKit additionally needs** a file-backed page cache, `clone3`/process
  spawning at browser scale, `seccomp` BPF filters, user/PID/net namespaces,
  `/proc` and `/sys` content, a writable profile/cache, D-Bus portals and
  logind (or a documented `WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS`-style
  unsandboxed path), plus EGL/GBM or a proven software GL path.  Current
  FerrumOS has strict seccomp/no-new-privs but **no filter BPF and no
  namespaces**; WebKit’s normal sandbox cannot be claimed.
* WebKitGTK is therefore **not started** here.  The smallest next step is
  not “port WebKit”: it is the same kernel brk fix, then a real G6 compositor
  extension, then an unsandboxed host-side WebKit smoke test to enumerate
  the next missing syscall.

## Firefox / Zen prerequisite list

Already demonstrated for a GTK3 window (with the fixture/workaround):

| prerequisite | state |
|---|---|
| glibc/PIE/ld.so + 90-library closure | proven for GTK3; Firefox `libxul` is 181.6 MiB and needs demand paging/file cache |
| Wayland client + `wl_shm`/xdg-shell | GTK3 proven against fixture; G6 needs the four fixes above |
| fontconfig/freetype/DejaVu | proven in the GTK window |
| profile/writable storage | FerrumFS1/FFS2 writable; Firefox headless already writes a profile/screenshot in `docs/FIREFOX.md` |
| GTK3 | proven (fixture + brk workaround) |
| X11 | **absent**; Firefox must use its Wayland/GTK path, not X11 |
| D-Bus session/logind/portals | **absent**; Firefox can start with sandbox/portal disables but not as a desktop browser |
| NSS CA store/certificates | **not provided**; a real profile needs a writable NSS DB and CA bundle |
| locale/timezone | C locale only; no locale-archive/tzdata claim |
| seccomp/namespaces/sandbox | seccomp/no-new-privs only; no BPF filters, no user namespaces; `MOZ_DISABLE_CONTENT_SANDBOX=1` remains a test-only bypass |
| EGL/GBM/WebRender | no EGL/GBM/GL; GTK cairo works, Firefox WebRender’s GPU path does not |
| process spawning/IPC | fork/exec/SCM_RIGHTS/AF_UNIX exist; Chromium IPC at Firefox scale is not proven |

The measured Firefox material remains `compat/docs/FIREFOX_FEASIBILITY.md`
and `compat/artifacts/` (331 MiB bundle, 90 libraries, 181.6 MiB `libxul`,
100 syscalls in the host headless run).  The GTK window does **not** change
the Firefox verdict: it removes one prerequisite (GTK3/Wayland) only after
the kernel and compositor blockers are fixed.

## Reproduce

Host packages: `gcc`, `pkg-config`, `libgtk-3-dev`, `libgtk-4-dev`,
`xkb-data`, `python3`, QEMU, OVMF for UEFI.

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
make test-gtk                 # host + BIOS + UEFI; ~15 min under TCG
python3 tests/gtk/gtk_test.py --mode host
python3 tests/gtk/gtk_test.py --mode bios
python3 tests/gtk/gtk_test.py --mode uefi
```

Evidence written by the test:

* `build/gtk-test.log` — orchestration and PASS/FAIL lines;
* `build/gtk-host.log` — host GTK3/GTK4 markers;
* `build/gtk-bios.log`, `build/gtk-uefi.log` — full serial transcripts;
* `build/gtk3-{bios,uefi}.{ppm,png}`, `build/gtk4-{bios,uefi}.{ppm,png}`;
* `build/gtk-blocker.log` — shipped G6 `pool resize beyond mapping` and
  GTK4 required-interface errors.

The test’s fixture compositor is built from
`tests/gtk/wayland-fixture.patch`; its checks are:

```text
PASS host GTK3/GTK4: window mapped, cairo draw, clean exit
PASS BIOS/UEFI GTK3: window mapped, 480x240 surface committed, pixels OK
PASS BIOS/UEFI GTK4: window mapped, cairo render, pixels OK
PASS shipped G6 blocker: GTK3 stopped at wl_shm_pool.resize
PASS shipped G6 blocker: GTK4 requires wl_data_device_manager
GTK-TEST: PASS
```

The guest pixels are checked at the fixed fixture window position (16,16):
red/green/blue vertical bands and a magenta centre square.  A screenshot is
not treated as success unless those pixels are present.

## Honest limits

* The proven window is 480x240 on a 1280x800 virtio-GPU scanout; there is no
  resize, maximize, popup, subsurface, clipboard, DnD, IME, cursor plane,
  multi-output or GPU path.
* GTK’s keyboard handling is exercised only by binding the seat/keymap; no
  key event is injected into the GTK window in this test.
* No X11/XWayland, Broadway server, D-Bus session, logind or portal.
* No EGL/GBM/GL; cairo software rendering only.
* No WebKitGTK or Firefox window; no Zen.
* The `MALLOC_MMAP_THRESHOLD_=0` workaround is a benchmark/test crutch, not a
  production memory policy.  A real OS fix belongs in the kernel brk/VMA
  layer.
