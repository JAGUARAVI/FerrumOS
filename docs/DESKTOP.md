# Desktop and Wayland

FerrumOS has two native graphical desktops, a bounded Wayland compositor core
and a bounded nested GNOME Shell 46 session through the Linux ABI. The two
desktops are native-ABI code; the compositor core builds as a native binary
and as a Linux-ABI binary from the same protocol sources. There is no Linux
VM, no libc in the native binaries, and no Linux desktop session.

| Component | Status | Boundary |
|---|---|---|
| Framebuffer desktop `/bin/desktop` | **Implemented** | Direct `SYS_FB_MAP`/`SYS_INPUT` window manager with four applications. BIOS and UEFI gates; timing-sensitive under TCG. |
| Native Wayland shell `/disk/bin/ferrum-desktop` | **Implemented** | Wayland client over `wl_shm` + xdg-shell. BIOS-only gate on q35 + virtio-gpu + virtio-tablet. |
| Settings application | **Implemented** | Shell-owned four-pane window (System/Network/Appearance/About) over the shared `settings_core` store and native `SYS_NETCTL`/`SYS_HOSTNAME`; root session, not a security boundary. |
| D-Bus services | **Implemented (M1)** | Native system/session brokers with `.busconfig` user/group policy, `<limit>` bounds, monitor mode, argN/path_namespace match rules, fd passing in calls/replies/signals, bus Properties/Introspectable/ObjectManager, and `.service` activation including Linux-ABI GDBus services; login1/network/settings services over the native ABI (real libdbus/GDBus/gdbus clients); no xdg-desktop-portal compositor backend, polkit dialog or compositor/shell integration. |
| Native Wayland compositor `/disk/bin/wayland-native` | **Bounded** | One seat, two logical outputs (DRM scanout + synthetic `--output` companion, mirrored on the single CRTC); CPU `wl_shm` composition into one DRM dumb buffer with a real page-flip frame clock, plus `zwp_linux_dmabuf_v1` v3 import and an opt-in `--direct-scanout` path for one fullscreen linear XRGB8888 dma-buf. Layer-shell, xdg-decoration, activation, pointer constraints, primary selection, data-control, xdg-foreign, idle-inhibit, gamma-control and tablet-v2 (empty device set) are implemented; no hardware cursor/overlay plane, session-lock, screencopy or input-method. |
| Opt-in tiling mode | **Bounded M1** | `--tiling` master/stack layout, gaps/borders, four workspaces, floating toggle; off by default. Not Hyprland/Sway parity. |
| Linux-ABI compositor `/disk/bin/wayland` | **Bounded** | Same protocol core built with `std`/glibc; used to host Linux-ABI clients. |
| Text clipboard | **Bounded** | `wl_data_device` selection and DnD payloads; one text MIME family. No images, primary selection or history. |
| GTK3/GTK4 windows | **Partial** | One 480x240 hello window per toolkit on the shipped compositor. No GTK session, portals, settings or application suite. |
| GNOME Shell 46 (packaged) | **Bounded M1, gate PASS** | The real Ubuntu 24.04 GNOME Shell 46.0 / Mutter 46.2 / GJS 1.80.2 runtime is the `ferrum-gnome-46.2` `.fpkg` v2 package (2666 files, 244,587,473 bytes installed, package SHA-256 `92d13f90…6226`), installed by the guest `pkg` manager and started by `ferrum-session --session gnome`.  The shell is a nested `--wayland --no-x11` compositor on the native `wl_shm` compositor, hosted by Xwayland 24.1.6 and a minimal X11 WM.  The 2026-12-02 fresh transaction installed all four packages, rebooted, listed the descriptor, mapped the 800x600 stage and painted the packaged wallpaper across the desktop (`wallpaper_red=99830`, `fraction=0.8757`); `pkg verify` returned OK and host fsck passed.  Mutter/Cogl selects the guest virgl renderer in `--headless --virtual-monitor` mode (`make test-gnome-gpu`) and in the nested X11 session; the native compositor imports Xwayland's `wl_drm` prime buffers and calls `FERRUM_DMABUF_SYNC` before compositing.  `gnome_test.py --mode nested --gpu require` paints the non-black 800x600 GNOME stage (`wallpaper=25896`).  The package QMP gate keeps the softpipe fallback by default; presentation is GPU render + CPU composite, not dmabuf scanout.  The installable DM gate also drives desktop use inside that session with a packaged GNOME Shell extension: Activities overview (Super + live window thumbnails), the app grid, launching a packaged GTK3 app from the Shell, Mutter move/resize/maximize/alt-tab and a second workspace, Settings (`gnome-control-center system`) with live pixels, the Shell's Eval/Extensions/Screenshot D-Bus interfaces, a real `org.freedesktop.Notifications` banner, `org.gnome.ScreenSaver` lock/unlock, and a native logind suspend inhibitor; see `### Desktop use beyond the painted shell` below.  No gnome-session, GDM, system bus, gsd/logind settings daemons, colord, ibus, inner Xwayland, physical-GPU or physical-hardware claim. |
| Hyprland 0.42 (nested) | **Bounded M1** | Real Hyprland 0.42.0 + Aquamarine 0.2.0 through the Linux ABI, nested `WAYLAND-1` xdg_toplevel on the native `wl_shm` compositor; when the host virgl probe succeeds, Mesa virgl renders on the virtio-gpu render node and the output FBO is read back into a `wl_shm` swapchain (`make test-de-hyprland`), otherwise Mesa softpipe. GTK3 session client.  `make test-de-hyprland` installs the real `.fpkg` set from a local repo, reboots, launches through the DM `ferrum-session`, and proves QMP pixels, pointer/keyboard delivery and a clean exit. The same DM path with an unprivileged uid (`make test-dm-hyprland` on `34363307`) selects virgl after the devtmpfs mode fix and proves green/blue then red/yellow QMP pixels, input, logout to the greeter and logind poweroff. No dmabuf, DRM scanout, zero-copy, Xwayland, GNOME/KDE parity or physical-hardware claim; libgallium is a staged image asset under the v1 package caps. |
| Sway 1.9 (nested) | **Bounded M1** | Real Ubuntu Sway 1.9 / wlroots 0.17 through the Linux ABI on the nested pixman software renderer, hosting a GTK3 session shell. `ferrum-sway` is fully package-installed (Sway, swaybg wallpaper and the static `sway-session` helper) and `make test-dm-sway` proves typed greeter -> PAM -> logind -> installed Sway -> QMP wallpaper/client pixels/input -> logout -> painted greeter -> logind poweroff. No DRM/GBM/EGL, swaybar/lock/idle, portal, Xwayland, multi-output or physical-hardware claim. |
| KDE Plasma 5.27 (packaged) | **Bounded M1, installable session** | The real Ubuntu 24.04 Plasma 5.27.12 / KWin 5.27.11 / KF5 5.115 / Qt 5.15.13 runtime is the `ferrum-plasma*` `.fpkg` v2 set (`ferrum-plasma-runtime` 1845 files/205 MiB, `ferrum-plasma` 2306 files/41 MiB, `ferrum-plasma-icons` 3537 files/8 MiB, `ferrum-plasma-wallpapers` 1 file), installed by the guest `pkg` manager and started by `ferrum-session --session plasma` through the `plasma-launch` supervisor.  KWin runs as a *nested* Wayland compositor on the native `wl_shm` parent (`--socket`, Wayland output backend, `KWIN_COMPOSE=Q` QPainter software compositing: no DRM, GBM, EGL, libinput or udev seat), and `plasmashell` runs on KWin's socket.  `make test-dm-plasma` covers fresh FFS2 -> guest `pkg install` of the seven-package closure -> `pkg verify` -> fsck -> reboot -> greeter -> PAM/logind -> Plasma -> QMP panel/wallpaper -> a real `konsole` window -> loginctl -> logout to a repainted greeter -> logind poweroff -> fsck.  Plasma 5.27 is the reachable generation here (Ubuntu 24.04 ships no Qt6/KF6 Plasma 6, and Plasma 6's KWin output backend needs DRM/GBM/EGL).  No Plasma 6/Qt6/KF6, DRM scanout, GPU-composited KWin, libinput seat, `plasma_session`/`ksmserver` session-manager, system-bus service ecosystem (UPower/NetworkManager/polkit/PackageKit), X11 Plasma session, full Breeze theme (the icon package is a bounded size subset) or physical-hardware claim. |
| Xfce/Weston | **Not implemented** | No toolkit-desktop integration; the bounded guest Mesa virgl EGL/GBM path exists, but neither desktop is integrated. |
| X11 via Xwayland | **Bounded M1** | Real Ubuntu 24.04 Xwayland 24.1.6 through the Linux ABI in rootless mode on the `wl_shm` compositor; `xwayland_shell_v1`, `x11-probe` and `xeyes` render; the standalone X11 lane has no XWM/GLX/Xorg server, while the GNOME nested session uses Xwayland glamor/DRI3 on the virgl render node. |
| GPU-composited desktop, compositor EGL/dmabuf buffers | **Bounded: CPU composite default, zero-copy fullscreen opt-in** | GNOME's native parent imports Xwayland's `wl_drm` prime buffers and calls `FERRUM_DMABUF_SYNC`; Hyprland renders on the virgl node and reads its FBO back into `wl_shm` in the packaged session. The native compositor's default remains CPU composition into a dumb buffer. `zwp_linux_dmabuf_v1` v3 import plus `--direct-scanout` binds one fullscreen linear XRGB8888 dma-buf through `PRIME_FD_TO_HANDLE`/`ADDFB2`/`SETCRTC` with no CPU readback (`make test-dmabuf`, `tests/gpu/dmabuf_wl_client.c`); any second surface, cursor, scale/crop or ARGB buffer falls back to CPU. A Linux-ABI Mesa virgl EGL/GBM client and direct-KMS ADDFB2 probe also exist (`make test-egl-gbm`). |

Evidence: `user/desktop/`, `user/gui/`, `user/wayland/`, `Makefile` targets
`test-gui-shell`, `test-desktop`, `test-browser-desktop`, `test-wayland`,
`test-wayland-native`, `test-wayland-clipboard`, `test-gtk`, `test-gui`,
`test-gui-uefi`, `test-gnome`.

## Two desktop paths

The two desktops are independent programs with different pixel and input
paths. `/bin/desktop` is compiled by `user/build.sh` from
`user/programs/desktop.rs` + `user/gui/*`, ships in the default userland
image, and is started by `gui` / `desktop` / `startx`. It uses
`SYS_FB_INFO`/`SYS_FB_MAP` and the kernel `SYS_INPUT` queue, with four
windows, three workspaces, and Terminal, Files, Monitor and About.

`/disk/bin/ferrum-desktop` is built by `user/desktop/build.sh` from
`user/desktop/*` as a native Wayland client: `wl_shm` memfd buffers and
`wl_seat` evdev input through the compositor, seven application types, five
client-side workspaces, and Terminal, Clock, About, System Monitor, Keybindings and
Clipboard Notes.  The Settings application adds a seventh shell-owned window
(`ferrum.settings`) using the shared store/validators in
`user/settings_core.rs`.  The Wayland binaries are not in the embedded initrd;
test images inject them into FFS2.

The Wayland shell never opens `/dev/fb0` or `/dev/dri/card0`. It calls
`SYS_GUI(true)` only to suppress the kernel console input path while it owns
the keyboard, then `SYS_GUI(false)` on exit; the pixel path is unchanged. The
framebuffer desktop does the same and draws directly into the mapped
framebuffer.

Evidence: `user/desktop/main.rs`, `user/desktop/toolkit.rs`,
`user/wayland/main.rs`, `user/wayland/native_main.rs`, `user/build.sh`,
`user/desktop/build.sh`, `kernel/src/syscall.rs` (`SYS_GUI`).

## Native Wayland toolkit

`user/desktop/toolkit.rs` is a small explicit Wayland client, not a widget
framework. `Desktop::new(path)` connects, binds `wl_compositor`, `wl_shm`,
`wl_seat`, `wl_output`, `xdg_wm_base` and (when advertised)
`wl_data_device_manager`, obtains pointer/keyboard objects, and reads the
output mode. The toolkit provides role-less layers (`create_background`,
`create_panel`, `create_dock`, `create_layer`), xdg toplevel lifecycle
(`new_window`, `render_window`, `resize_window`, `toggle_maximize`,
`raise_window`, `unmap_window`/`map_window`, `close_window`), the launcher
layer, and the event pump.

`new_window` performs the no-buffer commit, waits for
`xdg_toplevel.configure` plus `xdg_surface.configure(serial)`, sends
`ack_configure`, then allocates the first ARGB buffer; the logical body is
surrounded by the transparent shadow margin. `resize_window` allocates a new
ARGB buffer for a nonzero configure size, restores the base size for `0,0`,
and keeps at most two retired buffers. Pointer events carry surface-local
coordinates; keyboard events carry raw evdev codes, modifier bits and a
serial. The toolkit uses standard `xdg_toplevel.move` for titlebar drag,
`set_maximized`/`unset_maximized` for the maximize circle, and toplevel plus
surface destruction for close.

There is no private shell protocol. `raise_window` is a protocol-clean
unmap/remap with a sync barrier: attach-NULL, commit, round-trip, then attach
the buffer and commit again. The compositor treats the remap as a new map and
applies its normal raise/focus policy; a frame with the window absent is
possible.

### Window chrome

Every floating window carries an 8 px transparent ARGB shadow margin, a 10 px
body radius, a 1 px border, a 30 px titlebar, a per-application accent tick,
and circular close/maximize controls. The compositor does not draw
decorations; there is no xdg-decoration or server-side titlebar. A maximized
window uses the full output with square corners and no shadow margin.

Body sizes are Clock 320x214 (`ferrum.clock`, periwinkle), Ferrum Terminal
520x330 (`ferrum.text`, green), About FerrumOS 430x286 (`ferrum.about`,
lavender), System Monitor 450x300 (`ferrum.system`, cyan), Keybindings
500x380 (`ferrum.cheats`, yellow) and Clipboard Notes 500x230 (`ferrum.notes`,
green). The app id is the xdg `app_id`, not a desktop file.

### Shell layout

The shell is one process with a fixed application set and a bounded window
model.

* **Wallpaper**: full-output XRGB8888 layer with a vertical gradient, three
  integer aurora glows, a dot matrix, concentric rings and a low-contrast
  FerrumOS wordmark.
* **Top bar (panel)**: 44 px ARGB layer containing a 36 px rounded body at
  `(6,4)`, a launcher button, `FERRUM`/`NOCTURNE` wordmark, five workspace
  pills, taskbar chips for the active workspace, a centred `HH:MM` clock in
  the 16x32 face, and date, memory, task and uptime status chips.
* **Dock**: 78 px ARGB layer attached at the bottom; the visible body is
  66 px with seven 54 px tiles, 8 px gaps, active underlines and per-app glyphs.
  Tiles launch an application or raise an existing one.
* **Launcher**: a full-screen ARGB layer mapped above the windows, with a dim
  backdrop and a 560x420 panel (clamped on small outputs), a 3x3 grid of
  168x92 tiles for seven apps, and an input region restricted to the panel. Clicks outside
  pass through and close it. This is a client-drawn role-less surface, not an
  xdg popup or layer-shell surface.
* **Windows**: initial Clock and Terminal toplevels, plus launcher-created
  Clock, Terminal, About, System Monitor, Keybindings, Clipboard Notes and
  the external Browser toplevel.
  The shell opens the Terminal first and the Clock second, so the initial
  cascade has the smaller Clock on top.

The panel and dock are ordinary z-ordered surfaces, not layer-shell. A window
moved over the top strip covers it until moved away or the visible part of the
bar is clicked. Clicking a role-less shell surface never raises it.

### Workspaces and shortcuts

Workspaces are client-side only: five tags, with visibility implemented by
unmapping the toplevels that do not belong and remapping the ones that do.
There is no workspace protocol and no foreign-toplevel discovery.

| Chord | Action |
|---|---|
| `Super+1..5` | switch workspace |
| `Super+Return` / `Super+T` | open or raise Ferrum Terminal |
| `Super+Space` / `F1` | toggle launcher grid |
| `Super+C` / `Super+A` / `Super+S` | open or raise Clock / About / System Monitor |
| `Super+,` | open or raise Settings |
| `Super+N` / `Super+/` | open or raise Clipboard Notes / Keybindings |
| `Super+B` | launch the Browser xdg_toplevel (or raise the running instance) |
| `Super+Tab` / `Super+M` | cycle visible windows / maximize or restore |
| `Super+W` / `Super+Q` | close focused window / quit desktop |
| `Esc` | close the launcher; the compositor's Esc policy also closes a focused toplevel |

Application shortcuts use Meta. F1 and Esc are the only unmodified bindings;
Ctrl is reserved for the terminal and the Notes field. Workspace switching
remaps the remembered window last and then raises it once, so the restored
workspace ends with the expected active titlebar rather than an inactive one.

Evidence: `user/desktop/toolkit.rs`, `user/desktop/shell.rs`,
`tests/desktop/desktop_test.py`.

## Theme tokens

The default theme is **Ferrum Nocturne**, identified on the serial log as
`DESKTOP-THEME name=ferrum-nocturne`. Every value is a software pixel
constant in `user/desktop/theme.rs`; there is no CSS, GTK theme, icon font,
compositor shader or animation engine.

| Token group | Values | Use |
|---|---|---|
| `CRUST` / `SHADOW` / `BASE` / `MANTLE` | `#07090f` / `#04050a` / `#0b0e16` / `#10141f` | letterbox, shadow, wallpaper base, one step above |
| `SURFACE0` / `SURFACE1` / `SURFACE2` | `#161b28` / `#1d2333` / `#262e42` | bar/dock/cards, inactive chips, active tile |
| `OVERLAY` / `BORDER` / `BORDER_SOFT` | `#39425b` / `#333c54` / `#242b3d` | outlines and separators |
| `TEXT` / `SUBTEXT` / `MUTED` / `FAINT` | `#dde5f7` / `#a7b2cc` / `#6f7a98` / `#4a5570` | primary to faint ink |
| `ACCENT` / `ACCENT_HI` / `ACCENT_DIM` | `#8aa9ff` / `#bfd0ff` / `#3d4f80` | periwinkle accent, heading, focus border |
| `LAVENDER` / `CYAN` / `GREEN` / `YELLOW` / `RED` | `#c2a8ff` / `#8edcff` / `#92dbb0` / `#f0cf9a` / `#f29b9b` | About, System, Terminal/Notes, Keybindings, close |
| `WINDOW` / `TITLE_ON` / `TITLE_OFF` | `#11151f` / `#1d2436` / `#151a25` | body, focused titlebar, inactive titlebar |
| `CLOSE_BG` / `MAX_BG` | `#3a232b` / `#232a3c` | circular controls |
| `CLOCK_BG` / `TEXT_BG` / `STATUS_BG` | `#0f1420` / `#0c0f16` / `#163427` | Clock, terminal content, terminal status |
| `ABOUT_BG` / `SYSTEM_BG` / `CHEAT_BG` / `NOTES_BG` | `#121827` / `#0f1622` / `#101420` / `#101826` | application bodies |
| `MENU_BG` / `MENU_ITEM` | `#151a27` / `#1d2436` | launcher panel and tiles |

Typography is the shared Spleen 8x16 CP437 bitmap face (`kernel/src/font.rs`,
BSD-2-Clause; generated from `system/fonts/spleen-8x16-ibm-437.bdf`)
at theme scales 1x, 2x and 3x (8x16, 16x32, 24x48); the Canvas primitives
clamp a requested scale to 1..4. Spacing tokens are 4, 8, 12, 16, 24 and 32
logical pixels. Corner radii are 6, 10, 13 and 18. Window chrome is 8 px
frame, 30 px titlebar and 10 px body radius. The font is ASCII plus a
CP437 mapping in the terminal; there is no shaping, fallback or full Unicode
coverage.

The alternate **Ferrum Ember** palette reuses the same layout and typography
with a warm accent `#ffb787`, warm bar surface `#241b17` and wallpaper
`#120b07`..`#24160f`.  Only the dynamic tokens (`accent`, `accent_dim`,
`surface0`, `wall_top`, `wall_bottom`, per-app accents) switch; the default
Nocturne returns are the exact constants above, so the default pixel contract
is unchanged.  Settings persists the choice as `theme=ferrum|ember`.

Evidence: `user/desktop/theme.rs`, `user/desktop/ui.rs`,
`user/desktop/widgets.rs`, `tests/desktop/desktop_test.py` palette checks,
`tests/desktop/settings_gui_test.py` default and Ember pixels.

## Applications

| Application | Host | Content |
|---|---|---|
| Ferrum Terminal | Wayland shell | Real kernel PTY running `/bin/sh -i`; VT100/xterm subset; 200-row scrollback; resize through `TIOCSWINSZ`; shell exit and Enter-respawn. |
| Clock | Wayland shell | Live RTC time/date plus uptime, task count and free memory. |
| About FerrumOS | Wayland shell | `/etc/version`, ABI, compositor/protocol, output, tasks, memory, uptime and clock; states CPU-only, no GPU/EGL, text clipboard. |
| System Monitor | Wayland shell | Live `SYS_INFO` memory meter, tasks, CPUs, uptime, display, TSC and ABI. |
| Settings | Wayland shell | Four-pane hostname/network/palette/About window over the shared settings store; runtime-before-store Apply, Revert, bounded fields. |
| Keybindings | Wayland shell | Seventeen keycap rows documenting the bindings above. |
| Clipboard Notes | Wayland shell | Single-line 1024-character field, caret and selection, Ctrl+A/C/X/V via `wl_data_device`; no multi-line, undo, images or history. |
| Terminal / Files / Monitor / About | Framebuffer desktop | In-app command console with `run` and a pipe (not a PTY); directory browser with 48 entries, 4096-byte preview and rename; live counters; static system summary. |
| Browser | Wayland shell (external client) / framebuffer | The shell spawns the embedded-initrd `/bin/browser` with `--wayland` and `FERRUM_WAYLAND`; it maps as an external `ferrum.browser` xdg_toplevel showing `about:ferrum`, and the shell reaps it non-blocking. The same Boa-linked engine also runs as a full-screen native framebuffer program. Own DOM/HTML/CSS/JS and `file://`, HTTP and HTTPS. See [BROWSER.md](BROWSER.md). |

The shell has no foreign-toplevel protocol, so the browser is not a
shell-owned window: it is not in the taskbar, workspace hiding does not remap
it, and it owns its close box and keyboard lifecycle. The shell's fixed `Kind`
enum contains Clock, Text, About, System, Cheats, Notes, Settings and Browser;
the Browser arm only spawns the external client.

### Settings application

`Super+,` and the launcher grid open the shell-owned **Settings** toplevel
(titled `Settings`, app id `ferrum.settings`, 660x480 body).  It is a native
toolkit window: no GTK/Qt, WebKit, Linux ABI, D-Bus daemon, PAM or policy kit.
The four panes are **System**, **Network**, **Appearance** and **About**.
`user/settings_core.rs` is included once in the desktop binary, so the GUI and
`/bin/settings` share the same keys, defaults, parser/serializer, atomic
`settings.conf.tmp`+rename write and IPv4/prefix/hostname/theme validators.

* System shows the editable hostname, the live `SYS_HOSTNAME` value,
  `/etc/version`, the `0.1.0-alpha.1` release, uptime, the native ABI and the
  live `SYS_NETCTL` link/address/source summary.  Apply validates with
  `settings_core::valid_hostname`, calls `hostname_set` **first**, then writes
  the store.
* Network selects DHCP or static, edits IPv4 address/prefix/gateway/DNS, shows
  the live link/address/source/DHCP lease and attempts, and offers Apply and
  Revert.  Static values pass `parse_ipv4`/`parse_prefix` and
  `valid_static_ipv4` before `netctl_set`; DHCP uses a bounded `netctl_dhcp`.
  The store is written only after the runtime call succeeds, so a rejected or
  failed Apply cannot persist a new configuration.  A store write that fails
  after a successful runtime apply is reported as a partial failure.
* Appearance offers the in-tree **Ferrum Nocturne** default and the alternate
  **Ferrum Ember** palette.  Selecting one switches the bar, dock, workspace
  pill, wallpaper and window accents immediately (the shell repaints every
  themed surface) and then persists `theme=ferrum` or `theme=ember`.
  A CLI-written theme value with no palette is shown explicitly and falls back
  to Nocturne rather than inventing a palette.
* About states `FerrumOS`, `0.1.0-alpha.1`, the native ABI and the explicit
  non-claim: the serial console and desktop run as uid 0; there is no
  authentication, PAM, user separation or settings daemon, so this window is
  not a security boundary.

Keyboard and pointer operation: Tab/Shift+Tab move through the four tab
buttons, fields, mode buttons, theme cards and Apply/Revert; Enter activates
the focused item (and applies when a field is focused); Esc closes the window;
clicking tabs, fields, mode buttons, theme cards and action buttons works.
Fields are single-line and bounded (hostname 64 bytes, IPv4 15, prefix 2) with
Backspace/Delete/Left/Right/Home/End, Ctrl+U clear, a visible caret and no
panics on invalid text.  Status text distinguishes success, rejection and
partial runtime/store outcomes.

`make test-settings-gui` boots BIOS q35 with virtio-gpu/virtio-tablet, drives
`Super+,` and the launcher tile, edits fields with QMP input, proves
hostname/static/DHCP apply and invalid rejection, Revert, the live Ember
top-bar pixel, About and clean Esc/Meta+W close, then reads the store and live
hostname back through `/bin/settings show`, `settings get net.ip` and
`/bin/hostname` after the desktop exits.  It does not claim physical hardware,
authentication, user separation or a settings daemon.

### Terminal

Each Ferrum Terminal window opens `/dev/ptmx`, reads the slave number with
`TIOCGPTN`, unlocks it with `TIOCSPTLCK`, opens `/dev/pts/N`, sets
`TIOCSWINSZ` from the window geometry, and spawns `/bin/sh` with
`argv = ["sh", "-i"]` and the slave as stdin, stdout and stderr. The
environment sets `TERM=dumb`, `PATH=/bin:/disk/bin`, `HOME=/`,
the native `PS1` default `ferrum:\u@\h:\w\$ ` and `IFS`. The master is read nonblocking and parsed.

`sh` calls `setsid()` and `TIOCSCTTY` on a tty stdin, so the child owns a
session, controlling terminal and foreground process group. Ctrl-C, Ctrl-Z and
job control therefore use the kernel PTY line discipline rather than a text
widget. Keys are written to the master unchanged. The parser is a bounded
VT100/xterm subset: cursor motion, erase, insert/delete, scroll regions, SGR
16-colour, cursor visibility, save/restore, index/reverse-index, OSC title
consumption and UTF-8 to CP437 glyph mapping.

Limits: 200 columns, 64 rows, 200 rows of scrollback, 64 KiB parsed per poll.
Pointer reporting is forwarded to the PTY when the application enables DEC
1000/1002 (1006 selects SGR encoding, otherwise the x10 form is used), so a
TUI such as `/bin/edit` receives real press/drag/release reports; the
terminal still has no mouse-aware widget of its own.

The scrollback is live, not decorative: `scroll` keeps the last 200 rows that
scrolled off the primary screen and `view` counts how many of them are shown
above the live grid. Wheel notches (`wl_pointer.axis` -> `Event::Axis`, three
rows per notch), PageUp/PageDown (one screenful less a row) and
Shift+PageUp/Down move the viewport; plain PageUp/PageDown is forwarded to an
application holding the alternate screen so `less`/`vim` keep their own paging.
The status bar replaces the muted `live` tag with an accent `SCROLL n/m` and a
`history` tag, so a scrolled-back terminal is unmistakable. Any other key snaps
to the live edge before the bytes reach the PTY (`DESKTOP-TERM-LIVE
reason=input`), because a shell that consumes keystrokes while showing old
output looks frozen. New output while scrolled back grows `view` so the reader
keeps the same rows instead of being dragged along by a background job; a
resize reflows history rows with the live grid and re-clamps the position.
Every scroll transition logs `DESKTOP-TERM-SCROLL view= max= at_bottom=
indicator="..." top="..."`.

Not implemented: bracketed paste,
sixel/graphics, 256-colour and truecolour SGR (mapped to 16), and application
cursor-key mode. There are no scrollback search/copy-mode keybindings and no
unbounded history: 200 rows is the cap. The gate types `echo termok`, then
`cat /disk/scroll.txt`, wheels up, pages with PageUp/PageDown, and requires an
older fixture row, the `SCROLL n/m` indicator in both the log and status-bar
pixels, and a typed command to snap back to live and run; it is not a
terminal-emulator conformance suite.

Evidence: `user/desktop/shell.rs` (fixed `Kind` set and app bodies),
`user/desktop/term.rs`, `user/gui/*`, `user/programs/desktop.rs`,
`user/browser/main.rs`, `tests/desktop/desktop_test.py`.

## Clipboard and desktop IPC

The Wayland clipboard is part of the compositor, not the kernel. The
compositor advertises `wl_data_device_manager` v3 and implements
`wl_data_source`, `wl_data_offer`, `wl_data_device` selection and
drag-and-drop. Payloads travel over compositor-created pipes:
`wl_data_offer.receive` supplies a write end, the compositor forwards it as
`wl_data_source.send`, and the reader sees EOF. Source cancellation, selection
replacement, `selection(NULL)`, DnD actions, enter/leave/drop/finish and
bounded MIME lists are implemented (16 MIME types per source, 255-byte names).

The toolkit exposes `copy_text`/`paste_text` for `text/plain;charset=utf-8`,
with `text/plain` fallback. Limits: 2048 transferred bytes, eight sources,
eight offered MIME types and a 15-second read timeout. Clipboard Notes uses
this path for Ctrl+A/C/X/V; its field holds at most 1024 characters. The gate
first proves two protocol clients can set, read, replace and cancel a
selection, then proves Notes copy/paste and checks a QMP pixel.

A second, independent clipboard exists in the kernel for the framebuffer
desktop: `SYS_CLIPBOARD_SET` (43) and `SYS_CLIPBOARD_GET` (44), one global
4096-byte slot used by the framebuffer terminal's `copy`/`paste`. The Wayland
Notes field does **not** use it.

The transport underneath both paths is native AF_UNIX: stream, datagram and
seqpacket endpoints, pathname and abstract names, `SCM_RIGHTS`, `memfd_create`,
`mmap_fd` and `poll`. Kernel limits include 128 endpoints, a 1 MiB queue, 64
queued segments, 108-byte names and 200 descriptors per message; memfds are
capped at 16 MiB each. The compositor wire layer accepts at most 16
descriptors per receive and a 65,532-byte message.

Native D-Bus (`user/dbus/`, `make test-dbus`, `make test-dbus-full`,
`make test-dbus-services`, `make test-dbus-glib`) is a separate IPC service.
`dbusd --system` listens
on `/run/dbus/system_bus_socket`; `dbusd --session` uses
`/run/user/<uid>/bus` (or `--address`). Both run the same wire/auth/name
implementation. The system bus loads a bounded `.busconfig` subset from
`/disk/etc/dbus-1/system.conf` or `/usr/share/dbus-1/system.conf` with ordered
`allow`/`deny` rules for `own`, `send` and `receive` selected by user or
group, plus `<allow eavesdrop="true"/>` for monitor mode and `<limit>` names
for `max_message_size`, `max_outgoing_bytes`, `max_pending_call_replies` and
`max_completed_connections` (all clamped to what the broker enforces
honestly); the session bus defaults to allow. This is not PolicyKit or an LSM
and the serial console/desktop still run as root. `.service` activation reads
`/usr/share/dbus-1/services` plus the admin
`/disk/etc/dbus-1/{system,}services` directories, and handles Exec failure,
early child exit, pending-call delivery and restart after exit. A `.service`
whose `Exec` is a dynamic Linux-ABI program is launched through the kernel's
Linux spawn when the native loader rejects it, so real GDBus services can be
activated.

Broker protocol coverage: SCM_RIGHTS descriptors travel in method calls,
method replies and broadcast signals (per-connection `UNIX_FD` negotiation
required, bounded to 16); match rules accept `type`, `interface`, `member`,
`path`, `path_namespace`, `sender`, `eavesdrop`, `arg0`..`argN` (up to 8
positional string constraints) and `arg0namespace`; `NameOwnerChanged`,
`NameAcquired`/`NameLost` and service `PropertiesChanged` broadcast normally.
The bus object exports `org.freedesktop.DBus` (Hello/RequestName queueing and
`DoNotQueue`/`ReplaceExisting`/`AllowReplacement`, List*/Get*/StartServiceByName
with the 1/2 wire codes), `org.freedesktop.DBus.Properties`,
`org.freedesktop.DBus.Introspectable` (full generated XML plus `/`, `/org` and
`/org/freedesktop` ancestor nodes), `org.freedesktop.DBus.ObjectManager`,
`org.freedesktop.DBus.Peer` and `org.freedesktop.DBus.Monitoring`
(`BecomeMonitor`, read-only eavesdrop connections gated by policy). Activation
is asynchronous: first-call pending queues are bounded and time out with
`TimedOut`, and connection slots/queues are bounded per bus. Not implemented:
`<include>`/`<standard_session_servicedirs>`, systemd/socket-activation
dependencies (`SystemdService=`, `AssumedProviders`), SELinux/AppArmor
labelling and per-message descriptor accounting beyond the queue bounds.

The real libdbus-1.so.3 and GLib/GDBus clients interoperate through the Linux
ABI; `make test-dbus-glib` stages the host `gdbus` and its shared-library
closure and drives `gdbus call`/`introspect`/`monitor` against the broker plus
an activated GLib service (`gdbus-triggered .service activation`,
`Properties.GetAll`, `PropertiesChanged`, monitor mode). Desktop-facing services are `org.freedesktop.login1` (real session
records; ListSessions/GetSession/Lock/Unlock/PowerOff/Reboot, with power
requiring `logind --allow-power`), `org.freedesktop.NetworkManager`
(`netmanagerd`: live `eth0` Device/Settings/IP4/DHCP state, real
ActivateConnection DHCP/static activation), `org.freedesktop.UPower`
(`upowerd`: honest empty power-device list and DisplayDevice absence),
`org.freedesktop.Accounts` (`accountsd`: `/disk/etc/passwd` users plus
writable FFS2 preference/passwd/shadow-lock state), `org.freedesktop.PolicyKit1`
(`polkitd`: action catalog, native root/challenge decisions and a uid-0
authentication-agent protocol), `org.freedesktop.ColorManager` (`colord`:
empty device/profile inventory), the session
`org.freedesktop.portal.Desktop` Settings/NetworkMonitor interfaces
(`portald`), `org.ferrum.Network1` (read-only kernel `SYS_NETCTL` bridge),
`org.ferrum.Settings1` (bridge to `/disk/etc/ferrum/settings.conf`) and the
notification service.  The portal deliberately does not advertise Screenshot,
FileChooser, ScreenCast, Notification or OpenURI (no compositor screencopy,
portal file dialog or cross-process image pipeline); those calls are absent
rather than fake successes.  The PolicyKit interactive password round-trip is
an **explicit non-claim**: `polkit-agent`/`polkit-verify` are the intended
out-of-process path, but the helper round-trip does not complete in the
current TCG run, and the 31 MiB Argon2 work mapping competes with the 32 MiB
native mmap arena in a process that also owns a D-Bus heap.  It is not part
of the focused gate.  No GUI polkit dialog,
per-user session store, notification toast UI or Hyprland/GNOME-specific
portal backend is claimed. `org.ferrum.Notifications1.InvokeAction` is the
explicit action trigger; there is no clickable panel integration.
`svcd`/`svc` provide an independent service supervisor.
See [USERLAND.md](USERLAND.md).

Clipboard gaps: no primary selection, images or rich MIME conversion, manager
or history, DnD source/target UI, external-toolkit clipboards, input method or
accessibility (AT-SPI).

Broker gates and their evidence (all run on the merged tree, TCG, one QEMU
at a time): `make test-dbus` (BIOS+UEFI, native protocol selftest, 144
checks), `make test-dbus-full` (real libdbus-1 client, activation,
Properties/ObjectManager, notifications), `make test-dbus-services`
(system+session buses, `.busconfig` allow/deny, GDBus, fd-in-reply, argN
match rules, monitor mode), `make test-dbus-glib` (host `gdbus`
call/introspect/monitor driven through the Linux ABI plus an activated GLib
service, PropertiesChanged and BecomeMonitor) and `make test-dbus-desktop`
(NetworkManager/UPower/Accounts/PolicyKit/ColorManager/portal, BIOS; UEFI is
the same test without `--no-uefi`).

Evidence: `user/wayland/compositor.rs`, `user/desktop/toolkit.rs`,
`user/desktop/shell.rs` (`notes_key`), `kernel/src/clipboard.rs`,
`kernel/src/unix_socket.rs`, `kernel/src/memfd.rs`,
`tests/wayland/clipboard_test.py`.

## Minimal Wayland compositor

The compositor core in `user/wayland/` is a hand-written wire server. It does
not link libwayland, libdrm, libinput, libxkbcommon, GBM, EGL or GL. The same
`compositor.rs`, `wire.rs`, `drm.rs` and `input.rs` build two binaries:

| Binary | ABI | Use |
|---|---|---|
| `build/diskbin/wayland` | Linux-ABI static `std`/glibc | `make test-wayland`, `test-libwayland`, `test-gtk` |
| `build/diskbin/wayland-native` | Native `no_std` + `alloc`, native syscall table | `make test-wayland-native`, `test-desktop`, `test-wayland-clipboard` |

The protocol, DRM, input and wire modules are shared; only the entry point,
the `sys_linux.rs`/`sys_native.rs` backend and the allocator shim differ. The
native backend uses the native syscall table for `open`, `read`, `close`,
`ioctl`, `sendmsg`/`recvmsg` with `SCM_RIGHTS`, `mmap_fd` and `poll`; it
cannot silently fall back to Linux syscalls.

### Protocol surface

| Global | Version | Implemented subset |
|---|---:|---|
| `wl_compositor` | 4 | surfaces, regions, buffer scale, attach offsets, damage, frame callbacks, buffer release |
| `wl_shm` | 1 | ARGB8888 and XRGB8888 memfd pools; pool resize; stride/size validation |
| `wl_seat` | 5 | pointer and keyboard; touch capability only from a real multi-touch evdev node |
| `wl_output` | 4 | **two** outputs: the DRM scanout plus an optional synthetic companion (`--output WxH`); per-output name/description/mode/fractional scale |
| `xdg_wm_base` | 5 | `xdg_surface`, `xdg_toplevel`, `xdg_popup`, `xdg_positioner`; configure_bounds/wm_capabilities; no server titlebar |
| `wl_data_device_manager` | 3 | selection, DnD, pipe payloads, source cancellation |
| `wl_subcompositor` | 1 | sync/desync `wl_subsurface`, parent/sibling stacks, destroy |
| `wp_viewporter` | 1 | source crop, destination size, unset |
| `wp_fractional_scale_manager_v1` | 1 | `preferred_scale` from the surface's output (120 = 1.0); `--scale N` sets the scanout output |
| `zxdg_output_manager_v1` | 3 | per-output logical position/size/name/description; `done` |
| `zwlr_layer_shell_v1` | 5 | background/bottom/top/overlay bands, four-edge exclusive zones, margins, keyboard interactivity (none/exclusive/on-demand), ack_configure |
| `zxdg_decoration_manager_v1` | 1 | client-side fallback: a server-side request is answered with mode=client_side |
| `xdg_activation_v1` | 1 | tokens, `done`, surface activation with focus + activated configure |
| `zwp_relative_pointer_manager_v1` | 1 | relative motion for a bound wl_pointer |
| `zwp_pointer_constraints_v1` | 1 | lock/confine with one constraint per surface; locked/confined events |
| `zwp_tablet_manager_v2` | 2 | advertised with an honest empty device list: no tablet/tool/pad event is invented |
| `zwp_primary_selection_device_manager_v1` | 1 | per-source MIME offers, `receive` routed to the owner's `send` pipe |
| `ext_data_control_manager_v1` | 1 | selection and primary-selection sources/devices over the same payload path |
| `zxdg_exporter_v2` / `zxdg_importer_v2` | 1 | bounded toplevel handles; transient-parent import |
| `zwp_idle_inhibit_manager_v1` | 1 | per-surface inhibitors, eight per compositor |
| `zwlr_gamma_control_manager_v1` | 1 | `failed` per output: virtio-gpu reports no LUT and `set_gamma` is rejected |
| `wp_linux_drm_syncobj_manager_v1` | 1 | surface sync object plus imported DRM syncobj timelines; acquire/release points recorded |

Multi-output: the first output is the DRM scanout; `--output WxH[@scale]`
appends a synthetic **companion** head (FERRUM-2) at the scanout's right edge
with its own `wl_output`, `zxdg_output_v1` geometry, scale and hit-test region.
Because virtio-gpu exposes one CRTC, companion-head surfaces are *mirrored*
onto the single scanout (logged once as `WAYLAND-MIRROR`); they are still
independent logical outputs for protocol, input routing and enter/leave. A
second physical connector is a further entry in `OutputState`.

Layer-shell surfaces stack in per-layer z bands (background below windows,
top/overlay above) and their exclusive zones shrink the output work area used
by the floating/tiling placement. The 48 px panel strip remains the default
for the shipped shell when no layer bar is mapped.

`wl_surface` supports attach offsets, `damage_buffer`, `frame`, opaque and
input regions, buffer scale and the normal commit lifecycle.
`zwp_linux_dmabuf_v1` v3 advertises XRGB8888/ARGB8888 with explicit linear
modifiers; the default path maps a dma-buf into the CPU compositor on first
use, while `--direct-scanout` unredirects one fullscreen linear XRGB8888
buffer through card0. Explicit sync (`linux-drm-syncobj-v1`) records the
acquire/release points and imports the client's DRM syncobj timeline fd, but
the kernel reports `DRM_CAP_SYNCOBJ_TIMELINE = 0`, so a timeline point cannot
actually be waited on: the object exists and the protocol requests are
validated, while the CPU composite reads the shm/dmabuf contents itself. This
is *not* a working dma-fence handoff and must not be claimed as one. There is
no hardware cursor or overlay plane; the compositor draws a software arrow
(or a client `set_cursor` surface) into the CPU scanout, and direct mode
suspends that arrow rather than pretending to overlay it.

`xdg_popup` placement uses copied positioner rules: anchor rect, anchor,
gravity, offset, flip and slide constraints, explicit grab, inside-press
survival and outside-click `popup_done`. `xdg_popup.reposition` is a version-3
request and is rejected by the version-1 implementation. `wl_subsurface`
supports parent-relative shm composition, sync caching, desync commits,
sibling stacks and destroy, with a depth cap of 16; input regions are
inherited down the chain, and an empty child region falls through. The desktop
shell uses neither popups nor subsurfaces.

The popup and subsurface parent relations are validated as trees. A
`get_popup` whose parent surface already descends from the requesting surface
is a `xdg_wm_base` protocol error (`invalid_popup_parent`), and the dismissal
walk is iterative with a visited set, so a malformed or hostile client cannot
drive the compositor into unbounded recursion. Every rejected request is
logged as `WAYLAND-ERROR` and disconnects that client only; the compositor
keeps serving the others.

Not implemented at the protocol level: `ext-foreign-toplevel-list` (shell
discovery), screencopy/image-copy, session-lock, input-method/text-input,
accessibility (AT-SPI), pointer-gestures (no gesture device exists),
`wlr-output-management` and hardware-cursor/overlay planes. Layer-shell,
xdg-decoration, xdg-activation, primary selection, idle-inhibit,
pointer-constraints, relative-pointer, tablet-v2 and multi-output are
implemented as described above; tablet-v2 is advertised with no device.

### Frame clock and damage

The compositor now runs a real per-output frame clock over DRM:

* `MODE_PAGE_FLIP` with `DRM_MODE_PAGE_FLIP_EVENT` presents the CPU dumb
  buffer; the kernel queues a `drm_event_vblank` when the transfer/flush is
  complete. `read(2)` on `/dev/dri/card0` and `poll` readiness deliver it.
* `wl_surface.frame` callbacks fire on the *flip that carried the commit*,
  not at commit time; `wl_buffer.release` follows the same frame.
* A new commit inside the current frame interval is coalesced into the next
  frame (the poll timeout wakes at the frame boundary), and damage tracking
  limits the composite to the union rectangle.
* `WAYLAND-FRAME-STATS frames=N flips=N submitted=N completed=N coalesced=N
  damage_only=N full=N full_pct=N damage_pixels=N full_frame_pixels=N
  interval_ms=N last_frame_us=N` is logged at shutdown.

The gate `tests/wayland/desktop_test.py` prints the measured counters. On
BIOS TCG q35/virtio-gpu at 1280x800, two consecutive runs measured
`frames=48 flips=60 completed=59 coalesced=14..25 damage_only=48 full=0
full_pct=0`: every frame was a damage-limited composite, no full redraws.

Commit-to-callback cost, same 120-frame `wlclient-native` workload and host,
three builds (`tests/wayland/perf_test.py`, TCG, one guest at a time):

| Build | client_ms | us/frame | qemu CPU s | wall s |
|---|---:|---:|---:|---:|
| before (no frame clock) | 8866 | 73883 | 3.17 | 12.19 |
| after, `--no-pacing` | 7667 | 63891 | 2.99 | 10.87 |
| after, paced (default) | 18178 | 151483 | 3.91 | 25.11 |

The `--no-pacing` build is the honest like-for-like comparison (present on
every commit): the added per-output bookkeeping and flip-event drain did not
slow the commit path (63.9 vs 73.9 us/frame). The default paced build is
*slower per client frame* by design: it rate-limits presentation to the 60 Hz
frame interval and coalesces up to 25/120 commits, trading wall time for a
stable frame cadence and real completion-driven callbacks. Neither row is a
physical-hardware claim.

The firmware-framebuffer and heap (`--headless`) scanouts have no page flip,
so they keep the synchronous `DIRTYFB` path and `interval_ms=0`; a callback
there still fires after composite.

Not claimed: vblank timestamps (`DRM_CAP_TIMESTAMP_MONOTONIC = 0`), multi-CRTC
vblank routing, atomic commits, async flips, hardware cursor/overlay planes,
or a second physical CRTC. The synthetic companion head is mirrored onto the
one virtio-gpu scanout.

Runtime **hotplug is absent at the session level**. The compositor has a
`set_companion_output(on)` path that would announce/retract the second
`wl_output` with `wl_registry.global`/`global_remove` and `wl_surface.leave`,
but no control surface is wired to it, and the kernel DRM driver has no
connector hotplug event (`docs/DRIVERS.md`: "no hotplug" on the KMS side).
The two outputs are configured at startup with `--output WxH`; adding or
removing a head while a client is connected is not exercised by any gate.

### Window and input policy

The compositor owns a small policy layer; no private protocol was added.

* **xdg-shell version**: `xdg_wm_base` is advertised at **v5**. The
  implementation is complete through v5: v3 `xdg_positioner.set_reactive`/
  `set_parent_size`/`set_parent_configure` are accepted and
  `xdg_popup.reposition` emits `repositioned` + `xdg_popup.configure` +
  `xdg_surface.configure`; v4 `xdg_toplevel.configure_bounds` is sent before
  a floating configure with the work area (output minus the 48 px panel
  strip); v5 `xdg_toplevel.wm_capabilities` is sent once per toplevel before
  its first configure, advertising window-menu, maximize and fullscreen
  (`set_minimized` is accepted but not advertised because there is no
  minimize state). v6 `suspended` and v7 constrained-edge states are not
  generated, so they are not advertised.
* **Output membership**: a mapping surface receives `wl_surface.enter` for
  every `wl_output` object its client has bound (one enter per output object,
  once), and `wl_surface.leave` when it unmaps or leaves the active tiling
  workspace. Binding `wl_output` after a surface is already mapped re-sends
  the enter for the new object. Clients that care about scale/refresh/output
  identity use this.
* **Stable z-order and raise**: a commit of an already-mapped surface keeps
  its z; only a new map or an explicit raise assigns a new z. A left press
  raises the hit xdg toplevel (and its popup tree), never a role-less
  wallpaper, panel or dock layer.
* **Focus**: a newly mapped toplevel gets keyboard focus; a press sets focus
  to the hit surface's root. If the focused surface is destroyed or its client
  disconnects, the highest mapped surface is refocused. Pointer focus follows
  the hit surface; keyboard focus belongs to the compound root.
* **Move**: `xdg_toplevel.move(seat, serial)` is accepted only while the left
  button is down and pointer focus is the requesting toplevel. Motion is
  clamped to `x in [0, width-64]` and `y in [0, height-32]`, keeping a 64x32
  titlebar area reachable. Left release ends the grab. `xdg_toplevel.resize`
  is parsed but not implemented: no edge resize grab. In opt-in tiling mode a
  managed tiled window rejects the interactive move grab instead of letting
  pointer motion desynchronise its tile rectangle; floating windows use the
  normal grab.
* **Maximize/fullscreen**: `set_maximized`/`set_fullscreen` save the floating
  position, move to `(0,0)`, and send `xdg_toplevel.configure(width, height,
  [state])` plus `xdg_surface.configure(serial)`. Unset restores the saved
  position and sends `configure(0, 0, [])`, which tells the client to return
  to its own base size; the usable maximum is stated by
  `configure_bounds`. The client acknowledges and resizes its shm buffer. The
  shell exposes maximize only.
* **Oversized floating windows**: a floating toplevel that commits a surface
  larger than the work area receives one `configure(work_w, work_h, [])` (a
  real size, not `0,0`) after the mapping commit, so no part of a window is
  silently left off-screen. A window that fits is never reconfigured by this
  path.
* **Unmap**: attach-NULL plus commit unmaps and redraws immediately;
  destroying an attached buffer or resetting a surface also removes pixels.
  This is required for close boxes, workspace hiding and the launcher.
* **Placement**: `get_toplevel` reserves the top 48 logical pixels and
  cascades at `(16 + 32*(i mod 4), 48 + 32*(i mod 4))`. xdg-shell has no
  client-positioned toplevel; the move grab is the only reposition operation.
* **Damage**: commits accumulate screen-space damage; the poll loop composites
  and presents once per iteration, limited to the damage union. New maps,
  unmap transitions, popup placement and complex moves use a full redraw.
  There is no vsync or frame pacing. Frame callbacks and `wl_buffer.release`
  are currently emitted on commit before the once-per-poll composition; correct
  after-composite ordering and flip completion are the next frame-pacing work.

### Starting the desktop

The base image boots to the **text console**.  Two ways to get to Wayland:

```sh
# 1. One command: starts the compositor, waits for its socket, then the shell.
gui                      # same as `wayland` / `desktop` / `startx`

# 2. Compositor only / explicit control.
spawn /bin/wayland-native --socket /run/wayland-0 --width 1280 --height 800
run /bin/desktop
```

`gui` is a single product command: it spawns `/bin/wayland-native`, waits up to
5 s for `/run/wayland-0` to be bound and listening, then spawns `/bin/ferrum-desktop`, and
kills the compositor when the desktop exits (a leaked compositor would hold DRM
master and the evdev nodes, so a second session could not open them).  Both
binaries are in the base initrd -- no test-image injection is needed.  The
session is interactive: the command returns to the prompt when the desktop
exits (Meta+Q, or Ctrl+Q in a window).  A scripted caller that must not block
waits for the desktop's own markers instead of the shell prompt.

The compositor picks its scanout at startup: `/dev/dri/card0` when the machine
has a DRM driver (KMS page flips), otherwise the firmware framebuffer the text
console already uses.  That is why the same `gui` works under `make run`
(no virtio-gpu), under `make test-desktop` (virtio-gpu KMS) and on UEFI
(1280x800 GOP).

Two launch defects were found and fixed while adding
`make test-console-drm` (both meant `gui` only ever worked when a compositor
had already been started by hand):

* the argv handed to `spawn` omitted `argv[0]`, so the compositor's first
  argument was the `--socket` *value*; it printed usage and exited;
* the ready-wait used `vfs::lookup("/run/wayland-0")`, but this kernel's
  AF_UNIX `bind` does not create a VFS node, so the path never appeared and
  the wait always timed out.  `shell::path_exists` now also asks
  `unix_socket::listening_name_exists`, i.e. it waits for a bound, listening
  endpoint with that name.

The layout is a **persisted setting**, not a command-line flag:

```sh
tiling on                # next `gui` starts in master/stack
tiling off               # next `gui` starts floating (default)
tiling status            # what is stored
gui --tiling             # override for this session only
gui --floating           # override for this session only
```

`tiling` writes `desktop.tiling` in `/disk/etc/ferrum/settings.conf`, the same
store the Settings app edits; `settings desktop tiling on|off` and the
Appearance pane's *Tiling* button are equivalent front ends for it.  The shell
reads it at `gui` time, so the preference survives a reboot without typing
`--tiling`.

### Opt-in tiling M1

`wayland-native` and the Linux-ABI `wayland` accept `--tiling`, which turns on
a bounded master/stack policy for normal `xdg_toplevel`s. The default remains
the floating compositor above; without the flag no tiling rectangle, border,
workspace filter or key chord is active. The protocol is unchanged: tiled
clients receive ordinary `xdg_toplevel.configure` plus
`xdg_surface.configure(serial)` and keep their own `wl_shm` buffers.

```sh
spawn /disk/bin/wayland-native --tiling --tiling-gap 8 \
    --tiling-border 2 --tiling-top 48 --tiling-master 50
```

`--tiling-gap` (default 8), `--tiling-border` (2), `--tiling-top` (48, the
shell-panel strip reserved by the floating placement policy) and
`--tiling-master` (50 percent) are clamped to bounded ranges. The work area is
`x=gap`, `y=top+gap`, `width=output_width-2*gap`,
`height=output_height-top-2*gap`. With one tiled window the cell is the whole
work area. With two or more, one master occupies `master%` of
`work_width-gap`, the remaining windows stack vertically on the right with
`gap` between cells, and the last stack cell absorbs integer rounding. Each
cell is separated by `gap`; `border` is drawn inside the cell around the
client rectangle, so the client is configured to the inner rectangle, not the
cell. Borders use `#ffa020` for keyboard focus and `#506078` otherwise.

Tiling state is per `xdg_toplevel`: `workspace` (1..4), stable layout order
(new windows append), the last configured tile rectangle, and the floating
rectangle captured before the first tile. New windows join the active
workspace. Workspace hiding is a compositor filter over rendering and hit
testing; clients stay mapped, and popups/subsurfaces inherit their toplevel's
workspace. There is no workspace protocol.

| Chord | Action |
|---|---|
| `Super+Left/Right/Up/Down` | focus previous/next visible toplevel and raise it |
| `Super+Tab` | focus next visible toplevel |
| `Super+Shift+Left/Right/Up/Down` | tiled: swap order with the previous/next window; floating: move by 32 px |
| `Super+Ctrl+Left/Right` | tiled: master column -/+5% (clamped 20..80); floating: width -/+32 px |
| `Super+Ctrl+Up/Down` | floating: height -/+32 px |
| `Super+1..4` | switch workspace |
| `Super+Shift+1..4` | move the focused window to a workspace without following it |
| `Super+V` | toggle the focused window between tiled and floating |

`Super+V` restores the captured floating rectangle (position and size, clamped
to the output) and sends a normal configure. Toggling back appends the window
to the layout and re-tiles it. Floating move/resize is key-driven only:
`xdg_toplevel.resize` remains unsupported and a tiled window rejects the
interactive move grab, so pointer motion cannot desynchronise a tile.

`set_maximized`/`set_fullscreen` on a tiled window remove it from the layout
and configure the full output with the corresponding state bit; the other
windows expand. Unsetting the state does **not** use the floating `0,0`
restore: the compositor emits the window's tile configure again. Floating
windows keep the existing maximize/fullscreen position/size restore. This is
the path the browser uses for F11; the gate boots `/bin/browser` under
`--tiling`, verifies tile resize, full-output maximize, tile restore and close.
F10 is the test client's fullscreen request, not a compositor binding.

The implementation is still one BSP-pinned output and one `wl_shm`/CPU
composition path. There is no GBM/EGL/GLES in the compositor, DRM atomic modesetting, vblank/frame
pacing, layer-shell, dmabuf, IME, accessibility, multi-output, animation,
drag-to-float, per-workspace configuration or Hyprland/Sway config/layout
parity. This is a tiling M1, not Hyprland.

### Rendering and DRM

The compositor opens `/dev/dri/card0` and uses raw DRM UAPI ioctls:
`VERSION`, `GET_CAP(DRM_CAP_DUMB_BUFFER)`, `MODE_GETRESOURCES`,
`MODE_GETCONNECTOR`, `MODE_CREATE_DUMB`, `MODE_MAP_DUMB`, `MODE_SETCRTC`,
`MODE_DIRTYFB` and `MODE_DESTROY_DUMB`. It selects the first connected
connector's preferred mode, creates one 32-bpp XRGB8888 dumb buffer at that
mode, maps it, binds it to the CRTC, and paints the whole scene into it on the
CPU. `DIRTYFB` is synchronous; there is no page-flip event, ADD_FB object
layer in the compositor, GEM handle path in the compositor, DRM
master/auth/lease, hardware cursor/overlay plane or hotplug; the compositor
cursor is software.

Composition is 32-bit integer alpha blending for ARGB and opaque copy for
XRGB; client buffers are never scanned out directly. Shadows and glows are
software integer blends. There is no blur, EGL, GLES, Vulkan or dmabuf import
in this path. The kernel's separate virgl/PRIME work is documented in
[GRAPHICS.md](GRAPHICS.md) and is not used by the desktop.

If `/dev/dri/card0` is absent or fails to initialize, the compositor presents
to the **firmware framebuffer** instead of going headless: the same linear
32-bit VBE/GOP buffer the text console uses, mapped with `SYS_FB_INFO` /
`SYS_FB_MAP` and written uncached (`PCD`).  It logs `WAYLAND-FBSCANOUT` and
`WAYLAND-READY ... scanout=fb`, and the desktop is visible on a machine with no
GPU driver at all.  This is what makes `gui` work on the default `make run`
command line, which has no virtio-gpu.  The console is quiesced through
`SYS_GUI` while a GUI process owns the framebuffer, so kernel/serial log text
cannot paint over the desktop; COM1 and the dmesg ring keep recording.

A truly headless boot (no DRM *and* no usable 32-bit firmware framebuffer)
still falls back to `WAYLAND-NODRM` plus `WAYLAND-HEADLESS-COMMIT
scanout=absent`, which lets clients configure/commit with no presentation.  The
Linux-ABI `wayland` binary has no `SYS_FB_MAP` and always uses that path;
`make test-wayland` covers it.

`make test-desktop`, `make test-wayland-native` and `make test-gui-shell` each
boot without a virtio-gpu: the first two require the firmware-framebuffer
presentation, and `make test-gui-shell` is the end-to-end `gui` command gate
described below.

### Kernel text console on the DRM scanout

The kernel console normally draws into the firmware's linear framebuffer
(VBE on BIOS, GOP on UEFI).  With `-vga none -device virtio-gpu-pci` there is
no such surface: before this work the boot log and the shell prompt had
nowhere to display and the screen stayed blank until `gui` started a
compositor.  `drm::init` now closes that gap.

The mechanism is a real, if deliberately narrow, handoff rather than two
independent surfaces:

1. After `virtio-gpu` is usable, `drm::init` queries the console's
   `fb_geometry()`.  When `present == 0` (no firmware framebuffer) it calls
   `drm::text_console_attach`, which allocates one physically contiguous
   `pitch x height x 4` run from the PMM, creates a 2D XRGB8888 resource, with
   `RESOURCE_CREATE_2D` and `RESOURCE_ATTACH_BACKING`, and sets it as
   scanout 0.
2. `console::adopt_drm_text` adopts that backing page as the console's
   drawing surface.  Every glyph store lands directly in the memory the
   device DMAs from, using the same Spleen 8x16 renderer, palette and dirty-
   row grid as the framebuffer path.  `flush()` coalesces the dirty text rows
   into one pixel-row range and calls `drm::text_console_flush`, which sends
   `TRANSFER_TO_HOST_2D` + `RESOURCE_FLUSH` for exactly those rows.  The
   boot log ring is replayed through the same renderer, so the screen already
   shows the log at the moment the handoff happens.
3. `gui` starts the compositor, whose `MODE_SETCRTC` on its own dumb buffer
   becomes the active scanout.  The kernel marks the text surface off-screen
   in `commit_buffer`; console transfers stop (`text_console_flush` becomes a
   no-op) and the two paths never fight over the device.
4. When the desktop exits, `start_gui` kills the compositor first (so its
   `DESTROY_DUMB` cannot race the re-take) and then calls
   `console::resume_drm_text`, which re-issues `SET_SCANOUT` for the kernel's
   text resource and repaints the retained text grid.  The shell prompt
   returns to the same physical display.
5. `gui` does **not** wipe the text console before the desktop paints.  The
   compositor's first commit replaces the scanout anyway, and clearing first
   would blank the screen before the first frame (and leave it blank if the
   desktop never maps).  The retained grid is also what `resume_drm_text`
   repaints, so the pre-`gui` shell history survives the session.

The console sink is bounded and non-blocking by construction: it uses
`IrqSpinLock::try_lock` on `DRM_LOCK`, so a print that lands while another
context holds the DRM lock leaves its row range pending and retries on the
next flush instead of spinning behind a virtio control-queue wait.  It does
not replace a general kernel framebuffer console, does not support
scrolling beyond 96x256 text cells at the same speed as the shadowed VBE
path, and does not exist on a boot that has a firmware framebuffer.

`SYS_FB_INFO`/`SYS_FB_MAP` still report the firmware framebuffer geometry, so
the direct-framebuffer desktop `/bin/desktop` is unchanged.  The DRM text
surface is kernel-internal; userland reaches the display through the
compositor.

Which surface the user sees:

| Boot command line | Before `gui` | During `gui` | After the desktop exits |
|---|---|---|---|
| `make run` / `make run-uefi` (`-vga none -device virtio-gpu-pci`) | Kernel text console on the virtio-gpu scanout (boot log + `ferrum:/#`) | Compositor desktop, same scanout | Kernel text console again, repainted |
| `-vga std` (or a firmware GOP framebuffer) | Firmware framebuffer console | Compositor desktop on the virtio-gpu scanout if one is present, otherwise `WAYLAND-NODRM` headless | Firmware framebuffer console |
| `-vga none` **without** virtio-gpu | COM1 serial only (no graphical console) | `WAYLAND-NODRM` headless | COM1 serial only |

The default `make run`/`make run-uefi` configuration was changed to
`-vga none -device virtio-gpu-pci` for exactly this reason: it is now a
single-display configuration in which both the console and the desktop are
visible, instead of a `-vga std` window that shows only the VGA console
while the compositor draws to a device that has no window.

`make test-console-drm` is the gate: with `-vga none` it decodes Spleen 8x16
glyph cells out of a QMP screendump to prove the boot banner
(`FerrumOS`), the shell welcome line and the `ferrum:/#` prompt are really
drawn on the 1280x800 scanout; it then runs `gui`, proves the compositor's
palette owns the scanout and the boot banner is gone, and proves Meta+Q
returns the text console with `desktop exited (0)` on screen.  A second
`-vga std` boot proves the firmware framebuffer path is unchanged.

Evidence: `kernel/src/drm.rs` (`text_console_attach/flush/resume`,
`commit_buffer`), `kernel/src/console.rs` (`init_drm_text`,
`adopt_drm_text`, `resume_drm_text`, `drm_push_pending`),
`kernel/src/shell.rs` (`start_gui`), `tests/desktop/console_drm_test.py`.

### Uptime on the desktop

Every uptime the desktop shows is the same number, from the same clock:

| Surface | Source |
|---|---|
| panel `UP` chip, Clock, About, System Monitor | `SYS_INFO.uptime_ms` |
| Settings System pane `Uptime` row | `crate::uptime()` (vDSO monotonic) |
| `/bin/uptime`, `/proc/uptime` | `SYS_INFO.uptime_ms` / `pit::uptime_ms()` |

This was not true before: `pit::uptime_ms()` counted **delivered IRQ0
interrupts**, and the 8254 keeps pulsing while the PIC already has the
previous edge pending, so any tick not serviced before the next period was
lost for good.  Under QEMU TCG the tick handler is slow enough that the
counter advanced at ~0.54x host wall while the TSC extrapolation kept
~0.92x, so the Settings row (vDSO) read tens of seconds ahead of the panel
(PIT) in the same frame.  Once that crosses an hour it reads as "hours where
minutes were expected".

`pit::uptime_ms()` now derives from the calibrated TSC, anchored to the PIT
value at the calibration sample so the switch is continuous; the tick count
is only the pre-calibration base.  The vDSO fallback in
`user/userlib.rs::clock_monotonic_ns` also no longer treats the absolute TSC
as a delta (which is time since CPU reset, not since boot); it takes the
`SYS_CLOCK_GETTIME` trap, which re-anchors the page.

`make test-uptime` decodes the panel chip and the Settings row from one
screendump, twice, and asserts they are the canonical `human_uptime`
rendering of the same second, lie between `/bin/uptime` sampled before and
after the desktop, advance together, and are not a multiple of the true
uptime.  `human_uptime` itself was always correct: it is `ms / 1000` and
then `Ns`, `Mm SSs` or `Hh MMm`.

### Input

`user/wayland/input.rs` opens `/dev/input/event0..N`, reads
`EVIOCGBIT`/`EVIOCGABS`, and classifies the first keyboard, the preferred
absolute pointer or tablet, and a touch node only when real
`ABS_MT_POSITION_X/Y` and `ABS_MT_SLOT` capabilities exist. It forwards raw
evdev key codes and a shift/control/alt/super modifier mask; there is no
libinput, udev, device grab, hotplug daemon or libxkbcommon. The compositor
sends an `XKB_V1` keymap when `/disk/share/xkb/us.xkb` is present (the GTK
gate stages a 64,756-byte keymap there) and falls back to `/dev/null`
NO_KEYMAP otherwise. The native shell ignores the keymap and uses raw evdev
codes.

`wl_keyboard.key` carries the **evdev keycode**, exactly the value the kernel
reports in `struct input_event.code`, not the X11/XKB keycode (which is
evdev + 8). The compositor forwards `InputEvent.code` unchanged from
`keyboard_event`; `user/browser/wayland.rs:translate_key` and the shell's
`term_key_bytes` both match raw numbers (`q`=16, `a`=30, `z`=44, `m`=50).
The browser's table is explicit per key because evdev's z-row is not
contiguous: z/x/c/v/b/n/m are 44/45/46/47/48/49/50. The regression gate types
all 26 letters and requires the browser's `key evdev=N code=ch` log to decode
each to itself, plus the compositor's `WAYLAND-INPUT key ... code=30` record
for `a`; +8 translation is not applied on either side.

Kernel input sources are PS/2 keyboard and mouse, the polled virtio-tablet
driver, and USB HID keyboard/pointer/tablet. The kernel evdev layer gives each
device a 64-event ring, independent per-open cursors and
`EVIOCGVERSION/EVIOCGID/EVIOCGNAME/EVIOCGBIT/EVIOCGABS`; there is no
`EVIOCGRAB`, `SYN_DROPPED` recovery or udev/netlink hotplug. The virtio tablet
reports absolute coordinates in `0..32767` and is polled from the PIT at
1 kHz.

QEMU's `virtio-tablet-pci` is a single absolute pointer, not a multi-touch
device. The compositor therefore advertises no touch capability and the gate
asserts that no fake touch events appear. Real multi-touch hardware is not
verified in this tree.

Evidence: `user/wayland/compositor.rs` (globals, policy, damage, data
device, popups, subsurfaces), `user/wayland/drm.rs`, `user/wayland/input.rs`,
`kernel/src/drm.rs`, `kernel/src/evdev.rs`, `kernel/src/virtio_input.rs`,
`tests/wayland/wayland_test.py`, `tests/wayland/native_test.py`,
`tests/linux/evdev_test.py`, `tests/drm/drm_test.py`.

## Bounds

| Area | Bound |
|---|---|
| compositor clients / objects per client | 8 / 512 |
| shm pool / buffer dimension | 16 MiB / 4096 x 4096 |
| protocol message / SCM_RIGHTS per receive | 65,532 bytes / 16 |
| region rectangles / data MIME types / MIME name | 64 / 16 / 255 bytes |
| subsurface depth / touch slots | 16 / 10 |
| toolkit objects / globals / pending fds / RX buffer | 256 / 16 / 8 / 256 KiB |
| windows / layers / event queue | 6 / 6 / 256 |
| clipboard payload / sources / offered MIMEs / timeout | 2048 bytes / 8 / 8 / 15 s |
| Notes text / workspaces | 1024 characters / 5 |
| terminal columns / rows / scrollback | 200 / 64 / 200 |

Evidence: `user/wayland/compositor.rs`, `user/wayland/wire.rs`,
`user/desktop/toolkit.rs`, `user/desktop/shell.rs`,
`user/desktop/term.rs`.

## Build, launch and tests

The Wayland tests build their own binaries and inject them into a disposable
FFS2 image; the default image does not contain `wayland`, `wayland-native` or
`ferrum-desktop`.

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
make test-gui-shell        # shipped image + typed `gui` + QMP desktop pixels
make test-desktop          # native shell + native compositor, BIOS q35
make test-wayland-native   # native compositor + native/libwayland clients
make test-wayland-tiling   # opt-in tiling mode + three clients + browser
make test-gui              # framebuffer desktop, BIOS
```

`make test-gui-shell` is the **end-to-end command gate**: it boots the shipped
`build/ferrum-bios.img` unmodified (no FFS2 injection) with the default
`make run` machine -- q35, firmware VGA, **no virtio-gpu** -- types `gui` at
the text console, and requires `gui: starting` / `gui: compositor pid` /
`gui: socket bound` / `desktop: pid`, a bound `/run/wayland-0`, a real
`scanout=fb` (or `scanout=drm`), `DESKTOP-READY`, a mapped xdg_toplevel, and a
QMP screendump containing the Ferrum Nocturne bar, workspace pills and dock.  A
second boot does the same with `gui --tiling` and additionally requires the
master/stack layout (`WAYLAND-TILING layout`, a tile-sized configure, and
tiled content in the frame).  `make test-desktop` proves the pieces when a
harness spawns them from `/disk/bin`; this gate proves the command a user
types.  `gui` blocks until the desktop exits, so the gate waits for the
desktop's markers and never waits for a shell prompt after the command.

Manual launch: the shipped image already contains `/bin/wayland-native` and
`/bin/ferrum-desktop`; `gui` starts both.  For explicit control use
`spawn /bin/wayland-native --socket /run/wayland-0`, then
`run /bin/ferrum-desktop --socket /run/wayland-0`.  The Wayland test suites
still build and inject their own copies into a disposable FFS2 image.

`ferrum-desktop` accepts `--socket PATH` (1..107 bytes) and `--self-test`.
The self-test connects, creates the wallpaper/panel/dock and two toplevels,
waits for a `wl_buffer.release` on each window, prints `DESKTOP-SELFTEST-OK`
and exits 0. The no-DRM boot uses this mode.

| Gate | Machine and clients | What it proves |
|---|---|---|
| `make test-gui-shell` | BIOS q35, **firmware VGA / no virtio-gpu**, shipped image, typed `gui` | `gui` starts compositor+desktop; `/run/wayland-0` bound; `scanout=fb`; `DESKTOP-READY`; mapped toplevel; QMP bar/pill/dock pixels; `gui --tiling` master/stack layout + tile-sized configure. |
| `make test-desktop` | BIOS q35, virtio-gpu + virtio-tablet, native compositor + shell | Palette and rounded ARGB chrome; bar/dock/launcher/workspaces; focus/raise; drag; close; maximize/unmaximize; PTY `echo termok`; wheel/PageUp scrollback with a painted `SCROLL n/m` indicator and input snap-live; no-DRM firmware-framebuffer presentation. |
| `make test-settings-gui` | BIOS q35, virtio-gpu + virtio-tablet, native compositor + shell | `Super+,`/launcher Settings; four panes and title; hostname Apply then store; invalid hostname/IP rejection; DHCP/static and Revert; live Ember top-bar pixel; Esc/Meta+W close; CLI store/live read-back. |
| `make test-browser-desktop` | BIOS q35, virtio-gpu + virtio-tablet, native compositor + shell + initrd `/bin/browser` | Launcher tile/Super+B spawn; mapped 960x640 `ferrum.browser` xdg_toplevel with real pixels; pointer button; wheel; F11 maximize/restore; PageDown scroll; all 26 letters as raw evdev with correct characters; close -> exit 0 -> reap. |
| `make test-wayland` | BIOS, Linux-ABI compositor + static C wire client | Registry/configure, shm import/scanout, release/frame, two clients, data-device selection/DnD, subsurfaces, popups, viewporter/fractional scale, touch honesty, 23 error probes, headless fallback. |
| `make test-wayland-native` | BIOS, native compositor + native Rust client + real libwayland client | Native ABI compositor serves both client kinds, plus data-device, subsurface, popup, input-region, viewporter and touch probes. |
| `make test-wayland-tiling` | BIOS q35, virtio-gpu + virtio-tablet, native compositor `--tiling`, three Linux-ABI `wl_shm` clients + initrd browser | Master/stack rectangles, 8 px gaps, 2 px focus/idle borders, focus/raise, layout move and master resize, two workspaces, floating toggle/move/resize, F11/F10 maximize/fullscreen restore and browser tile/maximize/restore/close. QMP pixels at every stage. |
| `make test-libwayland` | BIOS, host `libwayland-client.so.0` | A 640x480 `wl_shm` surface maps and paints; QMP pixels. |
| `make test-wayland-clipboard` | BIOS, native compositor + desktop + C client | Selection set/read/handoff/cancel/NULL; Notes Ctrl+A/C/V; exact buffer; QMP Notes pixel. |
| `make test-gtk` | BIOS and UEFI, host GTK3/GTK4 ELFs | 480x240 windows, XKB_V1 keymap, `wl_data_device_manager` v3, `wl_shm_pool.resize`; no fixture compositor. Host baseline may be skipped. |
| `make test-gui` / `test-gui-uefi` | BIOS / UEFI, framebuffer desktop | Desktop colours, live clock, terminal/`run /bin/hello`, files preview, focus/minimize/maximize/restore/close, workspaces, menus, drag/resize. PS/2 relative pointer. |
| `make test-drm`, `make test-evdev` | BIOS, virtio-gpu/tablet | DRM dumb-buffer scanout and evdev nodes/ioctls the compositor depends on. |

The gate ends `DESKTOP: PASS` after palette/chrome, workspace hide/restore,
launcher/About/cheatsheet/System Monitor, focus/raise, taskbar remap, drag,
close, maximize and the no-DRM self-test. The desktop gate is BIOS-only: q35,
`virtio-gpu-pci`, `virtio-tablet-pci`, `-smp 1`, QMP `input-send-event` for
absolute pointer and keyboard, and QMP `screendump` P6 images checked against
exact palette colours. It does not accept log-only evidence for visible state.
The framebuffer desktop gate uses QEMU HMP relative
`mouse_move`/`mouse_button`, screenshots and serial geometry markers, and is
documented as opt-in and timing-sensitive under TCG; this workspace has no
`/dev/kvm`. All Wayland desktop and compositor gates are BIOS-only. The
framebuffer desktop is the only desktop with a UEFI gate; the GTK test runs on
BIOS and UEFI but is a toolkit-window proof, not a desktop session.

## X11 via Xwayland (M1)

The compositor hosts a real X11 server, not an X11 protocol reimplementation:
Ubuntu 24.04's Xwayland 24.1.6 (`compat/x11/`) runs as a Linux-ABI process,
connects to `/run/wayland-0`, binds `wl_compositor`, `wl_shm`, `wl_seat`,
`wl_output`, `xdg_wm_base` and `xwayland_shell_v1`, and serves X11 clients on
`/tmp/.X11-unix/X0` (`DISPLAY=:0`).  It is started with `-rootless -shm`, so
the X server uses `wl_shm` for its window buffers and software rendering; no
EGL, GBM, GLX, DRM master or dmabuf path is involved.

Rootless Xwayland deliberately does not create xdg_toplevels: the compositor's
X window manager owns that.  The M1 session runs a minimal X11-side WM
(`tests/x11/x11_wm.c`) that calls `XCompositeRedirectSubwindows` and answers
`MapRequest`/`ConfigureRequest`/`CirculateRequest`.  The compositor implements
the `xwayland_shell_v1` role and uses it to cascade, focus, raise and key
Xwayland surfaces; it does not mirror X11 titles/properties/icons into an
xdg_toplevel (no XWM property bridge).  A deterministic `libX11` probe paints
red/green/blue/white quadrants and changes the top-left quadrant to yellow on
a key press; `xeyes` is the third-party client.  `make test-x11` boots BIOS
with q35 + virtio-gpu + virtio-tablet and proves the quadrants, key delivery
through QMP -> evdev -> `wl_seat` -> Xwayland -> X11, the xeyes pixels, and
click-to-raise from QMP scanout.  `make x11-artifacts` is the explicit,
SHA-256-pinned network acquisition step; the staged closure is gitignored.
The AF_UNIX listener `accept_waiters`/`EPOLLET` refill fix is load-bearing for
Xwayland's second client (xeyes after the probe) and is regressed by
`make test-waitq` on BIOS+UEFI and `make test-linux-ipc-et`.

The `test-x11-apps` lane (BIOS, packaged Ubuntu clients) extends the M1
evidence: EWMH root properties and `_NET_ACTIVE_WINDOW`, a
`ConfigureRequest` resize observed by `xwininfo`, XI2 raw key/motion events,
MIT-SHM attach/put/detach/remove, PRIMARY+CLIPBOARD selection transfer,
XTEST injection, an override-redirect popup, and three simultaneous packaged
client processes (`xev` x3) with QMP pixels.  The required set is deliberately
fontless: `xterm`, `xclock`, `xeyes`, `xcalc`, `xlogo` and `xgc` are staged,
but their Xt/openIm or fontset startup can stall before the first MapWindow
in this rootless TCG session; `make test-x11` separately proves the in-tree
libX11 probe and `xeyes`.  The lane fixes two real startup bugs: Xwayland's
second keymap compile now consumes a self-contained expanded `us.xkb` (the
previous `include "complete"` keymap produced an unloadable XKM and a slow
default fallback), and the client supervisor can redirect a chatty client's
stdio to `/dev/null` so it cannot fill the guest serial and stall the X
server.  Rootless Xwayland gives a Wayland surface only to a manually
redirected root child, so the XWM polls managed client child trees and
re-parents override-redirect children to the root; the popup then maps as a
compositor-placed 140x90 surface (not parent-anchored).

The full BIOS gate is **not green yet**: after the three clients map, the
X11-side WM aborts with libxcb's
`poll_for_event: Assertion '!xcb_xlib_threads_sequence_lost' failed`, so it
can no longer answer the pending `ConfigureRequest` or service the popup.
`XInitThreads()` and a kernel lost-READY requeue experiment were tried
without clearing the assertion.  The steps before it pass on BIOS
(`xdpyinfo`, XKB, MIT-SHM, PRIMARY+CLIPBOARD, three QMP-pixel client
windows, XI2 raw key/motion and XTEST); the resize/popup/close gate remains
blocked on the WM abort.  This is not Xorg/Xvfb/Xephyr, not an X11 desktop,
and not GLX/EGL/GBM/DRI3 in the `-shm` lane, XKB extension parity,
multi-screen, XIM/compose, selection transfer between X and Wayland clients,
UEFI X11, or physical-hardware validation.  The X11 socket is a local AF_UNIX
socket with no additional peer-credential policy beyond the kernel's existing
AF_UNIX/`SO_PEERCRED` support.

## GNOME Shell 46 nested (bounded M1)

`make test-gnome` stages the host Ubuntu 24.04 GNOME Shell 46.0, Mutter 46.2,
GJS 1.80.2, GTK3, GSettings schemas, GI typelibs, icons, fonts, XKB,
Xwayland 24.1.6 and Mesa (`virtio_gpu_dri.so` for virgl plus the softpipe
fallback) into a 1 GiB FFS2 image and boots it with BIOS + q35 +
`virtio-gpu-gl-pci` + `egl-headless` when the host virgl probe succeeds.
The sequence is the native session bus and `wayland-native` compositor,
Xwayland on `:9` rootless, `x11-wm`, `eglprobe`, then
`gnome-shell --nested --wayland --no-x11 --wayland-display=wayland-gnome`
through `gnome-launch` (Linux ABI).  The gate requires the xwayland_shell
surface and `WAYLAND-MAP`, the `org.gnome.Shell` bus name, the structured
`GNOME Shell started` log, and QMP pixels for the top bar, Activities text and
wallpaper/overview inside the mapped window.

GPU status: the launcher selects Mesa's virgl driver only when
`/dev/dri/renderD128`, `/disk/lib/dri/virtio_gpu_dri.so` and a real
`VIRTGPU_GETPARAM(3D_FEATURES)` answer exist.  The UAPI's `value` field is a
user pointer, not the result word; passing it as zero made every GPU boot
report `no-3d-features`.  `gnome-shell --headless --virtual-monitor` starts
with Mutter/Cogl logging `GL_RENDERER: virgl (LLVMPIPE ...)`, and
`python3 tests/desktop/gnome_test.py --mode headless --gpu require` is the
reproducible renderer gate.

The **nested X11** path is now GPU-backed too:
`python3 tests/desktop/gnome_test.py --mode nested --gpu require` passes
with `EGLPROBE-PIXEL rgba=255,0,0,255 glerr=0x0 OK`, Mutter/Cogl
`GL_RENDERER: virgl`, and QMP pixels for the 800x600 GNOME stage at
(100,116) (`bar=8783`, `label=319`, `wallpaper=25896`).  Getting there needed
three kernel fixes: one virgl context per DRM open description instead of a
global id 1, allocation-level host-resource ownership so a PRIME import
survives the exporter closing, and a larger `EXECBUFFER` BO-handle bound
(Mutter's effect batch referenced 104 handles; the old 64 cap returned
`EINVAL` and left Xwayland compositing black).  Xwayland is no longer forced
onto softpipe: its glamor/DRI3 buffers are real virgl resources shared with
Mutter, and the native CPU compositor calls `FERRUM_DMABUF_SYNC` before each
frame so `TRANSFER_FROM_HOST_3D` publishes the host render into the imported
guest pages.  This is **GPU render plus CPU readback/composite**, not dmabuf
scanout, explicit fencing or a hardware-GPU claim.  With no render node the
same gates keep the documented 2D + softpipe fallback.

Evidence: `tests/desktop/evidence-gnome-2026-11-28/mapped/` records a KVM run
whose 1280x800 QMP scanout maps the 800x600 GNOME stage at (100,116)
(`bar=8711`, `label=363`, `wallpaper=25895` pixels); `fullscreen.png` and
`gnome-window.png` are the frame and its crop.  A GNOME notification, clock,
app-grid button, overview thumbnails and the blue default background are
visible.  This is a real Shell/Mutter/GJS session, not a reimplementation.

Runtime/data workarounds are documented in `gnome_stage.py`:

- the kernel keeps a SysV `IPC_RMID` segment attachable while an attachment
  remains (Linux parity), because Mesa swrast/Xwayland present through
  `XShmAttach` after the segment is marked;
- `libgweather-4/Locations.bin` and iso-codes are staged as data (the date
  menu asserts without them);
- Mesa `virtio_gpu_dri.so`/virgl is selected when a render node exists;
  the softpipe fallback uses `/disk/lib/dri` (the staged libLLVM is only a
  symbol stub);
- system-bus consumers use the test session broker (there is no system bus);
- `--no-x11` disables Mutter's unused inner Xwayland.

The earlier nondeterminism was two independent problems, both fixed in the
package lane.  The kernel `timerfd` re-arm/disarm ABI now matches Linux, so
Clutter's frame clock keeps its own timerfd and the
`clutter_frame_clock_dispatch: code should not be reached` warning loop is
gone; `tests/desktop/timerfd_probe.c` asserts the ABI before the session.
The nested-X11 `meta_stage_x11_redraw_view` `PENDING_PRESENTED` setter is
patched to IDLE at `0x108699` (the `0x1a6467`/`0x1a657c` sites are native-KMS
code), and `gnome_pkg.py` stages
`/usr/share/backgrounds/gnome/adwaita-{l,d}.jpg` from the Ubuntu fallback
image.

A separate runtime gap remained: GNOME Shell's `Background._loadFile()`
awaits `Gio.File.query_info('standard::content-type')` and treats an error as
"no picture", leaving the schema primary colour (`#023c88`).  On FerrumOS
that query returns `G_IO_ERROR_INVALID_ARGUMENT` even though open/read and
GdkPixbuf decode of the same path succeed.  `gnome_stage.py` now patches the
JS bytes stored in `libshell-14.so` so the error path calls
`_loadImage(file)` instead of `_setLoaded()`.  The replacement is
same-length and in place; the gresource is not recompiled (an earlier
recompile moved a resource boundary and made `ibusCandidatePopup.js` missing
at runtime, aborting the shell).  The packaged session now starts with no
`JS ERROR` and paints the desktop wallpaper; see the gate result below.

Non-claims: no `gnome-session`/GDM login, system bus, gsd/logind settings
daemons, colord, polkit, ibus, NetworkManager, inner Xwayland, portal,
accessibility bus, physical GPU, DRM scanout, Firefox/Zen or
physical-hardware validation.  The headless virtual-monitor and nested X11
paths both select guest Mesa virgl and the nested gate proves non-black QMP
pixels; presentation remains a CPU readback/composite, not dmabuf scanout.
Plasma 5.27 is the packaged nested session documented in the table above
(`make test-dm-plasma`); Xfce and other GTK/Qt session desktops remain
absent.  Sway
and Hyprland exist only as the bounded nested Linux-ABI sessions documented
below and in their gates.

## Hyprland 0.42 nested (bounded M1)

`make test-de-hyprland` builds the pinned Hyprland 0.42.0 / Aquamarine 0.2.0
closure (`tests/desktop/hyprland/build.sh`) and runs the real `.fpkg`
packages through the guest `pkg` manager.  The FerrumOS patches make
linux-dmabuf optional, add a wl_shm output allocator, defer the first attach
until the parent's xdg configure, drive the nested frame queue from
Aquamarine's timerfd, fall back to a surfaceless EGL platform, and read the
output FBO back into the wl_shm buffer.  Hyprland is built with
`-Dxwayland=disabled -Dsystemd=disabled`.

The session is materially more than a nested compositor demo.  The package
ships one real client per class:

* `/disk/bin/de-term` is an in-tree Wayland **terminal emulator**: an
  `xdg_toplevel` with a `wl_shm` XRGB8888 cell grid rendered from the shipped
  Spleen 8x16 console font, a kernel PTY (`posix_openpt`), and a US keyboard
  translator.  Two instances are started by `hypr-session` and are tiled by
  `layout = master`.  It is deliberately not foot/weston-terminal: both of
  those need the host fontconfig/XCursor/XKB stacks, and on the shipped image
  they never reached a mapped surface (weston-terminal exits in its cursor
  theme load; foot blocks in `fcft_init` before `wl_display_connect`).  foot
  and weston-terminal remain packaged; the gate asserts the terminal class it
  actually gets.
* `/disk/bin/de-layer-bar` is a real `zwlr_layer_shell_v1` top bar (Hyprland
  advertises v5): a top-anchored, full-width surface with an exclusive zone,
  a two-band palette and a clock strip.  It is a documented substitute for
  waybar, whose GTKmm/ICU/PipeWire closure is ~51 MiB.
* `/disk/bin/de-session-client` is the GTK3 proof client (pixels, pointer and
  keyboard).

`/disk/bin/hyprprobe` (native ABI) speaks Hyprland's own IPC protocol and
answers `clients`, `activeworkspace`, `activewindow` and `layers`; the gate
uses it to prove the session is scriptable, that a terminal appears in
Hyprland's client list, that the layer surface is in its layer list, and that
the workspace and master/stack bindings act on real windows (tiled window
addresses at 2,34 436x564 and 442,34 356x564).  Hyprland's IPC socket path is
`$XDG_RUNTIME_DIR/hypr/<signature>/.socket.sock`; a nested per-login
directory overflows `sun_path`, so the nested compositor gets `/run/hypr`
while clients keep the freedesktop `/run/user/<uid>`.

When the host passes the virgl probe, the gate boots `virtio-gpu-gl-pci` +
`egl-headless`, `ferrum-session` opens `/dev/dri/renderD128` and selects Mesa's
`virtio_gpu`/virgl driver, and Hyprland's own log records
`Renderer: virgl (LLVMPIPE ...)`.  Aquamarine still allocates `wl_shm` output
buffers because the native parent has no dmabuf import, so the GPU render is
read back into that buffer with `glReadPixels`; the gate requires that
`renderer=virgl` marker and QMP pixels.  The layer is explicitly
**GPU render + CPU readback presentation**, not dmabuf/DRM scanout.  With no
render node the session prints `SESSION-GPU mode=softpipe reason=...` and the
same gate requires the softpipe fallback instead.

There are two launch gates.  `make test-de-hyprland` verifies the package and
compositor from the serial root shell.  `make test-dm-hyprland` is the
installable-session login gate: it installs `ferrum-session`, the
`ferrum-de-runtime-*` closure, `ferrum-gtk-session`,
`ferrum-hyprland-runtime-*` and `ferrum-hyprland` into a fresh FFS2 image
with the guest `pkg` manager, validates the post-install FFS2 generation,
reboots, and lets the graphical display manager list and select the
packaged `hyprland.desktop`.  The user types the account/password into the
greeter, PAM authenticates, dm creates the kernel/logind session with
`XDG_SESSION_TYPE=wayland`, `XDG_SESSION_DESKTOP=hyprland`,
`XDG_CURRENT_DESKTOP=Hyprland` and a per-login `XDG_RUNTIME_DIR`, and the
session runs as uid 1000.  The gate requires QMP pixels for Hyprland's
`0xff203040` background and the GTK client's green/blue quadrants,
pointer/keyboard delivery, the client's `q` exit, `SESSION-DONE`,
`DM-SESSION-END ... code=0`, a fresh mapped and painted greeter after
logout, `loginctl` count 0, and that returned greeter's Power off button
reaching logind `PowerOff` (QEMU exits).  The nested output is `WAYLAND-1`;
the parent window is `aquamarine - WAYLAND-1`.  The gate client processes
the `c` update synchronously (`gdk_window_process_updates`) so the pixel
assertion is not racing GTK's frame clock; this is not a general GTK
frame-clock guarantee.

Session teardown asks the shared parent compositor for the display-manager
logout hook (SIGUSR1), which disconnects every session client, clears the
output and repaints before the replacement greeter maps.  This matters
because native `SYS_KILL` still targets one Linux task: a Linux-ABI
Hyprland thread can outlive the session leader, and its nested `wl_surface`
must not remain above the greeter.  DM's blocking control read also retries
`EINTR`; otherwise a delivered `SIGCHLD` from the old session could be
mistaken for the replacement greeter closing its socket and restart it.
The gate asserts the returned greeter's card/field/button pixels and then
uses that greeter's Power off control, not a serial-side logind call.

The nested path has one observed presentation limit: the native parent
composites only damaged regions, and Hyprland's output FBO readback can keep
a pre-layer-surface frame even while the bar commits new buffers (one run
showed 67 `DE-BAR-DRAW` frames and zero bar pixels in the readback; three
other runs had the palette in 131-622 frames).  The layer shell itself is
correct, and a pointer nudge plus a workspace toggle forces the full-output
repaint the gate then judges.  This is a frame-damage/readback artefact of
the nested `wl_shm` path, not a claim of correct damage tracking.

One protocol detail matters for raw (non-toolkit) clients: Hyprland 0.42
records the surfaces it can enter onto a monitor through
`CWLSurfaceResource::enter()`, which returns early with
`[ERR] [WLCompositor] Cannot enter surface ... client hasn't bound the
output` when the client has not bound that monitor's `wl_output`.  A client
in that state is never sent `xdg_surface.configure` (toplevel) or an
arrange (layer surface), so it can create windows that never map.  GTK
clients bind outputs themselves, which is why the packaged session shell
always mapped while the in-tree `de-term`/`de-layer-bar` intermittently did
not; both now bind `wl_output` explicitly.  This is the same requirement
the native compositor documents for its own clients.

Non-claims: this is a nested `wl_shm` presentation session; the GPU path is
Mesa virgl on the virtio-gpu render node with an explicit CPU FBO readback,
not dmabuf import/presentation or DRM scanout.  The bar is a real
layer-shell client but it is a 32 px bar, not a panel ecosystem; the terminal
is a bounded ASCII/UTF-8 cell grid with no escape sequences, scrollback,
selection or IME.  There is no Xwayland, portal, D-Bus session service
policy, IME/accessibility, multi-output or physical-hardware validation.  Mesa's `libgallium` is 42 MiB and the v1
package format caps one entry at 8 MiB and a payload at 32 MiB, so the Mesa
runtime (virgl + softpipe fallback) is staged into the test image (as in the
EGL gate) rather than installed from a `.fpkg`; the Hyprland packages
themselves are real repository packages.  This is not Hyprland/Sway/GNOME/KDE
parity.

## Sway 1.9 nested (bounded M1)

`make test-de` installs the real `ferrum-sway` package from the local
`.fpkg` repository with the guest `pkg` manager and starts it through the
freedesktop session parser.  The package carries the Ubuntu Sway 1.9 /
wlroots 0.17 Linux-ABI binary, `swaybg` 1.2.0, the `Sway_Wallpaper_Blue`
background with both copyright files, a static Linux-ABI `sway-session`
helper, `etc/sway/config` and `usr/share/wayland-sessions/sway.desktop`.
Sway uses wlroots' nested backend with the pixman software renderer, so —
unlike the Hyprland lane — the whole runtime closure is installed from
`.fpkg` packages; no host-staged Mesa or compositor payload is needed.

`make test-dm-sway` is the installable-session login gate.  It installs
`ferrum-session`, `ferrum-de-runtime-1`, `ferrum-de-runtime-2`,
`ferrum-gtk-session` and `ferrum-sway` into a fresh FFS2 image with the
guest `pkg` manager, checks the post-install FFS2 generation with the host
fsck, reboots, and lets the graphical display manager scan and list the
installed `sway.desktop`.  The gate types the account/password into the
greeter, selects `sway` with the real chooser, and requires PAM ->
kernel/logind session -> `/bin/ferrum-session` -> `/bin/session` ->
`SESSION-COMPOSITOR-READY` -> Sway -> GTK3.  `sway-session` starts
`swaybg` before exec'ing the GTK session client; Sway's own `exec` would
go through FerrumOS's native `/bin/sh`, which cannot exec a Linux-ABI
binary, so the helper is the real spawn path.  The shipped config enables
an 8 px outer gap, which keeps the layer-shell wallpaper visible around a
single tiled window.

The QMP assertions cover the swaybg wallpaper in the gap, the GTK client's
green/blue quadrants and white band, pointer/keyboard delivery, and the
`c`-toggle red/yellow frame.  The gate then checks `loginctl` count 1,
logs out with the client's `q` binding, requires `SESSION-DONE id=sway
status=0` and `DM-SESSION-END ... code=0`, a freshly mapped/painted
greeter and `loginctl` count 0, and finally clicks that greeter's Power
off control through logind `PowerOff` to a QEMU exit.

Non-claims: this is a nested wl_shm conversation, not a DRM/GBM/EGL or
physical-hardware Sway session.  The package has no swaybar, swaylock,
swayidle, notification daemon, portal, D-Bus session services, IME,
accessibility, multi-output or Xwayland (`xwayland disable` is set); the
GTK session client is a test shell, not a full desktop environment.  It is
not Sway/i3/GNOME/KDE parity.

Evidence: `make test-de` and `make test-dm-sway`.  The installable gate was
rerun on the merged tree on 2026-12-02 as
`QEMU_SLOTS=1 TEST_TMPDIR=/tmp/opencode/dm-sway make test-dm-sway`
(BIOS/QMP, exit 0) from merge commit `99b4ece6` (main `f6cda25e` plus
the lane's closure/uid proof commit `0be3f605`), with the `.fpkg`
repository rebuilt from that tree.  Committed evidence is under
`tests/desktop/evidence-dm-sway-2026-12-02/` (`RUN.txt`, gate log, serial
log, `dm-sway-evidence.json` and four QMP captures); the same run also
left `build/dm-sway-test.log`, `build/dm-sway-serial.log` and
`build/dm-sway-evidence.json`.  The guest transaction installed exactly
five packages - `pkg list` is asserted to be the set
(`ferrum-session`, `ferrum-de-runtime-1`, `ferrum-de-runtime-2`,
`ferrum-gtk-session`, `ferrum-sway`), not merely to contain them - and
`linux-dyn /disk/bin/sway --version` / `swaybg --version` returned
`sway version 1.9` / `swaybg version 1.2.0`.  The host FFS2 check passed
on the post-install generation before the reboot.

The merged PAM-session path was exercised end to end: pam_systemd in the
persistent auth worker logged `DM-LOGIND-SESSION id=1 uid=1000 pid=7`,
followed by `DM-AUTH-OK user=ferrum uid=1000 gid=1000 env=27`,
`DM-SESSION-START user=ferrum uid=1000 session=sway`,
`DM-SESSION-ENV id=sway session_id=1 type=wayland desktop=Sway
runtime=/tmp/ferrum-dm-session ...`, `SESSION-START id=sway ...
abi=linux`, `SESSION-COMPOSITOR-READY .../run-6/wayland-1`, a
`wlroots - WL-1` toplevel title, `DE-SESSION-INIT-OK backend=wayland`,
the client's own `DE-SESSION-ENV ... uid=1000 gid=1000`,
`DE-SESSION-MAP-OK 800x500`, `DE-SESSION-KEY keyval=99` (`c`),
`LOGINCTL-SESSIONS count=1`, `DE-SESSION-KEY keyval=113` (`q`),
`SESSION-DONE id=sway status=0`, `DM-SESSION-END ... code=0`,
`DM-AUTH-RELEASE pid=7 code=0`, a second painted `GREETER-READY`,
`LOGINCTL-SESSIONS count=0`, `GREETER-POWER action=poweroff`,
`DM-POWER-CAN action=PowerOff result=yes`, `LOGIND-POWER
action=poweroff uid=0` and a QEMU exit.  QMP at 1280x800 checks the
swaybg wallpaper at (52,84) rgb(119,213,234) in the outer gap, the GTK
state-0 green/blue at (72,168)/(688,168) and a 64-sample white band,
then the toggled red (80,168)/yellow (688,168).  Captures:
`dm-sway-greeter-first.png` (sha256 `8d7eac13...`),
`dm-sway-session.png` (`7f9552ad...`), `dm-sway-toggled.png`
(`f6077a64...`) and `dm-sway-greeter-return.png` (`666c4afa...`).
Central package SHA-256 values: `ferrum-sway` 1,971,581 bytes /
`a0d6feb6a38fd52f55e0b3851cbc2a151399a5eddf860b78b01c70e1ad859cca`;
`ferrum-de-runtime-1` 20,973,934 /
`e8fb9909d7ac8b79d3a3777a9f02b13922c615f55c4515429b23cb804a7605f7`;
`ferrum-de-runtime-2` 16,482,185 /
`2b88337dd4ed886a47f28c594ddc95d548e68117277293952c997638f28473bd`;
`ferrum-session` 1,313,485 /
`786044bb4234ec3cbc08068a18c73662b97b4b6a120c450fc3f81113132c8269`;
`ferrum-gtk-session` 27,819 /
`643755100c30edf2db129f27d0c109f702a097cb8d8f9314fa98b2d2717cc527`.
The post-run 512 MiB disk image SHA-256 is
`03f7bffb377ddf8929a9d1c7165188caaf150cfef72be59ba60234709619ab06`.
`make verify` passed 21/21 checks on each hybrid image.  A focused
closure-staging regression against a repository that also contains the
235 MiB `ferrum-gnome` package copied exactly the five Sway packages
(40,764,748 bytes) and no GNOME package; the real six-package Hyprland
closure is 57,550,407 bytes, both far below the 381,181,952 free FFS2
bytes at staging time.  The pre-merge sibling gates `make test-dm-sddm`
and `make test-dm-x11` passed on `a1c34fc6` and were not rerun on this
merge.  The first `swaybg` attempt exposed a missing runtime file:
gdk-pixbuf asks GIO for the content type, so the runtime closure now
includes shared-mime-info's `share/mime/mime.cache`; without it a valid
PNG was rejected with `Couldn't recognize the image file format`.

## Installable GNOME Shell 46 package (M1)

The nested GNOME session above is also packaged as a real `.fpkg`, not only
staged by `gnome_stage.py`.  The package is `ferrum-gnome-46.2` (`.fpkg` v2,
2665 files, 243,998,995 bytes, 243,818,166 bytes installed, SHA-256
`54a67592533ba70823ac6dacab6110920a1d0f17c5029140204ba1f345b4b389`).  It
depends on `ferrum-session`, `ferrum-de-runtime-1` and
`ferrum-de-runtime-2`.

### Package format

`tools/mkpkg.py --format 2` writes `FERRPKG2`: the same little-endian entry
record as v1 (`path`, `u32 mode`, `u64 size`, CRC-32C, payload) with larger
bounds.  v2 allows 4096 entries, 1024 directories, 512 MiB payload and
package files, 128 MiB per entry and 255-byte path components; v1 stays at
128 entries, 32 MiB total, 40 MiB package, 8 MiB entry and 63-byte
components.  The guest `pkg` parser accepts both magics and enforces the
matching bounds.  A v2 manifest carries a `format 2` line.  There is no
compression and no signature in either format.  The v2 path was first
exercised in-guest with a 1 MiB, two-file package containing a 65-byte path
component: `pkg install`/`pkg verify` both returned OK; the full desktop
package exercises the same parser at 2665 entries.

### Builder and contents

`tests/desktop/gnome_pkg.py` consumes the same
`gnome_stage.stage_tree()` closure as `make test-gnome` and installs the
exact working layout under `/disk`: `bin/gnome-shell`, `bin/gjs`,
`bin/gdbus`, `bin/Xwayland`, `bin/xkbcomp`, `bin/sh` (dash), `bin/bash`,
`bin/sleep`, `bin/gnome-launch`, `bin/gnome-x11wm` (the minimal X11 redirect
WM) and `bin/gnome-eglprobe`, the flat library closure including Mesa
softpipe, the GNOME Shell gresources/modes, GIO modules, gdk-pixbuf loaders,
GTK immodules, GI typelibs (including `GjsPrivate`), GSettings schemas,
Adwaita icons, XKB data, GWeather `Locations.bin`, iso-codes, DejaVu and
Cantarell fonts, a C.UTF-8 locale, the Xwayland keymap and the
`gnome.desktop` descriptor.

Two reductions keep the package honest rather than duplicated:

* the optional Hyprland closure (35 MiB), `/usr/bin/Xwayland` (the launcher
  execs `/disk/bin/Xwayland`), the second copy of the XKB tree under
  `/usr/share/X11/xkb`, and four diagnostic probes the session never runs
  are omitted;
* files also owned by `ferrum-de-runtime-1`/`-2` are compared by SHA-256 and
  omitted only when the bytes are identical (86 files); a divergence fails
  the build.  The shared glibc in the runtime packages carries the same
  one-site `popen()`/`system()` `/bin/sh -> /tmp/sh` patch, so there is
  exactly one libc.

`usr/share/doc/ferrum-gnome/THIRD-PARTY-NOTICES.txt` and
`usr/share/doc/ferrum-gnome/licenses/<package>.copyright` carry the upstream
notices.  The in-tree helper programs are stripped; the Ubuntu libraries are
already stripped and are shipped unchanged, with one documented exception:
`usr/lib/gnome-shell/libshell-14.so` carries the same-length in-place
`Background._loadFile()` fallback described above (SHA-256
`cf74f0a2…be52`, 2,947,584 bytes, all 157 JS resources intact).
`bin/gnome-launch` writes the keyfile that disables idle activation and
screen locking; the background comes from the packaged schema default
(`file:///usr/share/backgrounds/gnome/adwaita-l.jpg`), not from
`SHELL_BACKGROUND_IMAGE`.

### Session and login path

`system/sessions/wayland-sessions/gnome.desktop` is installed at
`/disk/usr/share/wayland-sessions`, the directory both `ferrum-session` and
the display-manager greeter read.  It declares:

```ini
Exec=/disk/bin/gnome-launch --gnome-session
TryExec=/disk/bin/gnome-shell
X-Ferrum-Abi=linux
X-Ferrum-Parent-Compositor=/disk/bin/wayland-native --socket /run/wayland-0
X-Ferrum-Parent-Compositor-Abi=native
X-Ferrum-Parent-Socket=/run/wayland-0
X-Ferrum-Session-Bus=/disk/bin/dbusd --address /run/dbus/session_bus_socket --max-clients 64
X-Ferrum-Session-Bus-Socket=/run/dbus/session_bus_socket
```

`ferrum-session --session gnome --socket ...` reads the descriptor, starts
the native `dbusd` broker and waits for its AF_UNIX socket, composes the
XDG/Wayland environment and execs `/disk/bin/gnome-launch --gnome-session`.
The descriptor still names the well-known `/run/dbus/session_bus_socket`,
but `/run/dbus` is root-owned for the system bus, so the launcher relays a
user session's broker into the per-login runtime directory and renames the
socket `bus`:

```
SESSION-BUS-READY socket=/tmp/ferrum-dm-session/run-<slot>/bus
```

A helper started later from the kernel shell (the gate's `gdbus` call) has
no `DBUS_SESSION_BUS_ADDRESS`, so `gnome-launch` re-discovers the broker:
the per-login `bus` leaf first, the older `run-<slot>/session_bus_socket`
for images built by a previous launcher, then `/run/dbus/{session_bus_socket,bus}`.
It announces the selection as `GNOME-LAUNCH-SESSION-BUS path=...` so a
mis-resolved bus is visible in the serial log instead of surfacing later as
a `gdbus` connect error.
`gnome-launch` waits for the session bus, starts the outer Xwayland, starts
the X11 redirect WM and polls its log for `X11-WM-READY` (not a fixed
sleep), runs the EGL probe, then forks the real
`gnome-shell --nested --wayland --no-x11 --wayland-display=wayland-gnome`.
On shell exit it kills both helpers and returns the shell status, so the
session launcher observes a normal client exit and logout.  The updated
descriptor carries `X-Ferrum-Usr-Links`: `/disk`-backed compatibility
links under `/usr` that the display manager publishes as root before it
switches to the account uid (see the DM login gate below).

`X-Ferrum-Per-User-Runtime=true` is an opt-in descriptor key for sessions
whose clients derive their own sockets from `XDG_RUNTIME_DIR`.  Hyprland sets
it: its IPC socket is
`$XDG_RUNTIME_DIR/hypr/<65-byte instance signature>/.socket.sock` and the
historical `/tmp/ferrum-dm-session/run-<pid>` directory overflows the
AF_UNIX `sun_path` limit, so the display manager gives that session
`/run/user/<uid>` (created as root before the credential switch) and the
launcher gives the nested compositor the short `/run/hypr`.  Descriptors
without the key keep `/tmp/ferrum-dm-session`, which the Sway and GNOME
gates assert.  The greeter
enumerates the same installed descriptor from the FFS2 data partition.

### Gate and evidence

`make test-gnome-pkg` boots a fresh BIOS image containing the native base
tools and a local `.fpkg` repository, runs `pkg repo add`, installs
`ferrum-de-runtime-1`, `ferrum-de-runtime-2`, `ferrum-session` and
`ferrum-gnome` in separate real transactions, runs `pkg verify` over every
payload, checks the session parser lists the descriptor as available, starts
`ferrum-session --session gnome`, and requires the mapped GNOME toplevel in
QMP pixels (dark top bar, bright Activities text, wallpaper below).  It then
SIGTERMs the shell, requires `GNOME-SESSION-DONE`/`SESSION-DONE` and the
FerrumOS prompt, and shuts the guest down.

### Gate result (2026-12-02, TCG) — PASS

`QEMU_SLOTS=1 python3 tests/desktop/gnome_pkg_test.py --accel tcg
--evidence /tmp/opencode/gnome-final2/evidence` passed end to end on the
rebuilt 2665-file package:

* **Fresh install:** four real transactions (`ferrum-de-runtime-1`,
  `ferrum-de-runtime-2`, `ferrum-session`, `ferrum-gnome`) all exited 0 from
  a fresh BIOS image with the local `.fpkg` repository; `pkg list` reports
  `ferrum-gnome 46.2 files=2665 deps=3` and the three dependencies.
* **Post-install reboot:** the gate syncs, shuts down and restarts QEMU, then
  re-reads the package database and the installed tree from a fresh mount.
  This avoids the immediate-post-install VFS cache state that previously
  showed `SESSION-LIST count=0 dirs=4`.
* **Session descriptor:** `session list --all --verbose` lists
  `/disk/usr/share/wayland-sessions/gnome.desktop` as
  `SESSION id=gnome ... available=yes`.
* **Session and pixels:** the packaged session reaches
  `GNOME Shell started` with no `JS ERROR`, no missing GResource and no
  `Execution of main.js threw exception`.  The mapped 800x600 stage is at
  (100,116); the final QMP frame has `bar_dark=9976`, `label_bright=319`,
  `wallpaper_red=99830`, `wallpaper=103420`, `wallpaper_fraction=0.8757`,
  `wallpaper_band=33186` after 19 captures / 41.8 s, and the last
  `WAYLAND-DRAW` has `srcmid=#5b2242`.  The frame is the desktop (not the
  overview): the gate requires the red-dominant wallpaper to cover at least
  60% of the stage below the top bar, clicks the nested stage and presses
  Escape twice to leave the startup overview.
* **Verification and shutdown:** `pkg verify ferrum-gnome` returns
  `pkg: verify OK name=ferrum-gnome files=2665 bytes=243818166` (exit 0) in
  649.4 s.  SIGTERM returns `GNOME-SESSION-DONE`/`SESSION-DONE` and the
  FerrumOS prompt; `shutdown` ends QEMU; host `fsck.ffs2` and
  `hostfs --check` pass.

Evidence is in
`tests/desktop/evidence-gnome-pkg-2026-11-30/final-2026-12-02/`
(`gnome-pkg-report.json`, `gnome-pkg-serial.log`, `gnome-pkg-test.log`,
`gnome-pkg-session.png`, `gnome-pkg-window.png`, hashes).  The earlier
partial runs remain in the parent directory for provenance.  The
2026-11-28 KVM mapped reference under
`tests/desktop/evidence-gnome-2026-11-28/mapped/` is separate.

### Desktop use beyond the painted shell

The installable-session gate also drives the session the way a user does.
Nothing below is a separate desktop implementation: every step runs inside
the same packaged GNOME Shell the login lane starts.

**Control path.**  `ferrum-gnome` carries a normal GNOME Shell extension,
`ferrum-gnome-test.ferrum.invalid` (installed under
`/disk/usr/share/gnome-shell/extensions` and enabled by `gnome-launch`'s
session settings).  The extension turns on the shell's development *unsafe
mode* — the same state Looking Glass' debug flag sets, which is what makes
`org.gnome.Shell.Eval` reachable — and exports `org.ferrum.GnomeTest` on the
session bus with `State`, `Eval`, `ActivateApp`, `LaunchSettings`,
`ShowOverview`, `ShowApps`, `HideOverview` and `Workspace`.  `State` reports
the shell's own view of the session: `overview.visible`,
`appDisplay.active`, the workspace count/index, the Mutter window list with
each `get_frame_rect()`, the focused window, and the notification-tray
banner/notification state.  It is a test surface, not a desktop feature; a
session without the package simply has no such object.

**Coverage (asserted, not inferred).**

| Step | What is driven | What is required |
|---|---|---|
| App launch | `Shell.AppSystem.lookup_app('org.ferrum.GnomeApp.desktop').open_new_window()` — the desktop entry the package carries | the app's own `GNOME-APP-READY`, a real Mutter window whose `get_frame_rect()` is at least 200x150, and its four quadrant colours in QMP pixels |
| Window management | `move_frame`, `move_resize_frame`, `maximize`/`unmaximize` on that window | shell-reported frame position/size changes, `maximized` state, and repainted quadrants after the resize |
| Alt-tab | QMP Alt held across Tab | focus moves to a different window in the shell's window list |
| Second workspace | `change_workspace()` + `Workspace(1)`/`Workspace(0)` | `active_workspace` 1 then 0, the window's `workspace` is 1, and the app's quadrants are absent from the painted first workspace |
| Activities overview | QMP Super (`meta_l`) | `overview_visible` true, a pixel change over the client area, at least one live window thumbnail in the overview, then false after the second Super |
| Hot corner | absolute pointer moved into the stage origin | recorded as triggered/not-triggered; the pointer-pressure path is a *non-claim* when a synthetic absolute pointer does not satisfy the barrier |
| App grid | Super+A chord, falling back to the shell's `showApps()` | `appDisplay.active`, a pixel change, and the packaged app id in the shell's installed-app list |
| Settings | `LaunchSettings('system')` -> `/disk/bin/gnome-control-center system` | a `Settings` window in the shell's list, a large light GTK4 body and dark text pixels in QMP |
| Shell D-Bus | `org.gnome.Shell.Eval`, `org.gnome.Shell.Extensions.ListExtensions`/`ShellVersion`, `org.gnome.Shell.Screenshot.Screenshot`, `org.gnome.Shell.Introspect` | Eval replies; Extensions reports the running GNOME version and its extension map; Screenshot writes a real PNG (or the sender-allowlist refusal is recorded); Introspect's `AccessDenied` is recorded verbatim |
| Notification | `org.freedesktop.Notifications.Notify` to the shell's own FDO daemon | a returned notification id, the tray's `banner_visible`/notification count, and a top-right QMP pixel change |
| Lock/unlock | `org.gnome.ScreenSaver.Lock`, `GetActive`, `SetActive(false)` | `GetActive` true, the lock shield painted over the desktop, then false and the desktop repainted |
| Inhibit | native `/bin/loginctl inhibit --what sleep --mode block` (the fd-negotiated path `gdbus` cannot request) | `LOGINCTL-INHIBIT-READY`, the inhibitor in `ListInhibitors`, and `CanSuspend` refusing (this logind answers `na`) |

`pkg verify ferrum-gnome` still covers every installed payload (3512 files,
~283 MB) and the gate still ends in the DM logout -> painted greeter ->
`loginctl` count 0 -> greeter poweroff -> logind poweroff -> host fsck chain.

**Non-claims.**  The overview/grid/lock steps run under
`--nested --wayland --no-x11` on the native `wl_shm` compositor, so they are
not GNOME-on-DRM, GDM or gnome-session parity.  The hot corner's
pointer-pressure trigger is measured but not asserted.  The screenshot
interface's sender allowlist and `org.gnome.Shell.Introspect`'s
`AccessDenied` are reported as the real behaviour, not bypassed.  The unlock
dialog's GDM verifier service is not in the package: `Lock` proves the shield
paints and `GetActive` is true, and the gate unlocks through the shell's own
`deactivate()` path (recorded as `unlock_path=shell-deactivate`) rather than
claiming PAM-backed unlock.  The inhibitor is held for a bounded window by the
native client, not persisted by a session daemon.  There is no
accessibility/AT-SPI, IME, portal or hardware-GPU claim; presentation is still
virgl render + CPU readback/composite.  Extension-version validation and
third-party extension installation are not exercised.

## Coverage and limits

* The desktop and compositor gates use QEMU TCG with one vCPU. No
  physical-hardware, suspend/resume, multi-GPU or multi-output claim.
* One seat, one output, one pointer and one keyboard; no touch hardware.
  Presentation is `wl_shm`: the compositor imports Xwayland's `wl_drm`
  prime buffers through a CPU mmap for GPU-discovery/presentation, but there
  is no dmabuf scanout/presentation, explicit sync, hardware cursor or
  overlay plane.  EGL/GBM/virgl is used by the bounded Hyprland and headless
  GNOME paths described above; it is not a general compositor GL path.
* No layer-shell, xdg-decoration, xdg-activation, foreign-toplevel, screencopy,
  workspace, idle-inhibit, session-lock, pointer-constraints or relative-pointer.
  Protocol bits do not imply desktop parity: subsurfaces, popups, viewporter
  and fractional scale exist, and GTK3/GTK4 hello windows run, but there is no
  toolkit shell, portal, IME, accessibility or multi-output.
* X11 is the bounded Xwayland M1 above: no Xorg/Xvfb/Xephyr, XWM property
  bridge, GLX/EGL/GBM/DRI3, XTEST, multi-screen or X11 desktop session.
  The nested GNOME Shell 46 M1 is the one toolkit session: it is not a GNOME
  OS login and lacks gnome-session, the system bus, gsd/logind, colord,
  polkit, ibus, NetworkManager, an inner Xwayland, portals and accessibility.
  Its headless virtual-monitor mode selects `renderer=virgl`; the nested X11
  path also renders through virgl and its gate requires non-black QMP pixels,
  with CPU readback/composite presentation rather than dmabuf scanout.  The
  display-manager gate installs third-party
  Sway/Weston/GTK session payloads as `.fpkg` files to prove the installed
  session path; that is integration evidence, not parity with those desktops.
  KDE Plasma 5.27 is the bounded nested `.fpkg` session in the table above
  (KWin on the native `wl_shm` parent, QPainter compositing), not a
  DRM/GBM/EGL desktop.  Xfce, wlroots/smithay and other GTK/Qt desktop
  sessions remain absent from this tree.  Hyprland 0.42 exists only as the
  bounded nested
  Linux-ABI session above (installable as `ferrum-hyprland`), not as a
  DRM/GBM/EGL desktop or a hardware session.  GNOME is the bounded nested
  `.fpkg` session above, not a GNOME OS or GDM login claim.
* The graphical display manager M1 (`dm` + `greeter` + `ferrum-session` +
  `dm-auth`) covers typed greeter -> PAM -> kernel session -> logind ->
  installed session -> logout, with an opt-in
  `/disk/etc/ferrum/dm.enabled` boot service and the `dm` shell command.  It
  is one seat/output and one shared DM compositor; the greeter and session
  clients are unprivileged, but the parent compositor still runs as root
  because devtmpfs DRM nodes are 0644.  There is no lock screen, VT
  switching, a full Xorg server, remote login, concurrent multi-user
  sessions or compositor peer-credential sandbox.  The AF_UNIX socket path is
  the only Wayland access boundary.
* The shell is one process; its taskbar and workspaces manage only its own
  toplevels. Raise/restore are unmap/remap, not `xdg_activation`. The
  panel/dock are not layer-shell, so windows can cover them (no strut).
* Text is the 8x16 bitmap face with ASCII coverage and CP437 mapping: no
  shaping, fallback, bold face, icon font or full Unicode. No animations,
  blur or frame pacing. Firefox/Zen windows, WebKitGTK and X11 clients are not
  part of this desktop; see [COMPAT.md](COMPAT.md).

## Display manager

`/bin/dm` is a native display manager with the GDM/SDDM shape:

1. dm (root) starts one `/bin/wayland-native` compositor and an
   unprivileged `/bin/greeter` (uid 999) over an inherited AF_UNIX socketpair.
   The greeter draws a full-output Ferrum Nocturne login card with a typed
   account field, masked password field, a chooser built from the installed
   `/usr/share/wayland-sessions/*.desktop` and `/usr/share/xsessions/*.desktop`
   entries (honouring `Name`, `Exec`, `TryExec`, `DesktopNames`, `Hidden`,
   `NoDisplay`, `Type` and an executable `Exec`), a visible installed-session
   list, Sign in, Power off and Reboot controls and error text.  dm
   independently re-parses and re-validates the selected id before PAM, so a
   stale/forged chooser value is rejected with `FAIL 3 unknown session` or
   `FAIL 4 session unavailable`.  The greeter never reads
   `/disk/etc/shadow` and has no account list to enumerate users.
2. A submit is hex-encoded on the inherited socketpair.  dm spawns
   `/bin/dm-auth`, a dynamically linked libpam session worker, so the
   31 MiB Argon2id work area lives in a fresh address space rather than in
   the long-lived manager.  The `ferrum-dm`/`ferrum-dm-x11` stack is
   `pam_unix` + `pam_nologin` + `pam_systemd` (`kernel=0`) + `pam_umask` +
   `pam_limits` + `pam_env` + honest `pam_keyinit`/`pam_gnome_keyring`
   no-ops.  `pam_systemd` creates the real logind session in the worker and
   the worker stays alive until logout; dm uses that session id instead of
   creating a second one.  dm also forwards the complete PAM environment
   (through the native `pam_ferrum_getenvlist`) and the `pam_umask` value.
3. On success dm forks a blocked leader, writes the real
   `XDG_SESSION_ID`, and the child applies the account
   uid/gid/groups/Principal/umask before exec'ing `/bin/ferrum-session`.
   The launcher supplies `XDG_SESSION_TYPE`, `XDG_SESSION_DESKTOP`,
   `XDG_CURRENT_DESKTOP`, `XDG_RUNTIME_DIR`, `WAYLAND_DISPLAY`/
   `WAYLAND_SOCKET` and the PAM environment, then execs `/bin/session` with
   the selected descriptor name.  `/bin/session` re-parses the installed
   descriptor and starts its real nested compositor and client (the gates
   use Sway 1.9 and Hyprland 0.42 with GTK3 clients; the native desktop and
   browser kiosk remain the first-party paths).
4. When the installed session exits — normally or by faulting — the session
   leader exits, dm reaps it, records `DM-SESSION-END` (and
   `DM-SESSION-CRASH` for a nonzero status), sends `RELEASE` to the PAM
   worker (which closes the logind session), and starts a fresh greeter.
   The Sway/Hyprland gates log out with the session's own `q` binding;
   `make test-dm` also logs in the faulting `zz-crash` descriptor.
5. The greeter's Power off/Reboot buttons (and F10/F11) are forwarded by dm
   to logind's `CanPowerOff`/`PowerOff` or `CanReboot`/`Reboot`; logind is
   started with `--allow-power` by the display manager.  This is an M1
   single-machine path through `SYS_SHUTDOWN`, not systemd-logind or ACPI
   S-state parity.

Enable it on a writable image with either:

```text
mkdir /disk/etc/ferrum
write /disk/etc/ferrum/dm.enabled 1
```

then reboot (or run `dm` from the serial shell for one session).  The default
image leaves the flag absent, so the serial root shell remains the default
recovery console.

Evidence: `user/dm/`, `user/pam/`, `tests/desktop/dm_test.py`,
`tests/desktop/dm_hyprland_test.py`, `tests/desktop/dm_sway_test.py`,
`tests/desktop/sddm_test.py`, `tests/desktop/dm_x11_test.py`,
`tests/desktop/dm_image.py`, `tests/auth/pam_test.py`, `make test-dm`,
`make test-dm-hyprland`, `make test-dm-sddm`, `make test-dm-sway`,
`make test-dm-x11`, `make test-pam`, `make test-pam-session`.  `make test-dm`
drives the native desktop path plus the missing-TryExec/Hidden filters,
unknown account, crashing session, poweroff and reboot controls.
`make test-dm-hyprland` drives the installed `.fpkg` Hyprland descriptor
through PAM/logind, QMP pixels/input, logout and logind poweroff.  The
extended `make test-dm` gate was run on 2026-11-30 as
`python3 tests/desktop/dm_test.py` (BIOS, QMP, exit 0, log
`build/dm-test.log`, captures `build/dm-greeter-first.png`,
`build/dm-desktop.png`, `build/dm-greeter-return.png`,
`build/dm-greeter-power.png`, `build/dm-greeter-reboot.png`).  It listed the
installed sessions while filtering a missing `TryExec` and a `Hidden=true`
entry, rejected a wrong password and the unknown `nosuchuser` account
through PAM, logged in the native desktop as uid 1000, showed the logind
session, logged out with Meta+Q, logged in the faulting `zz-crash`
descriptor (`SESSION-CLIENT-EXIT`, `SESSION-DONE id=zz-crash status=5`,
`DM-SESSION-END ... id=zz-crash code=5`, `DM-SESSION-CRASH ... code=5`),
returned to the greeter, clicked Power off (`DM-POWER-CAN action=PowerOff
result=yes`, `LOGIND-POWER action=poweroff uid=0`) and a second boot's
Reboot button (`DM-POWER-CAN action=Reboot result=yes`, `LOGIND-POWER
action=reboot uid=0`) with QEMU exiting both times.  This is not a
GDM/SDDM source port or a VT/lock-screen implementation.
`make test-audio-session` uses the same greeter -> PAM -> logind path to prove
unprivileged audio: it starts the installed `audio-session.desktop` descriptor
as uid 1000, where `/bin/audiosession` stats root-owned 0666 `/dev/snd/*` and
`/dev/audio*` nodes, opens them, gets a real second-PCM-open `EBUSY`, runs the
native PulseAudio server and real libpulse + libasound clients as that uid,
shows `loginctl` `count=1`/`uid=1000`, and passes the host WAV frequency/mute
analysis.  The run measured `DM-AUTH-OK user=ferrum uid=1000`,
`PULSE-SERVER-READY ... uid=1000 gid=1000`, libpulse 25% amplitude 0.100 and
mute 0.016, libasound 25% amplitude 0.061 and mute 0.015 (the 25% control is
applied as codec amp plus PCM copy gain).  Capture remains the sink monitor,
not an ADC/microphone; this is BIOS QEMU only and makes no physical-hardware
or udev/ACL/seat-policy claim.  See `docs/DRIVERS.md`.

The installable-session gate was re-run on 2026-12-05 twice: directly as
`python3 tests/desktop/dm_hyprland_test.py` and then through the product
target `make test-dm-hyprland` (full userland + kernel + image rebuild);
both were BIOS/QMP under TCG and exited 0.  The marker list below is the
`make` run; the direct run recorded the same assertions with only the QMP
sampling coordinates differing.  In order: `PASS installer shell is responsive`,
`PASS local .fpkg repository registered`, `PASS ferrum-hyprland and its
dependencies installed in the guest`, `PASS post-install FFS2 check`,
`PASS display-manager boot shell is responsive`, `PASS dm, logind, greeter
and installed Hyprland descriptor`, greeter pixels, `PASS PAM ->
kernel/logind -> installed Hyprland descriptor -> client starts`,
`PASS installed Hyprland GL renderer: virgl`, `PASS nested Hyprland
dispatched the client map`, QMP green/blue and red/yellow client frames,
pointer/keyboard, then this lane's additions: `PASS terminal client started
by the session helper`, `PASS second tiled terminal started`, `PASS
layer-shell bar started by the session helper`, `PASS layer-shell surface
configured by Hyprland: 800x32`, `PASS layer-shell bar committed buffers and
clock markers`, `PASS QMP layer-shell bar pixels: blue=64, green=64,
clock=64`, `PASS Hyprland IPC activeworkspace id=1`, `PASS Hyprland IPC
clients: classes=de-term,de-term,de-session-client`, `PASS Hyprland layer
list: de-layer-bar 800x32`, `PASS Super+2 switched Hyprland to workspace 2`,
`PASS Super+1 ... back to workspace 1`, `PASS layoutmsg swapwithmaster
(Super+J) ... geometry moved=True`, `PASS QMP server-side window border:
2888 samples, longest run 754 px`, `PASS Super+Q closed a focused client
through Hyprland (3 -> 2 clients)`, `PASS loginctl shows the Hyprland login
session`, `PASS Hyprland logout released the session and returned to
greeter`, returned-greeter pixels, `PASS returned greeter painted after
logout`, `PASS logind session count is 0 after logout`, `PASS returned
greeter Power off reached logind`, `PASS QEMU exited after logind PowerOff`,
`PASS post-install FFS2 check`, `PASS post-poweroff FFS2 check`,
`DM-HYPRLAND: PASS`.  A later 2026-12-05 rerun (exit 0) also asserted the
scoped runtime contract: `DM-SESSION-ENV ... runtime=/run/user/1000`,
`DM-SESSION-PAM-ENV XDG_RUNTIME_DIR=/run/user/1000`,
`SESSION-COMPOSITOR-READY socket=/run/hypr/wayland-1` and
`SESSION-START id=hyprland ... display=/run/hypr/wayland-1`, with the
session bus left at `/tmp/ferrum-dm-session/run-<pid>/bus`.

A third 2026-12-05 run (exit 0) exercised the gate's infrastructure
recovery: on a host running several TCG guests, the display-manager boot
stopped accumulating QEMU CPU time and the gate reported
`display manager: QEMU made no CPU progress for 150 s; treating the boot as
wedged`, restarted the guest, and then passed every session assertion from
`PASS display-manager boot shell is responsive` onward.  That retry is not a
relaxed assertion: each attempt must still reach a responsive shell and the
full marker chain.

The `make` run also exercises the prerequisite graph: `hyprland-stage`
reuses the prefix only when the recorded port-patch hash matches, and the
gate rebuilds the `.fpkg` closure when the client/config payload changes.

The run installed 8 packages (68,877,549 bytes; evidence
`build/dm-hyprland-packages.json`).  Central SHA-256 prefixes:
`ferrum-hyprland` 15,731,804 bytes / `5ad54cd1664b693a`,
`ferrum-hyprland-runtime-1` 11,314,454 bytes / `d2022f6333fb31d1`,
`ferrum-session` 1,339,805 bytes / `b16a0902e25ac65e`.  The serial log is
`build/dm-hyprland-serial.log`; captures are
`build/dm-hyprland-greeter-first.png`, `build/dm-hyprland-session.png`,
`build/dm-hyprland-bar.png` (the layer-shell bar over the session),
`build/dm-hyprland-deco.png` (bar + terminal cell grid + GTK client over the
master/stack layout with Hyprland's 2 px border) and
`build/dm-hyprland-greeter-return.png`.

The run also demonstrates the defects this lane fixed.  On a clean build the
image's `wayland-native` advertises `zwp_linux_dmabuf_v1` v3; Aquamarine
0.2.0 sends the v4 `get_default_feedback` request unconditionally, the
compositor correctly raises a protocol error, and Hyprland aborted in
`CBackend::create()` (the pre-existing green run only passed because its
image carried a `wayland-native` predating the dmabuf global).  The patched
Aquamarine treats a v3 server as having no usable dmabuf and selects the
wl_shm allocator.  Hyprland's IPC socket path overflows `sun_path` under a
per-login runtime directory, so the nested compositor is given `/run/hypr`;
the gate then proves the session is scriptable through `hyprprobe`.

The shipped nested config sets `misc:vfr = false`.  On a loaded host a
`vfr = true` run accepted the client surface (Hyprland logged the window
rules and sometimes `Map request dispatched`) while every one of the
parent's 58 Hyprland surface commits kept both alternating buffers at the
`0xff203040` background; the GTK client still logged `DE-SESSION-MAP-OK`
and 26 draws.  Re-running the same installed image with `vfr = false`
painted the client, so this is the nested software-output frame/damage path,
not the parent wl_shm attach path.  The gate waits up to 300 s for the
client's first map before starting its 90 s pixel budget because client
construction can exceed 90 s on a loaded TCG host; the Hyprland map log is
diagnostic only (the serial chardev can drop it), while the QMP pixels remain
the pass condition.
The guest installer transaction is the product path, not host-side payload
extraction; the `--stage` mode remains a development fallback and is not an
install claim.  The SDDM-class gate was run on
2026-11-28 as:

```text
python3 tests/desktop/sddm_test.py --keep
# equivalent Make target: make test-dm-sddm
```

It reached `SDDM: PASS (typed greeter -> PAM -> kernel/logind ->
Sway/GTK -> QMP pixels/input -> logout; build/sddm-test.log)` with
`EXIT=0`.  The serial log records `GREETER-READY ... sessions=4 uid=999`,
`GREETER-CANVAS`, `DM-AUTH-FAIL` for the wrong password,
`DM-AUTH-OK user=ferrum uid=1000`, `LOGIND-SESSION-NEW id=1`,
`SESSION-COMPOSITOR-READY socket=/tmp/ferrum-dm-session/run-6/wayland-1`,
`DE-SESSION-MAP-OK`, `DE-SESSION-BUTTON button=1`, `DE-SESSION-KEY
keyval=99`, `DE-SESSION-KEY keyval=113` (`q`), `LOGINCTL-SESSIONS count=1`,
`SESSION-DONE id=sway status=0`, `DM-GREETER-RESTART`, a second
`GREETER-READY`/`GREETER-CANVAS`, and `LOGINCTL-SESSIONS count=0`.  The
QMP captures are [the typed greeter](screenshot-dm-greeter.png),
[the Sway 1.9 + GTK3 session](screenshot-dm-sddm-sway.png), and
[the greeter after logout](screenshot-dm-return.png); the gate also
checks the red/yellow/white scanout pixels programmatically.

The gate requires a real Sway 1.9 + GTK3 client, QMP pointer/keyboard
markers inside that client, `loginctl` count=1, then the session's `q`
logout, `SESSION-DONE`, `loginctl` count=0, and a second painted greeter.
`make test-dm` (native desktop) also passed on the same tree.  The X11
gate selects the installed `ferrum-x11` xsession through the same greeter,
PAM and logind path; its serial records `SESSION-START id=ferrum-x11 ...
type=x11`, `SESSION-X11-SERVER-READY socket=/tmp/.X11-unix/X0`,
`X11-LAUNCH mode=xwayland`, `X11-WM-READY`, `X11-PROBE-READY`,
`X11-PROBE-REPAINT-DONE`, QMP red/green/blue/white pixels, a QMP key that
repaints the probe, `SESSION-CLIENT-EXIT pid=9 status=0`,
`SESSION-DONE id=ferrum-x11 status=0` and `LOGINCTL-SESSIONS count=0`.
It is not GDM/SDDM source or binary compatibility, a VT/lock-screen
implementation, remote login, or physical-hardware validation, and the
installed-session payload is extracted host-side for the gate
(`make test-de` is the in-guest package-install gate).  The kernel
`ftruncate`-after-`fchmod(fd, 0)` rule needed by wlroots' keymap shm file
is covered by `tests/linux/fileabi_probe.c`
(`FILEABI-OPEN-FTRUNCATE-OK`); the DM session cannot receive keyboard
input without it.  The X11 gate also exposed a teardown bug: the native
session launcher blocked in `wait(pid)` for the Linux-ABI Xwayland/X11 WM
children after the client exited.  It now sends the termination signals
and proceeds without a blocking wait, so `SESSION-DONE` and the logind
release are reached.  Native `SYS_KILL` still targets one Linux task (the
group leader); atomically terminating every sibling Linux thread remains
a kernel gap, not a claim made here.

### Packaged SDDM and GDM-shaped greeters

Two further display managers ship as separate packages over the same native
PAM/logind session stack.  They are additional product lanes, not replacements
for `/bin/dm`; a boot flag (`/disk/etc/sddm.enabled`, `/disk/etc/gdm.enabled`)
selects exactly one of the three, and `/disk/etc/ferrum/dm.enabled` always
wins if present.

**`ferrum-sddm`** installs `/bin/sddm`, `/bin/sddm-greeter`, `/etc/sddm.conf`,
`/etc/pam.d/ferrum-sddm`, and the packaged `ferrum-breeze` theme under
`/usr/share/sddm/themes/ferrum-breeze/` (`metadata.desktop` + `theme.conf`).
`/bin/sddm` is the SDDM-shaped manager: it parses its own `sddm.conf`
(`[Users] HideSystemUsers`, `[Last] Session/User`, an accepted-and-ignored
`[General] HaltCommand`), publishes the real account list from
`/disk/etc/passwd` (never shadow) to the unprivileged greeter, and remembers
the last successful account+session in `/disk/etc/sddm/state` (tmp+rename,
root:root 0644).  Installing the package writes `/disk/etc/sddm.enabled`
(the path `shell.rs` checks, not `/etc/ferrum/`), which is what selects this
greeter at boot.  The `ferrum-sddm` stack is `pam_unix` + `pam_nologin` +
`pam_systemd kernel=0 type=wayland` + `pam_umask/limits/env` with honest
`pam_keyinit`/`pam_gnome_keyring` no-ops, and the greeter's session starts
through `ferrum-session`/`/bin/session` as before, with
`XDG_SESSION_ID`/`XDG_SEAT`/`XDG_RUNTIME_DIR`/`WAYLAND_DISPLAY` from the real
logind record.  The theme is drawn by the native `wl_shm` client (a two-pane
Breeze-shaped card: account column with an avatar row per account, credential
column, session chooser, Sign in, and a Power/Reboot/Lock tool row) — it is
**not** Qt/QML: the packaged `metadata.desktop` declares
`Type=ferrum-native`, so a stock `sddm-greeter` would refuse the theme.

`ferrum-gdm` installs `/bin/gdm`, `/bin/gdm-greeter`, `/etc/gdm/gdm.conf` and
reuses the GDM-shaped `/etc/pam.d/gdm-password` stack.  It is the same session
flow under GDM's configuration shape and greeter layout, not GNOME's
`gdm`/`gdm-session` source and not a GDM-owned compositor.

Gate `make test-sddm-full` (BIOS, QMP, 2 GiB guest) proves, via a fresh image
built with the two-account auth seed (`ferrum` uid 1000 and `desktop2` uid
1001, the latter an Argon2id credential produced by the same `user/auth/phc`
code the guest verifies):

- the greeter paints the Breeze card and lists exactly the two real accounts
  (`SDDM-GREETER-USERS count=2`, `SDDM-GREETER-USER-ENTRY` rows) and the
  installed sessions, with the account pane / credential fields / Sign in
  button / avatar checked from QMP pixels;
- a real pointer click/keyboard sequence selects an account
  (`SDDM-GREETER-USER-SELECT`), the wrong-account/password path is covered by
  the legacy `make test-dm` gate, and the fixture password authenticates via
  PAM (`SDDM-AUTH-OK user=ferrum uid=1000`);
- `SDDM-STATE-SAVE ... ok=1` records the choice, `SDDM-LOGIND-SESSION` shows
  the logind record, and the nested Sway session maps (`DE-SESSION-MAP-OK`)
  and receives QMP pointer/keyboard (`DE-SESSION-BUTTON`, `DE-SESSION-KEY`);
- `loginctl list-sessions` shows the uid-1000 session; `lock-sessions` sets
  `LockedHint=true` and `unlock-sessions` clears it;
- logout (`q`) logs `SESSION-DONE`, `SDDM-SESSION-END ... code=0`,
  `SDDM-GREETER-RESTART`, and the returned greeter restores the remembered
  account and session (`SDDM-GREETER-RESTORE-USER`,
  `SDDM-GREETER-RESTORE-SESSION session=sway`), with `loginctl` count 0;
- the second account (`desktop2`, uid 1001) logs in through the same greeter
  and session path (`SDDM-AUTH-OK user=desktop2 uid=1001`, `loginctl` uid
  1001), logs out, and `desktop2` becomes the remembered account;
- the greeter Lock tool with no live session reports the truthful
  `SDDM-LOCK-NONE action=LockSessions sessions=0` (logind's `LockSessions`
  succeeds for zero sessions, so dm asks `ListSessions` first);
- the greeter Power tool reaches logind (`SDDM-POWER-CAN action=PowerOff
  result=yes`, `SDDM-POWER action=PowerOff`, `LOGIND-POWER
  action=poweroff`), QEMU exits, and the host `fsck`/`hostfs --check` accepts
  the extracted FFS2 partition;
- the image is built from the real `ferrum-sddm` payload: the gate fails if
  `/bin/sddm`, `/bin/sddm-greeter` or `/etc/pam.d/ferrum-sddm` in the
  `.fpkg` differ byte-for-byte from the binaries it boots, and it requires
  the kernel's own `sddm: autostart enabled by /disk/etc/sddm.enabled` line
  from the flag the package installs (no manual `sddm` command).  That check
  found a real defect: the flag was staged under `/etc/ferrum/`, where
  `shell.rs` never looks, so the installed package could not have started.

`make test-gdm-full` proves the second package: the GDM greeter paints its
card/account pane, `ferrum` authenticates through `/etc/pam.d/gdm-password`,
the selected Sway session starts as a logind session, logout returns to the
greeter with the account remembered (`GDM-STATE-SAVE ... ok=1`), its Lock tool
is required to reach logind (`GDM-LOCK-NONE` when no session is live, as in
the SDDM lane), and the Power tool powers off through logind.  It applies the
same payload-identity and kernel-autostart checks against `ferrum-gdm`.

The final SDDM and GDM runs are recorded in `build/sddm-full-run.log` (19
`PASS` lines, `EXIT=0`) and `build/gdm-run.log` (9 `PASS` lines,
`EXIT=0`), with captures [the Breeze-shaped SDDM greeter](screenshot-sddm-greeter.png),
[the greeter after two-account logout](screenshot-sddm-return.png) and
[the GDM-shaped greeter](screenshot-gdm-greeter.png).  Those runs include the
payload-identity and kernel-autostart checks above, plus the GDM Lock control;
they finish with a host FFS2 check of the extracted partition.  Both gates are
opt-in while the tree is being merged; they do not replace `make test-dm`,
`make test-dm-sddm`, `make test-dm-sway` or `make test-dm-gnome`, and none of
those were weakened.

Non-claims for this lane: no Qt/QML/`sddm-helper` source compatibility, no
upside-down SDDM plugin/theme ecosystem, no GDM/gnome-session source
compatibility, no VT switching, no Xorg server, no per-session compositor
isolation, no lock screen beyond logind's `LockedHint`/`Lock` signal, and no
physical-hardware validation.  The nested-session memory pressure seen on a
loaded TCG host (two consecutive Sway+GTK sessions in a 1536 MiB guest) is why
the gate uses a 2 GiB guest; the kernel-side `ENOMEM` on the second nested
session's shm `mmap` is recorded as a real limit, not hidden.

Baseline status: `make test-dm`, `make test-dm-sddm` and the two package
gates above were rerun green on this tree.  `make test-dm-gnome` did **not**
complete: on first attempt it failed at `pkg repo add` with the stale 1 MiB
index bound (fixed above), and on the rerun it reached and passed the
in-guest install, the post-install FFS2 fsck, the greeter pixel probes and a
timed `pkg verify` (3,410 files, 249,879,959 bytes), then failed the GUI
submit because keystrokes were dropped on the starved TCG host — the
transcript records only four of the six password characters
(`33 18 19 19 22 50 15 33 18 19 19 108` instead of two full `ferrum` words)
and no `GREETER-SESSION-SELECT`, the same burst-input loss `make test-gui`
documents.  The affected chooser lives in `user/dm/greeter.rs`, which this
lane never modified, and the run's own `user/dm/session.rs` change is on the
post-login path, so this is not attributed to it — but it is also not
evidence, so no GNOME baseline claim is made here.  Smallest next step: rerun
`python3 tests/desktop/dm_gnome_test.py --gpu require` on an idle host.

The stock Ubuntu 24.04 SDDM 0.20/Qt 5.15.13 binaries were also staged and
probed, and do **not** replace `/bin/dm`.  `sddm --example-config` loads Qt5
and prints the complete 0.20 config, so the binaries are real; the greeter
then fails before any login because the Qt Wayland platform plugin is found
but cannot initialize (`qt.qpa.plugin: Could not load the Qt platform plugin
"wayland" ...`), and the daemon's greeter socket connect reports ECONNREFUSED.
The exact staged closure, commands, loader/mmap output and non-claims are in
`tests/desktop/README-sddm-stock.txt`.  Even with the plugin fixed, SDDM
cannot use Ferrum's native-ABI `libpam.so.0` from its Linux-ABI
`sddm-helper`, and it expects systemd-logind session methods, a system D-Bus
service manager, `/dev/tty*` VT control and an Xorg/VT display server.
Ferrum has a bounded logind façade for the native DM and rootless Xwayland,
not systemd's implementation or VT ownership.  No stock-SDDM login, greeter
screenshot, systemd, VT or Xorg parity is claimed.

### Gate status (measured 2026-12-05)

`make test-wayland-desktop` (BIOS q35, virtio-gpu, QMP) passes and prints:

```
WL-DESKTOP-OUTPUT-EVENTS names=2 descs=2 bad=0
WL-DESKTOP-SECOND-OUTPUT present name=FERRUM-2 scale=1 mode=640x480
WL-DESKTOP-XDG-OUTPUT index=1 logical=640x480 at=1280,0 done=1
WL-DESKTOP-LAYERS bg=1 bar=1 bar_size=1280x52 note=1
WL-DESKTOP-DECORATION-OK mode=1
WL-DESKTOP-ACTIVATION token=yes surface=15
WL-DESKTOP-CONSTRAINTS lock=1 confine=1
WL-DESKTOP-TABLET devices=0 tools=0
WL-DESKTOP-PRIMARY select=59 offer=1 payload=15
WL-DESKTOP-DATA-CONTROL source=64 device=65
WL-DESKTOP-FOREIGN export=1
WL-DESKTOP-IDLE inhibit=1
WL-DESKTOP-GAMMA failed=1
WL-DESKTOP-KEYMAP format=1 size=66503
WL-DESKTOP-RESULT pass
frame clock: frames=48 flips=60 completed=59 coalesced=17 damage_only=48 full=0 full_pct=0
PASS protocol errors (10 probes): only the offending client dropped, compositor alive
```

The keymap size 66,503 is the host-generated German layout (`xkbcli
compile-keymap --layout de`), so `--keymap de` really delivers a different
keymap than the 64,756-byte US one.  The gate also proves client-death cleanup (every layer destroyed, primary
selection cleared, a new client still connects) and protocol-error handling:
ten invalid desktop-extension requests (layer role conflict, invalid layer,
already-constructed surface, bad anchor, oversized layer, bad keyboard
interactivity, double pointer constraint, invalid decoration mode, activation
token reuse, xdg-foreign on a non-toplevel) each produce a `wl_display.error`,
disconnect only that client, and leave the compositor serving.

The other wayland gates were re-run on the final source: `test-wayland`,
`test-libwayland`, `test-wayland-native` and `test-wayland-clipboard` pass
(`test-wayland` needed one re-run: a single guest reset at the sub-sibling
protocol probe under host load, passing cleanly the second time).
`test-wayland-tiling` fails at the same `WL-TILE-COMMIT three` wait with the
pre-change binary as with this one, twice each, under a host load average
above 18 with up to ten concurrent guest builds from other lanes; it is a
TCG scheduling timeout in the third client's tile-commit handshake, not a
tiling-logic regression (this work does not modify the tiling code).  It is
reported as a flake, not as green.

The X11 apps gate (`make test-x11-apps`, BIOS stage) was run four times
against this compositor.  The first run exposed a real regression: the
compositor sent `wl_output` `description` at event index 6, libwayland
rejects it as "interface 'wl_output' has no event 6", and Xwayland dropped
the connection.  After fixing the indices to name=4 / description=5,
Xwayland connected, the EWMH WM became ready, and successive runs passed
xrdb, xdpyinfo, setxkbmap, MIT-SHM, PRIMARY+CLIPBOARD selection, three
simultaneous xev clients, XI2 raw events and XTEST.  The runs then hit
timing-sensitive steps (one at the xdg-activation `act-xev` exit, two at the
ConfigureRequest resize / resize-client exit) on a host at load average
10-19 with up to ten guest builds from other lanes.  A baseline-compositor
run under the same load failed *earlier* (at `xdpyinfo`).  The wl_output fix
is proven necessary and correct, Xwayland stays up through the core X11
suite, but the full X11 apps gate is **not** reported green here; the
resize and activation steps need a quiet host or a re-run.

## Captures
QMP captures: [Ferrum Nocturne shell](screenshot-desktop.png), [typed display-manager greeter](screenshot-dm-greeter.png), [display-manager desktop session](screenshot-dm-desktop.png), [Sway 1.9 + GTK3 session through the SDDM-class gate](screenshot-dm-sddm-sway.png), [rootless Xwayland X11 probe through the display manager](screenshot-dm-x11.png), [packaged SDDM Breeze-shaped greeter](screenshot-sddm-greeter.png), [packaged GDM-shaped greeter](screenshot-gdm-greeter.png), [greeter after logout](screenshot-dm-return.png), [real PTY terminal](screenshot-terminal.png), [framebuffer desktop](screenshot-gui.png), [GTK4 hello window](screenshot-gtk4.png), and the [browser Wayland toplevel](../tests/screenshots/evidence-2026-11-24-browser/browser-wayland.png).  The dated 2026-11-24 gallery, including launcher, System Monitor, drag/maximize/snap/workspace and Wayland frames, is in [`tests/screenshots/evidence-2026-11-24/`](../tests/screenshots/evidence-2026-11-24/) with a per-gate manifest in [`tests/screenshots/README.md`](../tests/screenshots/README.md).
