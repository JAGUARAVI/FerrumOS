# Installable GNOME package evidence — 2026-11-30/12-01

Status: **partial**.  The package installs, the installed database survives
reboot, the session descriptor is listed, and the real GNOME Shell starts.
A foreground installed-image run maps an 800x600 GNOME window at (100,116)
and captures a QMP frame with the top bar and clock.  The normal background
session start still hits the Clutter frame-clock warning loop before
`WAYLAND-XAYLAND-SURFACE`, and the full `pkg verify` did not finish under TCG.

## Artifact

Final package built from this branch (not reinstalled in a full transaction):

- `ferrum-gnome-46.2-x86_64.fpkg`, 2665 files, 255,692,909 bytes,
  installed_size 255,512,080
- SHA-256 `04284337d95ad41d965c46ceb6f51a1a8081e60742e1a85e04d91c15d98f5693`
- includes the staged Ubuntu fallback background as
  `usr/share/backgrounds/gnome/adwaita-l.jpg` and `adwaita-d.jpg`
- `package.sha256` records the file.

The installed image used for the session run was the earlier 2663-file
package (it carried the same patched libmutter/session files plus the fixed
`/bin` binaries); its `pkg` database is in `installed-db.txt`.

## Kernel

The AF_UNIX listener/EPOLLET fix from main `49925655` is merged through
`4e642a66`.  The retest used the rebuilt kernel:

- 10,450,056 bytes, SHA-256
  `32daa7f627125b5d0f1745989bccc963b617e430811c307b72b4646b28eebf44`
- `kernel.sha256`

## Files

- `fresh-install-2026-11-29.log` / `-report.json`: the fresh-image run that
  performed `pkg repo add` and all four `pkg install` transactions.  It was
  stopped in `pkg verify`; no screenshots.
- `reboot-session.log` / `-report.json`: installed-image boot, four-package
  `pkg list`, session descriptor listing, and the background session start
  up to GNOME Shell init.
- `foreground-session.log` / `foreground-session-report.json`: 2026-12-01
  foreground diagnostic on the AF_UNIX-fixed kernel.  It records
  `WAYLAND-XWAYLAND-SURFACE`, `WAYLAND-MAP`, an 800x600 window at (100,116),
  `DBUSD-NAME request=org.gnome.Shell owner=:1.0 reply=1`, and QMP metrics
  `bar_dark=8708`, `label_bright=356`, `wallpaper=0`.  It intentionally stops
  after the QMP capture because a foreground session cannot accept the bus
  helper/prompt.
- `qmp-topbar-1280x800.png`: QMP scanout of the mapped GNOME window.
- `qmp-topbar-800x600.png`: crop of the GNOME window (top bar, Activities
  pill, clock, cursor).
- `qmp-serial.log`: full serial for the foreground run.
- `verify-64k-timeout.log` / `-report.json`: installed `pkg verify` with the
  64 KiB read path; no `pkg verify OK` within 3600 s.
- `x11-stage-patch-attempt.log`: an earlier scratch image with the correct
  nested-X11 `0x108699` setter patched to IDLE; it did not map in that run.
- `installed-db.txt`, `package.sha256`, `kernel.sha256`.

## Commands

Fresh install (2026-11-29):

```
QEMU_SLOTS=1 python3 tests/desktop/gnome_pkg_test.py --accel tcg
```

Installed-image foreground diagnostic (2026-12-01), using the prepared
installed tree with the fixed kernel and the corrected libmutter patch:

```
QEMU_SLOTS=1 TMPDIR=/tmp/opencode/gnome-pkg \
python3 tests/desktop/gnome_pkg_test.py \
  --image /tmp/opencode/gnome-pkg/diag-fixed.img --accel tcg --installed \
  --session-foreground \
  --kernel-sha256 32daa7f627125b5d0f1745989bccc963b617e430811c307b72b4646b28eebf44 \
  --kernel-size 10450056 --evidence /tmp/opencode/gnome-pkg/evidence-fg
```

## Non-claims

No GNOME OS/GDM login, system bus, gsd/logind, colord, polkit, ibus,
NetworkManager, inner Xwayland, GPU or physical-hardware claim.  The
top-bar frame is not a claim that the wallpaper-bearing desktop frame or the
full package gate passed.  The 2026-11-28 KVM evidence in
`tests/desktop/evidence-gnome-2026-11-28/mapped/` is separate.
