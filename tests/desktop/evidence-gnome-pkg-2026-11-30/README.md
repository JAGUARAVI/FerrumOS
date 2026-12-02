# Installable GNOME package evidence — final 2026-12-02

Status: **PASS** for the bounded installable-GNOME milestone.  A fresh BIOS
image with only the native base tools and the local `.fpkg` repository ran
the real guest `pkg` manager through all four transactions, rebooted, listed
the installed `gnome.desktop` descriptor, started the packaged GNOME 46
session through `ferrum-session`, painted the packaged wallpaper in the
mapped 800x600 toplevel (QMP), returned to the shell prompt, verified every
installed payload byte, and shut down cleanly.  Host `fsck.ffs2` and
`hostfs --check` pass on the resulting FFS2 partition.

This is a bounded nested GNOME Shell/Mutter session, not a GNOME OS, GDM,
full-desktop, GPU or physical-hardware claim.

## Final run (2026-12-02, TCG)

Command:

```
QEMU_SLOTS=1 python3 tests/desktop/gnome_pkg_test.py \
  --accel tcg --evidence /tmp/opencode/gnome-final2/evidence
```

The complete files are in `final-2026-12-02/`:

- `gnome-pkg-report.json`: machine-readable result (`result=PASS`,
  `mode=fresh-install`, `accel=tcg`).
- `gnome-pkg-serial.log`: full guest serial for the run.
- `gnome-pkg-test.log`: gate transcript.
- `gnome-pkg-session.png`: 1280x800 QMP scanout with the mapped GNOME stage
  at (100,116), the packaged red/purple wallpaper across the desktop, the
  GNOME top bar, clock and power control.
- `gnome-pkg-window.png`: the 800x600 GNOME window crop.
- `RUN.txt`, `installed-db.txt`, `package.sha256`, `kernel.sha256`.

Key observations:

- four installs exited 0: `ferrum-de-runtime-1`, `ferrum-de-runtime-2`,
  `ferrum-session`, `ferrum-gnome`;
- `pkg list` after install and after reboot reports
  `ferrum-gnome 46.2 files=2665 deps=3`, plus the three dependencies;
- `session list --all --verbose` lists
  `/disk/usr/share/wayland-sessions/gnome.desktop` as
  `SESSION id=gnome ... available=yes`;
- the packaged session reached `GNOME Shell started`, with no `JS ERROR`,
  no missing GResource and no `Execution of main.js threw exception`;
- QMP metrics: `bar_dark=9976`, `label_bright=319`, `wallpaper_red=99830`,
  `wallpaper=103420`, `wallpaper_fraction=0.8757`, `wallpaper_band=33186`
  after 19 captures / 41.8 s; the last `WAYLAND-DRAW` has
  `srcmid=#5b2242` (red-dominant);
- `pkg verify ferrum-gnome` returned
  `pkg: verify OK name=ferrum-gnome files=2665 bytes=243818166`,
  exit 0, in 649.4 s;
- `shutdown` ended QEMU and the host FFS2 check passed.

## Artifact

- `ferrum-gnome-46.2-x86_64.fpkg`: 2,665 files, 243,998,995 bytes,
  installed size 243,818,166 bytes.
- SHA-256 `54a67592533ba70823ac6dacab6110920a1d0f17c5029140204ba1f345b4b389`.
- The package ships the packaged 1280x800 wallpaper as
  `usr/share/backgrounds/gnome/adwaita-l.jpg` and `adwaita-d.jpg`.
- `usr/lib/gnome-shell/libshell-14.so` is 2,947,584 bytes, SHA-256
  `cf74f0a2ee17f07f01bd8bd958b4f82c0ba53aed2b48e63c3c9a2eb15915be52`.
  It keeps all 157 JS resources (including `ibusCandidatePopup.js`) and adds
  the in-place `Background._loadFile()` error fallback described below.
- `bin/gnome-launch` (727,048 bytes) publishes the staged `/usr` tree,
  writes the no-idle/no-lock GSettings keyfile and uses the package schema's
  default `picture-uri`; it does not force `SHELL_BACKGROUND_IMAGE`.

## Root cause found and fixed

Two separate issues blocked the deterministic wallpaper frame:

1. **GIO content-type query.** GNOME Shell's `Background._loadFile()` awaits
   `Gio.File.query_info('standard::content-type')` and treats an error as
   "no picture", leaving the desktop on the schema's primary colour
   (`#023c88`).  On FerrumOS that query fails with
   `G_IO_ERROR_INVALID_ARGUMENT` even though open/read and GdkPixbuf decode
   of the same path succeed.  `gnome_stage.py` now patches the error path in
   the JS bytes stored in `libshell-14.so` from `this._setLoaded(); return;`
   to `this._loadImage(file); return;` with a **same-length, in-place**
   replacement.  The gresource is not recompiled: an earlier recompile moved
   a resource boundary and made `ibusCandidatePopup.js` disappear at runtime
   (`ImportError` followed by `malloc(): unsorted double linked list
   corrupted`, exit 134).  The in-place patch keeps every resource entry and
   the shell starts cleanly.
2. **Overview at startup.** With no window to focus, GNOME starts in the
   overview; the rounded workspace preview also contains the wallpaper.  The
   gate clicks the nested stage once and sends two Escape presses, and the
   pixel assertion requires the red-dominant wallpaper to cover at least 60%
   of the stage below the top bar (`wallpaper_fraction >= 0.60`), so the
   overview preview cannot satisfy the gate.  The final frame is the desktop
   (fraction 0.8757), not the overview.

The session also runs with `GSETTINGS_BACKEND=keyfile` and
`XDG_CONFIG_HOME=/tmp/config`, carrying only
`org.gnome.desktop.session idle-delay=0` and
`org.gnome.desktop.screensaver lock-enabled=false` /
`idle-activation-enabled=false`.  The background itself comes from the
packaged schema default, not from a shell environment override.

## Historical runs

The directory also preserves the earlier partial runs:

- `fresh-install-2026-11-29.log` / `-report.json`: earlier fresh install
  that was stopped in `pkg verify`.
- `reboot-session.log` / `-report.json`: installed-image boot and descriptor
  listing before the deterministic gate.
- `foreground-session.log` / `foreground-session-report.json` and
  `qmp-topbar-1280x800.png` / `qmp-topbar-800x600.png`: 2026-12-01
  foreground diagnostic with the mapped top bar but `wallpaper=0`.
- `verify-64k-timeout.log` / `-report.json`: earlier verify timeouts.
- `x11-stage-patch-attempt.log`: an earlier scratch-image patch attempt.

The 2026-11-28 KVM mapped reference remains in
`tests/desktop/evidence-gnome-2026-11-28/mapped/` and is separate.

## Non-claims

No GNOME OS, GDM login, system bus, gsd/logind settings daemons, colord,
polkit, ibus, NetworkManager, inner Xwayland, portal, accessibility bus,
GPU/GBM hardware or physical-hardware claim.  The session is nested on the
native `wl_shm` compositor and the QEMU TCG test machine.  X11 is the
bounded Xwayland path only.
