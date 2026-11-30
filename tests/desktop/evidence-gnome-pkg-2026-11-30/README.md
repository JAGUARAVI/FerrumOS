# Installable GNOME package gate evidence — 2026-11-30

Status: **partial / FAIL for a full gate**.  The package installs, the
installed database survives reboot, the session descriptor is listed, and
`ferrum-session --session gnome` starts the bus, Xwayland, WM, EGL probe and
the real GNOME Shell, which owns `org.gnome.Shell`.  The nested shell did not
map an Xwayland surface within 1800 s, so there is no package-session QMP
frame.  The full 243 MiB `pkg verify` did not finish within 3600 s under TCG.

## Artifact

`ferrum-gnome-46.2-x86_64.fpkg`

- 2663 files, 243,945,117 bytes, installed_size 243,764,410
- SHA-256 `2f01c7b9d5dbe625f4f793f059f86316a173cbaa70b16a7718ee0dab9b3c11ba`
- `.fpkg` v2; deps `ferrum-de-runtime-1`, `ferrum-de-runtime-2`,
  `ferrum-session`
- `package.sha256` records the file hash/size.

## Files

- `fresh-install-2026-11-29.log` / `-report.json`: the fresh-image run that
  performed `pkg repo add` and all four `pkg install` transactions.  It was
  stopped in `pkg verify`; no screenshots.
- `reboot-session.log`: stdout of the 2026-11-30 installed-image run.  Shows
  `pkg list` returning the four packages, `session list` returning the
  installed `gnome.desktop` as available, and the session starting through
  `GNOME-SESSION-SHELL`.  The serial tail records
  `Running GNOME Shell`, `DBUSD-NAME request=org.gnome.Shell owner=:1.0
  reply=1` and `Using Wayland display name 'wayland-gnome'`, then fails with
  `missing b'WAYLAND-XWAYLAND-SURFACE'` after the 1800 s window.
- `reboot-session-report.json`: harness report, `mode=installed`,
  `installed_files=2663`, `result=FAIL`.
- `verify-64k-timeout.log` / `-report.json`: installed-image
  `pkg verify ferrum-gnome` with the 64 KiB read path and a 3600 s timeout;
  no `pkg verify OK` was produced.
- `installed-db.txt`: package records from `/var/lib/pkg/installed.db`
  (`ferrum-gnome 46.2 2663 155 3 ...`).
- `x11-stage-patch-attempt.log`: diagnostic scratch image with the real
  nested-X11 `meta_stage_x11_redraw_view` `PENDING_PRESENTED` setter at file
  offset `0x108699` changed to IDLE.  It also did not reach a mapped surface;
  the guest exited after shell init.  This is not a gate pass and the shipped
  package was not rebuilt.

## Commands

Fresh install (2026-11-29):

```
QEMU_SLOTS=1 python3 tests/desktop/gnome_pkg_test.py --accel tcg
```

Installed-image reboot + session (2026-11-30), using a copy of the run-4
installed image with the rebuilt `/bin/pkg`:

```
QEMU_SLOTS=1 TMPDIR=/tmp/opencode/gnome-pkg \
python3 tests/desktop/gnome_pkg_test.py \
  --image /tmp/opencode/gnome-pkg/reboot.img --accel tcg --installed \
  --kernel-sha256 b878a3e37c87ea39d5c3a940ca74b1667ae791aaf9083a1c0cdd1bc54457beea \
  --kernel-size 13209368 --evidence /tmp/opencode/gnome-pkg/evidence-final-session2
```

Timed verify (2026-11-30):

```
QEMU_SLOTS=1 TMPDIR=/tmp/opencode/gnome-pkg \
python3 tests/desktop/gnome_pkg_test.py \
  --image /tmp/opencode/gnome-pkg/reboot.img --accel tcg --installed --verify \
  --kernel-sha256 b878a3e37c87ea39d5c3a940ca74b1667ae791aaf9083a1c0cdd1bc54457beea \
  --kernel-size 13209368 --evidence /tmp/opencode/gnome-pkg/evidence-final
```

## Non-claims

No GNOME OS/GDM login, system bus, gsd/logind, colord, polkit, ibus,
NetworkManager, inner Xwayland, GPU or physical-hardware claim.  The mapped
KVM evidence in `tests/desktop/evidence-gnome-2026-11-28/mapped/` is a
separate development run and is not a full package gate.
