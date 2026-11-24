# Ferrum Nocturne: the default native desktop theme

**Ferrum Nocturne** is the default visual language of the native FerrumOS
desktop (`user/desktop/`).  It takes *shape inspiration* from modern Hyprland
rices such as the end4 dotfiles — a dark low-contrast palette, a floating
rounded top bar with workspace pills, a centred launcher grid, a bottom dock,
rounded floating windows with shadows and a keybind cheatsheet — while
remaining a plain native-ABI Wayland client.

It is **not** Hyprland, Waybar, wofi, GTK, Qt, layer-shell or a theme
compatibility layer.  There is no Hyprland configuration parser, no Waybar
process, no wofi binary, no CSS and no GPU effect.  Every pixel is drawn by
`user/desktop/ui.rs` into `wl_shm` ARGB8888/XRGB8888 buffers and composited on
the CPU by `wayland-native`.

| Item | Value |
|---|---|
| Theme name | `ferrum-nocturne` (serial: `DESKTOP-THEME name=ferrum-nocturne`) |
| Source of truth | `user/desktop/theme.rs`, `user/desktop/widgets.rs` |
| Test | `make test-desktop` (`tests/desktop/desktop_test.py`) |
| Default test output | 1280x800 (QEMU virtio-gpu preferred mode), CPU scanout; layout is width-adaptive |
| Font | in-tree 8x16 VGA bitmap face (`kernel/src/font.rs`), ASCII only |
| Effects | integer gradients/glows, rounded rects, ARGB shadows; no blur/GPU |

## Palette

The palette is small and coherent: near-black surfaces, three elevated
surfaces, one periwinkle primary accent and a semantic support set.  The
`0x` values are the exact constants in `theme::color`.

| Token | Hex | Use |
|---|---|---|
| `CRUST` / `SHADOW` | `#07090f` / `#04050a` | shadow and letterbox black |
| `BASE` | `#0b0e16` | wallpaper base |
| `MANTLE` | `#10141f` | one step above wallpaper |
| `SURFACE0` | `#161b28` | floating bar, dock, cards |
| `SURFACE1` | `#1d2333` | inactive chips, tiles, pills |
| `SURFACE2` | `#262e42` | active tile, keycap, icon badge |
| `OVERLAY` / `BORDER` | `#39425b` / `#333c54` | outlines |
| `BORDER_SOFT` | `#242b3d` | separators and inactive borders |
| `TEXT` | `#dde5f7` | primary ink |
| `SUBTEXT` | `#a7b2cc` | secondary ink |
| `MUTED` / `FAINT` | `#6f7a98` / `#4a5570` | labels and hints |
| `ACCENT` | `#8aa9ff` | primary periwinkle accent, active workspace |
| `ACCENT_HI` | `#bfd0ff` | launcher heading |
| `ACCENT_DIM` | `#3d4f80` | focus border, quiet accent lines |
| `LAVENDER` | `#c2a8ff` | About identity, occupied-workspace dot |
| `CYAN` | `#8edcff` | System Monitor identity and memory meter |
| `GREEN` | `#92dbb0` | terminal identity and status |
| `YELLOW` | `#f0cf9a` | cheatsheet identity, high-memory warning |
| `RED` | `#f29b9b` | close control |
| `WINDOW` | `#11151f` | window body |
| `TITLE_ON` / `TITLE_OFF` | `#1d2436` / `#151a25` | focused/inactive titlebar |
| `TEXT_BG` | `#0c0f16` | terminal content |
| `STATUS_BG` | `#163427` | terminal status strip |
| `CLOCK_BG` | `#0f1420` | clock content |
| `ABOUT_BG` | `#121827` | About content |
| `SYSTEM_BG` | `#0f1622` | System Monitor content |
| `CHEAT_BG` | `#101420` | cheatsheet content |
| `MENU_BG` / `MENU_ITEM` | `#151a27` / `#1d2436` | launcher panel / tile |

Application accents are stable identities, not random colour: Clock
`#8aa9ff`, Terminal `#92dbb0`, About `#c2a8ff`, System Monitor `#8edcff`,
Keybindings `#f0cf9a`.

## Typography, spacing and shape

The 8x16 bitmap face is used at four scale steps:

| Token | Pixels | Use |
|---|---|---|
| `MICRO` / `BODY` / `TITLE` | 8x16 | labels, rows, window titles |
| `LARGE` | 16x32 | top-bar clock |
| `DISPLAY` | 24x48 | Clock window time |

Spacing tokens are 4 / 8 / 12 / 16 / 24 / 32 logical pixels.  Corner radii are
6 (chips/keycaps), 10 (window/tile), 13 (bar) and 18 (dock/launcher).  Window
chrome: 8 px transparent ARGB shadow margin, 10 px body radius, 1 px border,
30 px titlebar, a per-app accent tick on the focused titlebar and circular
close/maximize controls.  There is no server-side decoration protocol; the
chrome is drawn by the client exactly like the content.

## Layout

```
+------------------------------------------------------------------+
|  6px margin -> rounded floating bar (SURFACE0, r=13)              |
|  [launcher] FERRUM    1 2 3 4 5   task chips   HH:MM   status    |
+------------------------------------------------------------------+
|                                                                  |
|   wallpaper: gradient + integer aurora glows + dot matrix + ring |
|                                                                  |
|        +----------------+          +---------------------+       |
|        | Clock          |          | Ferrum Terminal     |       |
|        | 14:03:22       |          | motd + input line   |       |
|        +----------------+          +---------------------+       |
|                                                                  |
|                 [TERM] [CLOCK] [ABOUT] [SYSTEM] [KEYS]            |
|                     floating dock (SURFACE0, r=18)               |
+------------------------------------------------------------------+
```

The top bar and dock are role-less `wl_surface` layers with ARGB8888
buffers; the wallpaper is an XRGB8888 layer.  The launcher is a third ARGB
layer mapped on demand above the windows with an input region restricted to
its panel.  The dock is attached at the bottom with the standard
`wl_surface.attach(x, y)` offset — no layer-shell request.

## Shell surfaces

| Surface | Kind | Behaviour |
|---|---|---|
| Wallpaper | XRGB layer | gradient, aurora glows, dot matrix, rings, wordmark, dock shadow |
| Top bar | ARGB layer | launcher button, wordmark, 5 workspace pills, window chips, centred `HH:MM`, date/memory/tasks/uptime chips |
| Dock | ARGB layer | 5 app tiles with active underline and per-app glyphs |
| Launcher | ARGB layer | dim backdrop + 3x2 application grid with keybind hints |
| Clock | xdg toplevel | live RTC time/date, uptime, tasks, free memory |
| Terminal | xdg toplevel | `/etc/motd`, bounded input line, Enter appends a line, Backspace edits |
| About | xdg toplevel | `/etc/version`, ABI, protocol, display, tasks, memory, uptime, explicit missing-feature line |
| System Monitor | xdg toplevel | live `SYS_INFO`: memory meter, tasks, CPUs, uptime, display, TSC, ABI |
| Keybindings | xdg toplevel | 15 real keybindings rendered as keycaps, including compositor snap arrows |

All toplevels are ARGB8888 so the transparent shadow margin and rounded body
blend over the wallpaper or the window below.  This is ordinary `wl_shm`
format support, not a compositor extension.

## Workspaces

The bar shows five workspace pills.  Workspaces are a **client-side** model:
the shell tags each of its xdg toplevels with a workspace and switches by
unmapping the windows that do not belong (attach-NULL + commit) and remapping
the ones that do.  This is the same protocol-clean unmap/remap used by the
taskbar raise.  There is no workspace protocol, no foreign-toplevel protocol
and no compositor workspace state.  Because it is client-side it naturally
only manages this shell's own windows.

* The active pill is filled with `ACCENT`; inactive pills use `SURFACE1` and
  carry a lavender dot when the workspace owns windows.
* `Super+1..5` or a pill click switches.
* A launcher/dock activation on a window in another workspace switches to it
  and remaps the window.
* Keyboard focus can remain on an unmapped surface after hiding the last
  window; the shell receives key events normally, and `Meta+W`/`Meta+M` are
  ignored unless the focused window is mapped and on the current workspace.

## Keybindings

Bindings handled in `Shell::handle` plus the four server-side snap arrows
consumed by `user/wayland/compositor.rs`; the cheatsheet window renders the
same table and describes the arrows as compositor policy.

| Chord | Action |
|---|---|
| `Super+1..5` | switch workspace |
| `Super+Return` / `Super+T` | open/raise Ferrum Terminal |
| `Super+Space` / `F1` | toggle launcher grid |
| `Super+C` | open/raise Clock |
| `Super+A` | open/raise About |
| `Super+S` | open/raise System Monitor |
| `Super+/` | open/raise Keybindings |
| `Super+Tab` | cycle/raise visible windows |
| `Super+Left` / `Super+Right` | snap focused window to the left/right half (compositor policy) |
| `Super+Up` | maximize the focused window to the full output |
| `Super+Down` | restore the saved pre-snap floating geometry |
| `Super+M` | maximize / restore focused window (client xdg request) |
| `Super+W` | close focused visible window |
| `Super+Q` | quit the desktop |
| `Esc` | close the launcher; the compositor's ESC policy also closes a focused toplevel |
| pointer titlebar drag | `xdg_toplevel.move` |
| pointer close circle | close toplevel |
| pointer maximize circle | `xdg_toplevel.set_maximized` / `unset_maximized` |
| dock tile / taskbar chip | launch, switch workspace and/or remap raise |

`Super` is the compositor's Meta modifier bit (64).  Ctrl+Alt is deliberately
not used because Ctrl+C is the kernel console's SIGINT chord in this test
environment.

## Evidence

`make test-desktop` prints (order and exact strings from
`tests/desktop/desktop_test.py`):

```
PASS Ferrum Nocturne palette, rounded floating bar/dock and ARGB chrome (QMP pixels)
PASS workspace pills unmap/remap real toplevels (QMP pixels)
PASS dock tile click raises the running Clock
PASS floating launcher grid -> About toplevel (QMP pixels)
PASS keybind cheatsheet toplevel with keycaps (QMP pixels)
PASS System Monitor live SYS_INFO tasks=... cpus=... mem=.../... MiB
PASS Meta+W closes the extra surfaces and refocuses the stack
PASS click focus/raise + terminal typing (QMP pixels)
PASS taskbar click -> remap raise -> Clock on top (QMP pixels)
PASS titlebar drag -> xdg_toplevel.move (...) + shadow
PASS rounded close box unmaps the toplevel (QMP pixels)
PASS Meta+C reopened a new Clock toplevel
PASS Meta+M configure -> <output> ARGB resize
PASS unmaximize restored the floating size and position
PASS Super+Left configure -> <half>x<output> left half (QMP pixels)
PASS Super+Right configure -> <half>x<output> right half (QMP pixels)
PASS Super+Up configure -> <output>x<output> + maximized state (QMP pixels)
PASS Super+Down cleared maximized and restored the floating <w>x<h> geometry (QMP pixels)
PASS Meta+Q clean exit 0
PASS native compositor no-DRM fallback
PASS desktop --self-test theme/dock/configure/commit/release, exit 0
DESKTOP: PASS
```

Screenshots and the serial transcript are written under `build/`:

| Evidence | What it shows |
|---|---|
| `build/desktop-initial.ppm/png` | palette, floating bar with active workspace pill, dock, two live windows, rounded chrome and shadow |
| `build/desktop-workspace2.ppm/png` | workspace 2 active, both toplevels hidden |
| `build/desktop-workspace1-restored.ppm/png` | both toplevels remapped after switching back |
| `build/desktop-menu.ppm/png` | dimmed backdrop and 5-app launcher grid |
| `build/desktop-about.ppm/png` | About toplevel with lavender identity |
| `build/desktop-cheatsheet.ppm/png` | 15-row keybind cheatsheet with keycaps |
| `build/desktop-sysmon.ppm/png` | live System Monitor memory meter/counters |
| `build/desktop-raise.ppm/png` | Terminal raised above Clock |
| `build/desktop-raise-taskbar.ppm/png` | taskbar remap raise puts Clock on top |
| `build/desktop-drag.ppm/png` | dragged Clock with visible shadow/rounded corner |
| `build/desktop-closed.ppm/png` | close box removed Clock |
| `build/desktop-reopen.ppm/png` | `Super+C` reopened a new Clock surface |
| `build/desktop-maximize.ppm/png` | full-output ARGB Clock |
| `build/desktop-unmaximize.ppm/png` | restored floating size/position |
| `build/desktop-snap-left.ppm/png` | `Super+Left` left-half Clock |
| `build/desktop-snap-right.ppm/png` | `Super+Right` right-half Clock |
| `build/desktop-snap-maximized.ppm/png` | `Super+Up` maximized Clock |
| `build/desktop-snap-restore.ppm/png` | `Super+Down` restored floating Clock |
| `build/desktop-test.log` | full serial transcript for both boots |

The test samples exact palette pixels, not log-only claims: bar/dock surfaces,
active/inactive workspace pills, active/inactive titlebars, application
backgrounds, the status strip, keycap fill, memory-meter fill, a rounded
corner that must *not* be the titlebar colour, and a shadow pixel that must be
darker than adjacent wallpaper.  Input is real QEMU virtio-tablet/keyboard
through evdev and `wl_seat`; screenshots are QMP `screendump` P6 images.

## Bounds and explicit gaps

* **No Hyprland/Waybar/wofi compatibility.**  This is an in-tree Rust shell,
  not a dotfile port, compositor plugin or configuration parser.
* **No layer-shell, xdg-decoration, xdg-activation, foreign-toplevel,
  screencopy or workspace protocol.**  The bar/dock/launcher are role-less
  surfaces; workspaces are client-side unmaps.
* **No animations, blur, rounded-corner shaders, GPU, EGL, Vulkan or dmabuf.**
  Pixels are CPU-composited XRGB/ARGB8888.  The "shadow" and "glow" are
  integer software blends.
* **No clipboard UI, primary selection, DnD source/target handling,
  IME/text-input or accessibility (AT-SPI) in this shell.**  The terminal
  input line is local.  The shared compositor does implement
  `wl_data_device_manager` selection and DnD; see [WAYLAND.md](WAYLAND.md).
* **No multi-output, hotplug, fractional scaling, per-output bars or
  session manager.**  One seat, one output, BSP-pinned ring-3.
* **Spleen 8x16 CP437 bitmap**; ASCII, box-drawing and the CP437 repertoire
  are covered, but there is no scalable shaping, bold face, CJK fallback or
  icon font in the native toolkit.  Glyphs are drawn with rectangles/lines.
  GTK/Firefox use the scalable system collection instead.
* **QEMU only.**  The gate runs BIOS q35 + virtio-gpu under TCG; there is no
  physical-hardware, UEFI desktop, suspend/resume or multi-GPU claim.
* **Client-side workspaces are bounded**: six toplevels per desktop, five
  workspaces, one process owns all demo windows; no foreign client discovery.
* Taskbar raise and workspace restore are protocol-clean unmap/remap, so a
  frame with the window absent is possible.  It is visible in the protocol
  log and documented, not hidden.
* Window placement remains the compositor's xdg-shell cascade; there is no
  client-positioned toplevel request.  The compositor owns keyboard
  `Super+Left/Right/Up/Down` snap left/right/maximize/restore policy for the
  single output, but there is no drag-to-edge tiling, pointer-edge gesture,
  multi-output placement or client-controlled position.
