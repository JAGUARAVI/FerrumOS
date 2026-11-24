# FerrumOS native desktop M1

This document describes the **native FerrumOS desktop toolkit and shell** in
`user/desktop/`, the small compositor policy added for it in
`user/wayland/`, and the `make test-desktop` gate.  It is an honest M1: a real
Wayland client, real `wl_shm` buffers, real evdev input and QMP-verified
pixels.  It is **not** GTK, Qt, GNOME, KDE, Xfce, Hyprland, Weston, Sway,
X11/XWayland, a session manager or a physical-hardware claim.

The default look is the named **Ferrum Nocturne** theme: a dark palette,
floating rounded ARGB top bar with workspace pills and a centred clock, a
bottom dock, a centred launcher grid, rounded floating windows with software
shadows, and a keybind cheatsheet.  The palette, layout, typography and
explicit gaps are documented in [DESKTOP_THEME.md](DESKTOP_THEME.md).  The
shape language is inspired by end4-style Hyprland rices, but nothing here is
Hyprland/Waybar/wofi-compatible or layer-shell.

![Native FerrumOS desktop](screenshot-desktop.png)

*QMP capture from `make test-desktop`: the native `wl_shm`/xdg-shell desktop
with the Ferrum Nocturne floating bar (workspace pills, centred clock, status),
bottom dock, rounded ARGB chrome and the live Terminal + Clock toplevels.*

![About window](screenshot-desktop-about.png)

*The live About window reports native ABI, xdg-shell+wl_shm, CPU compositing,
display/tasks/memory/uptime/clock, and explicitly states the text-clipboard M1
with the remaining GPU/EGL/X11 gaps.*

## Status

| Item | State |
|---|---|
| Theme | yes: named `ferrum-nocturne` palette/layout/typography in `user/desktop/theme.rs`; see [DESKTOP_THEME.md](DESKTOP_THEME.md) |
| Toolkit | yes: bounded `no_std` + `alloc` client, software drawing, ARGB windows/layers, input, focus, configure/resize, damage/commit |
| Shell | yes: wallpaper, floating ARGB top bar with 5 workspace pills/clock/status, bottom dock, centred launcher grid, taskbar window chips, two startup apps |
| Demo apps | yes: live Clock, **real PTY-backed terminal** (`/bin/sh` on `/dev/ptmx`, VT100/xterm subset, scrollback, resize, Ctrl-C), live About, live SYS_INFO System Monitor, keybind cheatsheet |
| Compositor policy | yes: multiple xdg toplevels, click-to-raise, focus-on-map/focus fallback, titlebar move grab, maximize/unmaximize configure, server-side Super+arrow snap left/right/maximize/restore, close |
| Workspaces | yes, **client-side only**: tag/unmap/remap this shell's toplevels; no workspace protocol |
| Clipboard | **text selection M1 yes**: compositor `wl_data_device_manager` v3, toolkit `wl_data_source`/`wl_data_offer`, `Clipboard Notes` Ctrl+A/C/V (`make test-wayland-clipboard`); no DnD UI, primary selection, images or external toolkit |
| GPU / EGL / dmabuf / blur | **no**; CPU XRGB8888/ARGB8888 composition into one DRM dumb buffer |
| Test | `make test-desktop` (BIOS q35, virtio-gpu, QMP), `make test-wayland-clipboard` for the clipboard/Notes path, plus a no-DRM headless self-test |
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
  |  - stable z-order, click-to-raise, focus, move grab, maximize, snap  |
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

The shell never calls `SYS_FB_MAP`, `SYS_FB_INFO`, DRM or any framebuffer
path.  It calls `SYS_GUI(true)` only to suppress the kernel console input
path while the desktop owns the keyboard (`SYS_GUI(false)` on exit); it does
not map a framebuffer or change the pixel path.  Its only pixel path is
`wl_shm`; its only input path is `wl_seat`.  The compositor never parses
desktop widget state and the toolkit never touches DRM.  This is the same
separation a normal Wayland client has.

## Files

| File | Purpose |
|---|---|
| `user/desktop/main.rs` | native binary entry, args, allocator/sys/wire includes, font include |
| `user/desktop/theme.rs` | named default theme: palette, typography/spacing/radius scales, shell/window layout, per-app accents |
| `user/desktop/widgets.rs` | software widgets: floating shadowed panels, dock/menu tiles, keycaps, meters, icons, workspace pills |
| `user/desktop/toolkit.rs` | bounded Wayland client, xdg toplevel lifecycle, ARGB shm buffers, input events, focus, move, resize, layers, dock |
| `user/desktop/ui.rs` | software `Canvas`: fill/blend/gradients, round rects, circles/rings, corner masking, text, clipping |
| `user/desktop/shell.rs` | wallpaper, bar, dock, launcher, workspace model, window models, demo apps, Meta shortcuts, shell event loop |
| `user/desktop/build.sh` | freestanding build -> `build/diskbin/ferrum-desktop`, then `user/validate.sh` |
| `tests/desktop/desktop_test.py` | BIOS QMP gate and no-DRM self-test |
| `docs/DESKTOP_THEME.md` | palette/layout/keybind/evidence contract for Ferrum Nocturne |
| `docs/WAYLAND_DESKTOP.md` | protocol-level delta and bounds |

## Toolkit surface

The toolkit is deliberately explicit rather than a generic widget framework.

* `Desktop::new(path)` connects, binds `wl_compositor`, `wl_shm`, `wl_seat`,
  `wl_output`, `xdg_wm_base` and (when advertised)
  `wl_data_device_manager` v3 with one `wl_data_device`, gets
  pointer/keyboard and reads the output mode.
* `create_background`, `create_panel`, `create_dock` and `create_layer` create
  role-less `wl_surface`s with `wl_shm` buffers.  The bar/dock/launcher use
  ARGB8888 (transparent outside their rounded bodies); the wallpaper uses
  XRGB8888.  The dock is attached at the bottom with `wl_surface.attach(x,y)`,
  not a layer-shell request.  `render_*` methods hand a clipped `Canvas` to the
  caller and then attach/damage/commit.
* `new_window(title, app_id, w, h)` creates a `wl_surface` + `xdg_surface` +
  `xdg_toplevel`, performs the initial no-buffer commit, waits for
  `xdg_toplevel.configure` plus `xdg_surface.configure(serial)`, sends
  `ack_configure`, and allocates the initial ARGB8888 buffer.  The surface
  adds the theme's transparent shadow margin around the logical body size.
* `render_window(id, closure)` draws the rounded client-side titlebar, accent
  tick, circular close/maximize controls, border, shadow and application
  content (clipped to the content rectangle), masks the rounded corners and
  commits damage.
* `resize_window(id, w, h)` allocates a new ARGB shm buffer when a nonzero
  configure size arrives; `w == h == 0` restores the window's base floating
  size.  A maximized configure uses the full output with square chrome.
  The xdg maximized state bit, not `w == h == 0`, is authoritative for
  chrome: a compositor snap restore may send the saved nonzero floating size
  with no maximized state.
* `raise_window(id)` unmaps and remaps the toplevel through `wl_surface`
  commits, then relies on the compositor's normal new-map raise/focus policy.
  No private raise protocol exists.  `unmap_window`/`map_window` expose the
  same protocol-clean mechanism for client-side workspaces.
* `toggle_maximize(id)` sends `xdg_toplevel.set_maximized` or
  `unset_maximized`; the shell handles the resulting configure/resize.  The
  titlebar maximize circle emits the same request.
* Input events: pointer enter/motion/button with surface-local coordinates,
  titlebar drag via `xdg_toplevel.move`, close/maximize circle, panel, dock,
  menu and background buttons, keyboard key with modifier bits and serial,
  keyboard focus enter/leave, configure and `xdg_toplevel.close`.
* Clipboard: `copy_text` creates/offers a text `wl_data_source` and calls
  `set_selection` with the last keyboard serial; `paste_text` accepts the
  current offer, sends `receive` with a pipe fd, and reads at most 2048 bytes
  with a 15 s timeout.  Source `send`, `cancelled` and selection offers are
  bounded (8 sources × 8 MIME types) and every transferred fd is closed.
* `Canvas` primitives: `fill`, `fill_vgradient`, alpha `blend`, `round_rect`,
  `clear_rect`, `mask_round_corners`, `stroke`, `circle`, `ring`, `line`,
  `thick_line`, `glyph`, `text`, `text_tracked`, `text_width`, `text_clipped`;
  every write is clipped and bounds-checked.  An ARGB canvas forces palette
  colours opaque while preserving explicit shadow/backdrop alpha.

Text uses the in-tree Spleen 8x16 CP437 table
(`kernel/src/font.rs`, BSD-2-Clause), shared with the kernel console and the
native browser.  GTK/Firefox use the separate DejaVu/Noto/Droid fontconfig
collection staged under `/disk/fonts`.  The native toolkit does not fetch a
font file or network resource at build time.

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
   `0,0` configure.  There is no server-side decoration or edge-resize grab.
6. **Server-side snapping.**  On the focused mapped xdg_toplevel the
   compositor consumes only `Super+Left`, `Super+Right`, `Super+Up` and
   `Super+Down`.  Left/Right save the floating rectangle, move to
   `(0,0)`/`(output_w/2,0)` and configure `output_w/2 x output_h` with no
   maximized state; Up configures the full output with
   `XDG_STATE_MAXIMIZED`; Down restores the saved position and nonzero
   floating size with no states.  One `snap_saved` rectangle and one
   `SnapState` are kept per toplevel; the rectangle is also retained across
   Left/Right/Up so Down returns to the pre-snap floating window.  An
   interactive `move` (and a client `resize` request, although there is no
   edge-resize grab) clears the snap state.  All non-arrow Super chords and
   all other keys are still forwarded to the focused client; the arrow press
   and matching release are both swallowed so the client never receives an
   unmatched arrow.  The existing xdg configure/serial/ack path is used and
   the client's xdg maximized state bit is the chrome authority.
7. **Unmap redraw.**  Attach-NULL + commit removes pixels immediately; a
   destroyed buffer and a destroyed/reset surface no longer leave stale
   scanout content.  This is required for close boxes and the launcher menu.
8. **Placement.**  Initial toplevel placement reserves the top 48 logical
   pixels for a shell panel and cascades at
   `(16 + 32*i, 48 + 32*i)` for `i % 4`.  xdg-shell has no client-positioned
   toplevels; users move windows with `xdg_toplevel.move`.

The compositor also implements `wl_data_device_manager` v3 (selection, DnD,
pipe-backed payloads, source cancellation) and
`wl_subcompositor`/`wl_subsurface` (sync/desync, parent/sibling stacks,
parent-relative shm composition) as separate protocol milestones.  The toolkit
binds `wl_data_device_manager` v3 and the **Clipboard Notes** app
(`ferrum.notes`, Meta+N) uses it for Ctrl+A select-all, Ctrl+C/X and Ctrl+V:
the payload is requested with `wl_data_offer.receive`, forwarded by the
compositor as `wl_data_source.send` over a pipe, and read with a bounded
timeout.  The shell does not create DnD sources or use subsurface children.
There is no custom shell protocol, no layer-shell, no xdg-decoration and no
xdg popup.

## Shell behaviour

* **Wallpaper**: full-screen XRGB8888 role-less layer with a dark vertical
  gradient, three integer aurora glows, a dot matrix, concentric rings and a
  low-contrast FerrumOS wordmark.
* **Top bar**: 44px ARGB8888 layer with a 36px rounded floating body.  It has
  a launcher button, `FERRUM`/`NOCTURNE` wordmark, five workspace pills, a
  window-chip taskbar for the active workspace, a centred `HH:MM` clock in the
  16x32 face and date/memory/tasks/uptime status chips.  The clock reads
  `SYS_TIME`; memory/tasks/uptime read `SYS_INFO`.
* **Dock**: 66px rounded ARGB layer attached at the bottom with
  `wl_surface.attach(0, height-78)`.  Five tiles (Terminal, Clock, About,
  System, Keys) draw custom software glyphs, active underlines and a per-app
  accent.
* **Launcher grid**: a full-screen ARGB layer with a dim backdrop, mapped on
  demand above all windows, with an input region restricted to the 560px
  panel.  It is a 3x2 tile grid with title, keybind hint and OPEN label.  It is
  a client-drawn overlay, not an xdg popup or layer-shell surface.
* **Windows**: Clock (320x214), Ferrum Terminal (520x330), About (430x286),
  System Monitor (450x300), Keybindings (520x450) logical bodies, plus the
  8px ARGB shadow margin.  Each has rounded chrome, per-app accent, close and
  maximize circles, and a content area.
* **Clock**: live RTC time/date plus uptime, task count and free memory.
* **Terminal**: a real PTY, not a text widget.  Opening it allocates
  `/dev/ptmx` (`TIOCGPTN`/`TIOCSPTLCK`), opens `/dev/pts/N`, sets
  `TIOCSWINSZ`, and spawns the native `/bin/sh` with the slave as
  stdin/stdout/stderr.  `sh` calls `setsid()` + `TIOCSCTTY`, so the child owns
  a session, controlling terminal and foreground process group; Ctrl-C/Ctrl-Z
  and job control use the kernel PTY path.  Output is parsed by a bounded VT100/
  xterm subset (cursor motion, erase, insert/delete, scroll regions, SGR
  16-color, UTF-8 to CP437 glyphs), with 200 rows of scrollback
  (Shift+PageUp/PageDown), cursor rendering, Enter/Backspace/Tab/arrows/Home/
  End/Insert/Delete/PageUp/PageDown/Ctrl-C and `Configure` → `TIOCSWINSZ`.
  `DESKTOP-TERM-OPEN/KEY/OUT` are asserted by `make test-desktop`;
  `RESIZE`/`EXIT`/`CLOSE` are emitted by the shell but are not yet part of that
  gate.
  Not implemented: alternate screen buffer, mouse reporting, bracketed paste,
  256/truecolor SGR (mapped to 16), sixel/graphics and full Unicode.
* **Clipboard Notes**: `ferrum.notes` (Meta+N) is a focused single-line text
  field with a caret and selection.  Ctrl+A selects all, Ctrl+C/Ctrl+X publish
  the selection as a real `wl_data_source` (`text/plain;charset=utf-8` and
  `text/plain`), Ctrl+V accepts the current `wl_data_offer` and reads its
  bytes to EOF through the compositor's forwarded pipe.  The serial log
  records `DESKTOP-NOTES-STATE/COPY/PASTE/SELECT`, `DESKTOP-CLIPBOARD-*` and
  the exact buffer.  The same gate first proves independent AF_UNIX clients
  can set, receive, replace and cancel text selections through the compositor,
  then proves the desktop's own copy/paste path.  This is not an editor: no
  multi-line layout, undo, images, DnD, primary selection or clipboard history.
* **About**: `/etc/version`, ABI, protocol, output size, tasks, memory,
  uptime, clock, and an explicit `CPU-only · no GPU/EGL · text clipboard M1`
  line.  It does not claim external toolkit, DnD or image clipboard support.
* **System Monitor**: memory meter and rows for tasks, CPUs, uptime, display,
  TSC and ABI, all from live `SYS_INFO`; serial `DESKTOP-SYSMON` records the
  same values.
* **Keybindings**: 15 keycap rows documenting the real bindings below,
  including the compositor-side snap arrows.
* **Launcher**: Clock, Terminal, About, System Monitor, Keybindings.  Choosing
  an app already open raises it (switching workspace first if needed);
  otherwise it creates a new toplevel (maximum six windows).
* **Workspaces**: five client-side-only workspaces.  Switching unmaps the
  toplevels that do not belong and remaps the ones that do; the active pill is
  accent-filled and inactive occupied pills carry a lavender dot.
* **Taskbar/dock click**: taskbar raise performs a protocol-clean unmap/remap
  raise (new map => compositor raise/focus); dock activation launches or
  switches+raises.
* **Close**: close circle or maximize-circle protocol teardown; `Meta+W`
  closes the focused visible window; `xdg_toplevel.close` (including the
  compositor's ESC policy) does the same.
* **Drag**: pointer press on a titlebar calls `xdg_toplevel.move`; the
  compositor owns the move grab until release and clears any saved snap
  rectangle.  Maximize circle or `Meta+M` toggles xdg maximize; `Meta+Tab`
  cycles visible windows.
* **Snapping**: `Meta+Left`/`Meta+Right` tile the focused toplevel to the left
  or right half of the output, `Meta+Up` fills the output (maximized state),
  and `Meta+Down` restores the pre-snap floating position and size.  This is
  compositor policy in `user/wayland/compositor.rs`; the client never sets
  its own toplevel position.  There is no drag-to-edge snap or multi-output
  placement yet.
* **Keyboard**: `Meta+1..5` workspaces, `Meta+Return`/`Meta+T` terminal,
  `Meta+Space`/`F1` launcher, `Meta+C` clock, `Meta+A` About, `Meta+S` System
  Monitor, `Meta+/` cheatsheet, `Meta+M` maximize, `Meta+Tab` cycle,
  `Meta+Left/Right/Up/Down` snap, `Meta+W` close, `Meta+Q` quit.  Only Meta
  chords are bound: Ctrl+Alt is deliberately not used because Ctrl+C is also
  the kernel console's SIGINT key in this test environment.

## Bounds

| Bound | Value |
|---|---|
| clients | 8 (compositor) |
| objects per client | 512 compositor / 256 toolkit |
| windows per desktop | 6 |
| workspaces | 5 (client-side; this shell's windows only) |
| shell layers | background, panel, dock, menu (one menu at a time) |
| shm pool / memfd | 16 MiB compositor / 16 MiB toolkit |
| buffer dimensions | 4096 x 4096 |
| message size | 65532 bytes; client RX 256 KiB |
| SCM_RIGHTS per receive | 16 compositor / 8 toolkit |
| region rectangles | 64 per region |
| text input line | 48 bytes |
| text console lines | 9 |
| toolkit event queue | 256 |

All toolkit buffers are `mmap_fd(MAP_SHARED)` mappings outside the 1 MiB
`no_std` heap chunks; window/layer objects and strings are small `Vec`/`String`
allocations.  There is no unbounded widget tree: the shell has a fixed set of
six app kinds (including Clipboard Notes), five client-side workspaces and
six toplevels.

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
PASS Ferrum Nocturne palette/chrome + floating bar/dock (QMP pixels)
PASS workspace pills hide/restore real toplevels
PASS launcher grid, About, cheatsheet, live System Monitor
PASS focus/raise, taskbar remap, drag, close, maximize, clean exit 0
PASS server-side Super+arrow snap left/right/maximize/restore (QMP pixels)
PASS no-DRM headless self-test
DESKTOP: PASS
```

The test also prints per-feature `PASS ...` lines for palette samples,
rounded corners/shadows, workspace hide/remap, launcher grid, About,
cheatsheet keycaps, live System Monitor values, focus/z-order, drag
coordinates, close, reopen, maximize configure/resize, the four snap
configure/commit sizes, restore geometry and move-clears-snap state, and
exit 0.  The exact
palette/layout/keybind/evidence contract is in
[DESKTOP_THEME.md](DESKTOP_THEME.md).  Evidence is written under `build/`:

| Evidence | What it shows |
|---|---|
| `build/desktop-initial.{ppm,png}` | Ferrum Nocturne palette, floating bar/pills/clock, dock, Clock and Terminal toplevels, rounded chrome/shadow |
| `build/desktop-workspace2.{ppm,png}` | workspace 2 active, both toplevels unmapped |
| `build/desktop-workspace1-restored.{ppm,png}` | both toplevels remapped after switching back |
| `build/desktop-menu.{ppm,png}` | dimmed 6-app launcher grid above windows |
| `build/desktop-about.{ppm,png}` | About toplevel with lavender identity |
| `build/desktop-cheatsheet.{ppm,png}` | 15-row keybind cheatsheet with keycaps |
| `build/desktop-sysmon.{ppm,png}` | live memory meter/tasks/CPUs/uptime |
| `build/desktop-raise.{ppm,png}` | Terminal raised above Clock by click |
| `build/desktop-raise-taskbar.{ppm,png}` | taskbar remap raised Clock |
| `build/desktop-drag.{ppm,png}` | dragged Clock with rounded corner and shadow |
| `build/desktop-closed.{ppm,png}` | close circle removed Clock and revealed Terminal |
| `build/desktop-reopen.{ppm,png}` | `Meta+C` created a new Clock surface |
| `build/desktop-maximize.{ppm,png}` | full-output ARGB Clock after configure/resize |
| `build/desktop-unmaximize.{ppm,png}` | restored floating size/position |
| `build/desktop-snap-left.{ppm,png}` | `Super+Left` Clock in a `w/2 x h` left half |
| `build/desktop-snap-right.{ppm,png}` | `Super+Right` Clock in the right half |
| `build/desktop-snap-maximized.{ppm,png}` | `Super+Up` full-output maximized Clock |
| `build/desktop-snap-restore.{ppm,png}` | `Super+Down` floating geometry and rounded chrome |
| `build/desktop-test.log` | full serial transcript for both boots |

QMP input used by the gate: absolute tablet motion, left button down/up,
launcher/dock/workspace/taskbar/close clicks, titlebar drag, keyboard
`f`/`e`/`r`/Return, Meta+Space/Slash/S/W/C/M/Q and Meta+Left/Right/Up/Down.
QMP `screendump` P6 pixels are checked with `wayland_test.check_rgb`; the test
does not accept a log-only claim for visible state.

Coverage boundaries:

* **BIOS only.**  The test injects binaries into the FFS2 fixture
  (`build/ffs2.img`) and builds a BIOS hybrid image; there is no UEFI desktop
  gate yet.  The compositor and desktop are otherwise
  ABI/loader-independent.
* QEMU TCG, one BSP, one seat, one output.  This is not proof on physical
  x86_64 hardware or a GPU.

## Explicit gaps (not implemented, not claimed)

* No GTK, Qt, GNOME, KDE, Xfce, Hyprland, Weston, Sway, wlroots, smithay or
  toolkit compatibility.
* No X11 or XWayland; no Wayland protocol other than the bounded
  `wl_compositor`/`wl_shm`/`wl_seat`/`wl_output`/xdg-shell surface.
* No layer-shell, xdg-decoration, server-side decorations, xdg popups,
  xdg-activation, foreign-toplevel, screencopy, viewporter or fractional-scale
  protocol.  The compositor has a shm subsurface M1, but this shell does not
  use child surfaces.
* The shared compositor has a data-device M1 (selection, drag-and-drop, fd
  payload forwarding; see [WAYLAND.md](WAYLAND.md)).  This shell opts into the
  selection path for Clipboard Notes, but has no primary selection, no DnD
  source/target UI, no images or MIME conversion, no clipboard manager/history,
  no input method, no text-input and no accessibility (AT-SPI) stack.
* No GPU, EGL, GLES, Vulkan, GBM, dmabuf/PRIME, explicit sync, page-flip
  events, cursor plane or hardware overlay.
* No animations/frame pacing, no blur/transparency shaders.  The toolkit
  still damages a whole `wl_surface` per commit; the shared compositor now
  recomposites only the committed surface rectangles and presents once per
  poll iteration (see WAYLAND.md "Rendering").  There is no client-side
  sub-surface damage list, no multi-output/hotplug, no session manager, no
  logind/D-Bus and no per-user session.
* No window edge-resize grab, drag-to-edge snap, multi-output snap
  placement, compositor workspace protocol, window menus or taskbar
  thumbnails.  Keyboard `Super+Left/Right/Up/Down` snapping is implemented
  as compositor policy for the single output; there is no pointer-edge
  gesture and no cross-output move.  Workspaces are a client-side
  unmapping model for this shell's own windows only.  The panel/dock/taskbar
  are normal z-ordered role-less surfaces, not layer-shell: dragging a window
  over the top strip covers it until the window is moved away or the bar is
  clicked where visible.
* Ferrum Nocturne is not a Hyprland/Waybar/wofi theme port and has no
  configuration parser, CSS, icon font, GTK/Qt theming or animation engine.
  Shadows/glows are software integer blends into ARGB shm buffers.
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
