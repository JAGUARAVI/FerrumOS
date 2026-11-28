# Real GNOME Shell on FerrumOS — evidence, 2026-11-28

Status: **partial**. The real Ubuntu 24.04 GNOME Shell 46.0 / Mutter 46.2 /
GJS 1.80.2 runtime runs through the FerrumOS Linux ABI and reaches Mutter's
Wayland display plus GNOME Shell's JS initialization. The nested session has
not yet painted a GNOME frame. No GNOME/Hyprland session pass is claimed.

## What really runs

Staged with `python3 tests/desktop/gnome_stage.py` (host GNOME/GTK3/Mesa
closure, GSettings schemas, GI typelibs including `GjsPrivate`, XKB, icons,
fonts, Xwayland 24.1.6, dash, x11-wm, glxprobe) into a 1 GiB FFS2 partition.

Serial launch sequence (BIOS, q35, virtio-gpu; the std-VGA variant is the
same without DRM):

```
spawn /disk/bin/dbusd --address /run/dbus/session_bus_socket --max-clients 64
spawn /disk/bin/wayland-native --socket /run/wayland-0 --width 1280 --height 800
linux-spawn /disk/bin/gnome-launch --display :9 /disk/bin/Xwayland :9 \
    -shm -rootless -xkbdir /disk/share/xkb -nolock -fp built-ins \
    -noreset -nolisten tcp -verbose
linux-spawn /disk/bin/gnome-launch --display :9 /bin/x11-wm
linux-spawn /disk/bin/gnome-launch --display :9 /disk/bin/gnome-shell \
    --nested --wayland --wayland-display=wayland-gnome --no-x11
```

Evidence in this directory:

- `gnome-nested-run6.log` — live gate: PASS native D-Bus broker, PASS native
  wl_shm compositor, PASS Xwayland connected to the native compositor, PASS
  X11 WM connected to `:9` (a real X9 client).
- `xwayland-final.log` — pinned Xwayland 24.1.6 on the native compositor:
  `xkbcomp` compiles the keymap (warnings only), IGLX/DRISWRAST GLX provider,
  `wl_seat` + keymap, then `XOPEN-OK display=:9 screen=1024x768`.
- `gnome-nested-virtio.log` — real `gnome-shell --nested --wayland` with
  virtio-gpu: `Running GNOME Shell (using mutter 46.2)`, owns
  `org.gnome.Shell` on the session bus, `Using Wayland display name
  'wayland-gnome'`, then GJS errors from the first missing pieces
  (`GjsPrivate`, `libgnome-bluetooth-3.0.so.13`).
- `gnome-nested-g4.log` — after the single-copy Shell DSO and GjsPrivate
  fixes, the shell reaches `Running GNOME Shell` but does not reach
  `Using Wayland display name` within the 40-minute window; the serial shows
  no further GNOME messages.
- `xwayland-compositor.png` — QMP scanout from the Xwayland run (native
  compositor background; no GNOME window yet).

## Kernel / ABI changes that this depends on

- FFS2 commit change-set sort stack-overflow fix (cherry-pick `9c697978`,
  committed as `08c27102`); GNOME's profile/cache writes otherwise triple-fault
  in `ffs2_rw::commit`.
- Linux `execve` staged-root resolution (`39c5445f` and follow-ups): absolute
  exec paths prefer `/disk`, the `#!` interpreter uses the same rule, and a
  rejected image logs its path/header. This is what lets Xwayland execute
  `/bin/sh` (staged dash) and therefore `xkbcomp`.
- Staging/runtime fixes: exactly one copy of `libshell-14.so`, `libst-14.so`,
  `libmutter-*-14.so.0` from their real `/usr` paths (GIRepository loads them
  through absolute `/usr/lib/gnome-shell` paths); `GjsPrivate` typelib; GNOME
  background/GTK4/GStreamer/HarfBuzz shlibs; dash at `/disk/bin/sh`; the
  pinned Xwayland with `/tmp/sh` and `/tmp/xkbc` patches.

Relevant commits: `7672754c`, `1b6f6adb`, `afa0d446`, `39c5445f`, `08c27102`,
`94ad2869`.

## Exact remaining blockers / smallest next step

1. **Mutter X11 nested renderer/JS start.** After `Running GNOME Shell`, the
   shell stops before `Using Wayland display name` in `gnome-nested-g4.log`.
   Smallest next step: run the staged `tests/desktop/glxprobe` under the same
   Xwayland + x11-wm pair (it exercises XOpenDisplay → glXChooseVisual →
   glXCreateContext → glXMakeCurrent), and arm the kernel Linux-park
   diagnostic to name the blocked syscall (futex/poll/read) instead of waiting
   on the 12-minute TCG startup.
2. **X9 readiness race.** Xwayland needs several minutes under TCG before it
   accepts X clients; starting `x11-wm` early fails (run5). Wait for
   `/tmp/.X11-unix/X9` and an `XOPEN-OK` client before the WM/shell.
3. **DM login wiring.** Main's generic `.desktop` session chooser lists the
   staged `gnome.desktop`, but its helper environment targets `/disk/share`
   and disables D-Bus/GL. A GNOME descriptor with `X-Ferrum-*` keys plus a
   wrapper that starts Xwayland, x11-wm and nested `gnome-shell` is the
   remaining login step; no login-to-GNOME pass is claimed.
4. **Hyprland.** Hyprland 0.57.2 (noble PPA) and its full closure are staged
   at `/disk/bin/hyprland` by `gnome_stage.py`, but it has not been executed.
   Aquamarine's Wayland backend needs `zwp_linux_dmabuf_v1`, which the native
   compositor does not implement; the next probe is its headless backend or
   DRM with `AQ_NO_ATOMIC=1`.
