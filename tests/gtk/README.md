# GTK3/GTK4 feasibility test

This directory contains the real GTK probes, the static environment launcher,
and a **test-only** fixture extension of the in-tree `wl_shm` compositor.  See
`docs/GTK.md` for the measured result and honest blockers.

## Host requirements

```sh
sudo apt-get install gcc pkg-config libgtk-3-dev libgtk-4-dev \
     xkb-data libgtk-3-bin libgtk-4-bin
```

QEMU, the BIOS/UEFI images, `hostfs`, and the `user/wayland` build are the
normal FerrumOS dependencies (`make`, `make hostfs`, `make test-wayland`).
The test needs `PIL` only to write PNG copies of the PPM screenshots.

## What runs

* `gtk3_hello.c`, `gtk4_hello.c` — real GTK programs with an undecorated
  480x240 toplevel, a label and a cairo drawing area (red/green/blue bands and
  a magenta centre square).  They print stable `GTK*-*` markers and exit
  after `GTK_HOLD` seconds.
* `gtk_launch.c` — a tiny static Linux-ABI launcher.  The kernel shell has no
  per-command environment, so this sets the documented env and `execve`s the
  GTK binary.  It deliberately does **not** override glibc malloc: the kernel
  `brk` cap below ld.so at `0xE00000` is the real fix.
* `wayland-fixture.patch` — test-only extensions to `user/wayland`:
  `wl_shm_pool.resize`, a minimal `wl_data_device_manager`, an XKB_V1 keymap
  file, late `ack_configure` handling, and `--no-seat`/`--no-input` flags.
  It is applied to a copy under `build/gtk/`; `user/wayland` is untouched.
* `fixtures/us.xkb` — a 64,756-byte `xkbcli compile-keymap --layout us`
  keymap.  It is generated from xkb-data (MIT); regenerate with
  `xkbcli compile-keymap --layout us > tests/gtk/fixtures/us.xkb`.
* `probes/` — small diagnostics used to isolate the blockers:
  `brk_probe.c` (kernel brk/ld.so collision), `xkb_probe.c`,
  `gmodule_probe.c`, `gtk_gmodule_probe.c`, `dlsym_probe.c`, `glog_probe.c`.

## Run

```sh
make test-gtk
# or, independently:
python3 tests/gtk/gtk_test.py --mode host
python3 tests/gtk/gtk_test.py --mode bios
python3 tests/gtk/gtk_test.py --mode uefi
```

`make test-gtk` stages the host GTK closure, fonts, xkb-data and gconv modules
into a copy of `build/ferrumfs.img`, builds BIOS and UEFI disks, and runs QEMU
sequentially.  It verifies QMP scanout pixels for both GTK versions.  It also
starts the **shipped** `build/diskbin/wayland` on a separate headless boot and
asserts the two expected blockers:

```text
WAYLAND-ERROR ... "pool resize beyond mapping"
Gdk-WARNING: The Wayland compositor does not provide one or more of the required interfaces
```

Those blockers are failures of the shipped compositor, not of the GTK client;
the test passes only when they are reproduced *and* the fixture GTK windows
render with correct pixels.

## Not claimed

This is not Weston/Sway/GNOME/KDE/Hyprland parity, not X11, not D-Bus/portal,
not EGL/GBM/GL, not WebKitGTK and not a Firefox window.  See `docs/GTK.md`.
