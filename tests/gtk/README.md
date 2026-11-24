# GTK3/GTK4 on FerrumOS

This directory contains the real GTK probes, the static environment
launcher, and the shared US keymap.  The test runs them against the
**shipped** `build/diskbin/wayland` compositor, staged as
`/disk/bin/wayland-shipped`; there is no test-only fixture compositor and no
patch to `user/wayland`.  See `docs/COMPAT.md` for the measured result and
limits.

## Host requirements

```sh
sudo apt-get install gcc pkg-config libgtk-3-dev libgtk-4-dev \
     xkb-data libgtk-3-bin libgtk-4-bin
```

QEMU, the BIOS/UEFI images, `hostfs`, and the shipped compositor build are the
normal FerrumOS dependencies (`make`, `make hostfs`).  The test needs `PIL`
only to write PNG copies of the QMP PPM screenshots.

## What runs

* `gtk3_hello.c`, `gtk4_hello.c` — real GTK programs with an undecorated
  toplevel, a label and a cairo drawing area (red/green/blue bands and a
  magenta centre square).  They print stable `GTK*-*` markers and exit after
  `GTK_HOLD` seconds.
* `gtk_launch.c` — a tiny static Linux-ABI launcher.  The kernel shell has no
  per-command environment, so it sets the documented env
  (`WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`, `FONTCONFIG_FILE`,
  `XKB_CONFIG_ROOT`, `GCONV_PATH`, `GDK_GL=disable`, `GSK_RENDERER=cairo`,
  `DBUS_SESSION_BUS_ADDRESS=disabled:`, ...) and `execve`s the GTK binary.
  It deliberately does **not** override glibc malloc: the kernel `brk` cap
  below ld.so at `0xE00000` is the real fix.
* `fixtures/us.xkb` — a 64,756-byte `xkbcli compile-keymap --layout us`
  keymap generated from xkb-data (MIT).  The test stages it at
  `/disk/share/xkb/us.xkb`, exactly the file the shipped compositor opens for
  its XKB_V1 keyboard keymap.
* `probes/` — historical diagnostics used to isolate the old brk/ld.so and
  xkb blockers.  They are not part of the pass criteria.

## Run

```sh
make test-gtk
# or, independently:
python3 tests/gtk/gtk_test.py --mode host   # optional, see below
python3 tests/gtk/gtk_test.py --mode bios
python3 tests/gtk/gtk_test.py --mode uefi
```

`make test-gtk` stages the host GTK closure, fonts, xkb-data and gconv modules
into a copy of `build/ffs2.img`, builds BIOS and UEFI disks, and runs QEMU
sequentially.  For each firmware it boots the shipped compositor and asserts:

```text
WAYLAND-KEYMAP-FILE path=/disk/share/xkb/us.xkb size=64756
WAYLAND-KEYMAP client=0 format=1 size=64756 fd=...
GTK3-INIT-OK ... GdkWaylandDisplay
GTK3-MAP-OK ... GTK3-DRAW-OK ...
WAYLAND-COMMIT ... 480x240 ...
GTK3-MAIN-EXIT ...
```

and the same for GTK4, plus the GTK4 registry bind:

```text
WAYLAND-BIND client=0 name=6 interface=wl_data_device_manager version=3 id=...
```

Both windows are verified from a QMP screendump: the three cairo bands and the
magenta centre square must be present at the window origin reported by
`WAYLAND-MAP`.  The test also rejects the old blocker strings
(`pool resize beyond mapping`, `ack_configure serial mismatch`, GTK4
`required interfaces`, any `WAYLAND-ERROR`), so a regression cannot silently
pass.

`--mode host` is an optional protocol baseline.  The shipped compositor opens
the absolute path `/disk/share/xkb/us.xkb`; on a normal host that path does
not exist and cannot be created without root.  The host mode therefore skips
with an explicit reason unless the path is already staged, and it also skips
if the host `/dev/dri/card0` is writable (the compositor has no `--headless`
flag).  No fixture patch, bind mount or LD_PRELOAD shim is used.  The BIOS and
UEFI guest runs are the authoritative proof.

## Evidence

* `build/gtk-test.log` — orchestration and PASS/FAIL lines;
* `build/gtk-bios.log`, `build/gtk-uefi.log` — full guest serial transcripts;
* `build/gtk3-{bios,uefi}.{ppm,png}`, `build/gtk4-{bios,uefi}.{ppm,png}`;
* `build/gtk-host.log` — host baseline when it is not skipped.

## Not claimed

This is not Weston/Sway/GNOME/KDE/Hyprland parity, not X11, not D-Bus/portal,
not EGL/GBM/GL, not WebKitGTK and not a Firefox window.  See `docs/COMPAT.md`.
