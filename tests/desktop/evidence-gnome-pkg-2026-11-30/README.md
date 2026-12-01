# Installable GNOME package evidence — 2026-11-30/12-01

Status: **partial**.  The package installs, the installed database survives
reboot, the session descriptor is listed, and the real GNOME Shell starts.
A foreground installed-image run maps an 800x600 GNOME window at (100,116)
and captures a QMP frame with the top bar and clock.  The background
frame-clock warning loop was traced to the kernel timerfd re-arm gap
(`timerfd-probe.log`); the final package disables that one Clutter timerfd.
A corrected-patch background QMP frame, the full `pkg verify`, and the final
fresh-install transaction are still pending.

## Artifact

Final package built from this branch (not reinstalled in a full transaction):

- `ferrum-gnome-46.2-x86_64.fpkg`, 2665 files, 243,998,995 bytes,
  installed_size 243,818,166
- SHA-256 `834510bee929d4ea67f70eb62ccb39332d98dbb4b9556ae50942f1239ed800d9`
- includes a committed 1280x800 JPEG fallback as
  `usr/share/backgrounds/gnome/adwaita-l.jpg` and `adwaita-d.jpg`
  (the earlier 3840x2160 PNG made GdkPixbuf decode 8.3 MP under TCG)
- disables `timerfd_create()` in Clutter's frame clock
  (`libmutter-clutter-14.so.0`, offset `0x61020`)
- `package.sha256` records the file.

The installed image used for the session run was the earlier 2663-file
package (it carried the patched libmutter/session files plus the fixed `/bin`
binaries); its `pkg` database is in `installed-db.txt`.  It does not contain
the final 1280x800 wallpaper or the corrected Clutter timerfd patch, so its
foreground frame has `wallpaper=0` and is not evidence for the final frame.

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
- `timerfd-probe.log`: host-Linux versus FerrumOS timerfd readiness output
  and the exact kernel/Clutter call-site analysis.
- `installed-db.txt`, `package.sha256`, `kernel.sha256`.

The corrected-patch diagnostic image (`diag-fix2.img`) was built from the
final Clutter/launcher/wallpaper files and booted twice on the loaded shared
host.  The 1536 MiB run was killed after GNOME Shell init and the 1024 MiB
attempt was killed after AHCI enumeration; neither produced a saved serial
or QMP frame.  No result from those runs is claimed.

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
top-bar frame is from the old 2663-file package and has no wallpaper; it is
not a claim that the final wallpaper-bearing frame or the full package gate
passed.  The 2026-11-28 KVM evidence in
`tests/desktop/evidence-gnome-2026-11-28/mapped/` is separate.
