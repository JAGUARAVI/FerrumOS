# FerrumOS native desktop M1

This document describes the **native FerrumOS desktop toolkit and shell** in
`user/desktop/`, the small compositor policy added for it in
`user/wayland/`, and the `make test-desktop` gate.  It is an honest M1: a real
Wayland client, real `wl_shm` buffers, real evdev input and QMP-verified
pixels.  It is **not** GTK, Qt, GNOME, KDE, Xfce, Hyprland, Weston, Sway,
X11/XWayland, a session manager or a physical-hardware claim.

![Native FerrumOS desktop](screenshot-desktop.png)

*QMP capture from `make test-desktop`: native `wl_shm`/xdg-shell desktop with
the Ferrum panel/clock, launcher, taskbar, live Text and Clock toplevels.*

![About window](screenshot-desktop-about.png)

*The live About window reports native ABI, xdg-shell+wl_shm, CPU compositing,
display/tasks/memory/uptime/clock, and explicitly states the missing
GPU/EGL/clipboard/X11 support.*

## Status

| Item | State |
|---|---|
| Toolkit | yes: bounded `no_std` + `alloc` client, software drawing, windows, layers, input, focus, configure/resize, damage/commit |
| Shell | yes: wallpaper, top panel with live RTC clock, launcher menu, taskbar window list, two startup apps |
| Demo apps | yes: live Clock, `/etc/motd` text console with editable input line, live About/system window |
| Compositor policy | yes: multiple xdg toplevels, click-to-raise, focus-on-map/focus fallback, titlebar move grab, maximize/unmaximize configure, close |
| Clipboard / IME / DnD | **no** |
| GPU / EGL / dmabuf | **no**; CPU XRGB8888/ARGB8888 composition into one DRM dumb buffer |
| Test | `make test-desktop` (BIOS q35, virtio-gpu, QMP), plus a no-DRM headless self-test |
| UEFI desktop gate | **not added** (see [Coverage and evidence](#coverage-and-evidence)) |
| Physical hardware | **not tested**; QEMU is the test machine |

## Architecture

```
                     QEMU virtio-tablet + keyboard
                                  |
                         /dev/input/event*
                                  |
  +-------------------------------v--------------------------------+
  | wayland-native (native ABI, no_std)                           |
  |  wire.rs / compositor.rs / drm.rs / input.rs                  |
  |  - wl_display/registry/compositor/shm/seat/output/xdg_wm_base |
  |  - wl_shm pools from SCM_RIGHTS memfds                        |
  |  - stable z-order, click-to-raise, focus, move grab, maximize |
  |  - CPU composite -> virtio-gpu dumb buffer -> DIRTYFB         |
  +-------------------------------^--------------------------------+
                                  | AF_UNIX /run/wayland-0
                                  | wl_shm + xdg-shell + wl_seat
  +-------------------------------v--------------------------------+
  | ferrum-desktop (native ABI, no_std + alloc)                   |
  |  toolkit.rs  xdg lifecycle, shm buffers, events, hit testing  |
  |  ui.rs       clipping, rects, rounded rects, lines, 8x16 font  |
  |  shell.rs    wallpaper, panel, launcher, taskbar, demo apps   |
  |  main.rs     argument parsing / one process, one event loop   |
  +----------------------------------------------------------------+
```

The shell never calls `SYS_FB_MAP`, `SYS_GUI`, `SYS_FB_INFO`, DRM or any
framebuffer path.  Its only pixel path is `wl_shm`; its only input path is
`wl_seat`.  The compositor never parses desktop widget state and the toolkit
never touches DRM.  This is the same separation a normal Wayland client has.

## Files

| File | Purpose |
|---|---|
| `user/desktop/main.rs` | native binary entry, args, allocator/sys/wire includes, font include |
| `user/desktop/toolkit.rs` | bounded Wayland client, xdg toplevel lifecycle, shm buffers, input events, focus, move, resize, layers |
| `user/desktop/ui.rs` | software `Canvas`: fill, blend, round rect, stroke, line, glyph/text, clipping |
| `user/desktop/shell.rs` | wallpaper, panel clock, launcher menu, taskbar, window models, Meta shortcuts, shell event loop |
| `user/desktop/build.sh` | freestanding build -> `build/diskbin/ferrum-desktop`, then `user/validate.sh` |
| `tests/desktop/desktop_test.py` | BIOS QMP gate and no-DRM self-test |
| `docs/WAYLAND_DESKTOP.md` | protocol-level delta and bounds |

## Toolkit surface

The toolkit is deliberately explicit rather than a generic widget framework.

* `Desktop::new(path)` connects, binds `wl_compositor`, `wl_shm`, `wl_seat`,
  `wl_output`, `xdg_wm_base`, gets pointer/keyboard and reads the output mode.
* `create_background`, `create_panel`, `create_layer` create role-less
  `wl_surface`s with `wl_shm` buffers.  `render_*` methods hand a clipped
  `Canvas` to the caller and then attach/damage/commit.
* `new_window(title, app_id, w, h)` creates a `wl_surface` + `xdg_surface` +
  `xdg_toplevel`, performs the initial no-buffer commit, waits for
  `xdg_toplevel.configure` plus `xdg_surface.configure(serial)`, sends
  `ack_configure`, and allocates the initial XRGB8888 buffer.
* `render_window(id, closure)` draws the client-side titlebar, close box,
  border and application content (clipped to the content rectangle) and
  commits damage.
* `resize_window(id, w, h)` allocates a new shm buffer when a nonzero
  configure size arrives; `w == h == 0` restores the window's base size.
* `raise_window(id)` unmaps and remaps the toplevel through `wl_surface`
  commits, then relies on the compositor's normal new-map raise/focus policy.
  No private raise protocol exists.
* `toggle_maximize(id)` sends `xdg_toplevel.set_maximized` or
  `unset_maximized`; the shell handles the resulting configure/resize.
* Input events: pointer enter/motion/button with surface-local coordinates,
  titlebar drag via `xdg_toplevel.move`, close box, panel/menu/background
  buttons, keyboard key with modifier bits, keyboard focus enter/leave,
  configure and `xdg_toplevel.close`.
* `Canvas` primitives: `fill`, alpha `blend`, `round_rect`, `stroke`, `line`,
  `thick_line`, `glyph`, `text`, `text_width`, `text_clipped`; every write is
  clipped and bounds-checked.

Text uses the in-tree 8x16 VGA console font table
(`kernel/src/font.rs`, generated from `default8x16.psfu`, GPL-2.0-or-later
data) that the kernel console and browser already embed.  No font file or
network resource is fetched at build time.

## Compositor policy added for the desktop

These changes are in `user/wayland/compositor.rs` and are shared by the
native-ABI and Linux-ABI compositor builds.

1. **Stable z-order.**  A commit of an already-mapped surface keeps its z.
   Only a new map or an explicit click-to-raise assigns a fresh z.  A panel
   clock tick therefore cannot jump above application windows.
2. **Click-to-raise.**  A pointer press on a mapped xdg toplevel raises that
   toplevel.  Role-less shell surfaces (wallpaper, panel, menu) are never
   raised by clicks, so clicking wallpaper cannot hide windows.
3. **Focus.**  A newly mapped toplevel receives keyboard focus.  A press sets
   focus to the hit surface.  When the focused surface is destroyed or its
   client disconnects, the highest mapped surface is refocused, so desktop
   shortcuts continue to work with only the panel left.
4. **Interactive move.**  `xdg_toplevel.move(seat, serial)` starts a bounded
   move grab when the left button is down and the pointer is on that
   toplevel.  Motion updates the surface position (clamped so the titlebar
   stays reachable) and logs `WAYLAND-MOVE`; the left release ends the grab.
5. **Maximize/unmaximize/fullscreen.**  The compositor saves the old position,
   moves the toplevel to `(0,0)`, sends the output-size configure with the
   standard state bit, and restores the saved position on unset with a
   `0,0` configure.  There is no server-side decoration, resize grab or
   tiling policy.
6. **Unmap redraw.**  Attach-NULL + commit removes pixels immediately; a
   destroyed buffer and a destroyed/reset surface no longer leave stale
   scanout content.  This is required for close boxes and the launcher menu.
7. **Placement.**  Initial toplevel placement reserves the top 48 logical
   pixels for a shell panel and cascades at
   `(16 + 32*i, 48 + 32*i)` for `i % 4`.  xdg-shell has no client-positioned
   toplevels; users move windows with `xdg_toplevel.move`.

The protocol is still only `wl_shm`, `wl_seat` and xdg-shell.  There is **no**
custom shell protocol, no layer-shell, no xdg-decoration, no popup/subsurface
and no data-device.

## Shell behaviour

* **Wallpaper**: full-screen XRGB8888 role-less layer with a vertical
  gradient, grid, FerrumOS wordmark and amber horizon.
* **Top panel**: 32px XRGB8888 layer.  Live `HH:MM:SS` from `SYS_TIME`, a
  `MENU` launcher button, a `FERRUM` mark, and a taskbar entry for each open
  window.  The active entry follows `wl_keyboard.enter`/`leave`.
* **Launcher menu**: a full-screen ARGB8888 role-less layer, mapped on demand
  above all windows, with a transparent background and an input region
  restricted to the menu rectangle.  It is a client-drawn overlay, not an
  xdg popup or layer-shell surface.
* **Windows**: Clock (300x200), Ferrum Text Console (460x300), About
  (380x250).  Each has a client-side titlebar, close box protocol and a
  content area.
* **Clock**: live RTC time/date plus uptime and task count from `SYS_INFO`.
* **Text console**: reads `/etc/motd`; keyboard characters edit a bounded
  input line, Enter appends a line, Backspace edits.
* **About**: `/etc/version`, ABI, output size, task count, free/total memory,
  uptime, clock, and an explicit "No GPU/EGL, clipboard or X11" line.
* **Launcher**: Clock, Ferrum Text Console, About.  Choosing an app already
  open raises it; otherwise it creates a new toplevel (maximum four windows).
* **Taskbar click**: performs a protocol-clean unmap/remap raise (new map =>
  compositor raise/focus), then the active highlight follows keyboard focus.
* **Close**: close box unmaps/destroys the toplevel; `xdg_toplevel.close`
  (including the compositor's ESC policy) does the same.
* **Drag**: pointer press on a titlebar calls `xdg_toplevel.move`; the
  compositor owns the move grab until release.
* **Keyboard**: Meta (Super) shortcuts are handled by the shell:
  `Meta+1` Clock, `Meta+2` Text, `Meta+3` About, `Meta+M` maximize toggle,
  `Meta+Tab` cycle/raise, `Meta+W` close focused, `Meta+Q` quit.  `F1` toggles
  the launcher; `Esc` closes the launcher when no toplevel is focused.
  Only Meta chords are bound: Ctrl+Alt is deliberately not used because
  Ctrl+C is also the kernel console's SIGINT key in this test environment.

## Bounds

| Bound | Value |
|---|---|
| clients | 8 (compositor) |
| objects per client | 512 compositor / 256 toolkit |
| windows per desktop | 4 |
| shell layers | background, panel, menu (one menu at a time) |
| shm pool / memfd | 16 MiB compositor / 16 MiB toolkit |
| buffer dimensions | 4096 x 4096 |
| message size | 65532 bytes; client RX 256 KiB |
| SCM_RIGHTS per receive | 16 compositor / 8 toolkit |
| region rectangles | 64 per region |
| text input line | 48 bytes |
| text console lines | 10 |
| toolkit event queue | 256 |

All toolkit buffers are `mmap_fd(MAP_SHARED)` mappings outside the 1 MiB
`no_std` heap chunks; window/layer objects and strings are small `Vec`/`String`
allocations.  There is no unbounded widget tree: the shell has a fixed set of
three app kinds and four toplevels.

## Build and run

`make test-desktop` is the supported path.  It builds `wayland-native` and
`ferrum-desktop`, copies both into a disposable FerrumFS image, boots BIOS q35
with `virtio-gpu-pci` and `virtio-tablet-pci`, and drives the guest through
QMP.  The desktop binary is intentionally **not** added to the embedded
initrd or the default image.

```
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
make test-desktop
```

The shell can also be run by hand against a compositor:

```
spawn /disk/bin/wayland-native --socket /run/wayland-0
run /disk/bin/ferrum-desktop --socket /run/wayland-0
```

`--self-test` connects, creates the wallpaper/panel/two toplevels, waits for a
`wl_buffer.release` for each window, prints `DESKTOP-SELFTEST-OK` and exits 0.
That mode is what the no-DRM boot exercises.

## Coverage and evidence

`make test-desktop` on BIOS q35/virtio-gpu prints:

```
PASS native wallpaper/panel/clock + two xdg toplevels (QMP pixels)
PASS launcher menu, About window, taskbar list
PASS titlebar drag, click focus/raise, taskbar remap raise, close
PASS text input, Meta shortcuts, maximize/unmaximize, clean exit 0
PASS no-DRM headless self-test
DESKTOP: PASS
```

The test also prints per-feature `PASS ...` lines for launcher/menu, About,
drag coordinates, QMP z-order pixels, text input, maximize configure/resize
and exit 0.  Evidence is written under `build/`:

| Evidence | What it shows |
|---|---|
| `build/desktop-initial.{ppm,png}` | wallpaper, panel clock/taskbar, live Clock and Text toplevels |
| `build/desktop-menu.{ppm,png}` | launcher overlay above windows |
| `build/desktop-about.{ppm,png}` | third toplevel and active titlebar |
| `build/desktop-drag.{ppm,png}` | titlebar drag moved the Clock to `(248,240)` |
| `build/desktop-raise.{ppm,png}` | Text raised above Clock by click |
| `build/desktop-raise-taskbar.{ppm,png}` | taskbar remap raised Clock |
| `build/desktop-closed.{ppm,png}` | close box removed Clock and revealed Text |
| `build/desktop-reopen.{ppm,png}` | `Meta+1` created a new Clock surface |
| `build/desktop-maximize.{ppm,png}` | full-output Clock after configure/resize |
| `build/desktop-unmaximize.{ppm,png}` | restored base size/position |
| `build/desktop-test.log` | full serial transcript for both boots |

QMP input used by the gate: absolute tablet motion, left button down/up,
keyboard `f`/`e`/`r`/Return, Meta+1/Meta+M/Meta+Q.  QMP `screendump` P6 pixels
are checked with `wayland_test.check_rgb`; the test does not accept a log-only
claim for visible state.

Coverage boundaries:

* **BIOS only.**  The test injects binaries into the FerrumFS1 fixture and
  builds a BIOS hybrid image.  The UEFI image's `/disk` is FFS2, and `hostfs`
  does not write FFS2; a UEFI desktop gate would need an ESP/FFS2 injection
  path, not a shortcut.  The compositor and desktop are otherwise
  ABI/loader-independent.
* QEMU TCG, one BSP, one seat, one output.  This is not proof on physical
  x86_64 hardware or a GPU.

## Explicit gaps (not implemented, not claimed)

* No GTK, Qt, GNOME, KDE, Xfce, Hyprland, Weston, Sway, wlroots, smithay or
  toolkit compatibility.
* No X11 or XWayland; no Wayland protocol other than the bounded
  `wl_compositor`/`wl_shm`/`wl_seat`/`wl_output`/xdg-shell surface.
* No layer-shell, xdg-decoration, server-side decorations, subsurfaces,
  popups, xdg-activation, foreign-toplevel, screencopy, viewporter or
  fractional-scale protocol.
* No clipboard, primary selection, data-device, drag-and-drop, input method,
  text-input or accessibility (AT-SPI) stack.
* No GPU, EGL, GLES, Vulkan, GBM, dmabuf/PRIME, explicit sync, page-flip
  events, cursor plane or hardware overlay.
* No animations/frame pacing, no damage tracking beyond full-surface commit,
  no multi-output/hotplug, no session manager, no logind/D-Bus and no
  per-user session.
* No window edge-resize grab, tiling/snapping, workspace model, window menus
  or taskbar thumbnails.  The panel/taskbar is a normal z-ordered role-less
  surface, not layer-shell: dragging a window over the top strip covers it
  until the window is moved away or the panel is clicked where visible.
* Taskbar raise is an unmap/remap, not `xdg_activation`; there can be a brief
  frame with the window absent.  This is documented and visible in the
  protocol log.
* The shell is one process; demo apps are toplevels of that process, not
  separately launched clients.  The toolkit can serve separate clients, but
  the taskbar does not discover foreign top-levels (it has no
  foreign-toplevel protocol).
* The 8x16 font covers ASCII only; no shaping, fallback or Unicode coverage.
* No physical-hardware, suspend/resume, multi-GPU or DRM master/lease claim.

## Relation to earlier Wayland milestones

`docs/WAYLAND.md` remains the G6 protocol baseline and includes the earlier
sentence that there is no move/resize/focus policy.  `docs/WAYLAND_DESKTOP.md`
records the exact M1 policy added here; where the two disagree, the desktop
document and the executable sources (`user/wayland/compositor.rs`,
`user/desktop/`) are authoritative.
