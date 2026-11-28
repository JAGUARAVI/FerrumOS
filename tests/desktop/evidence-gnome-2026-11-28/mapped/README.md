# GNOME Shell 46 mapped and painted on FerrumOS (2026-11-28, KVM)

This directory records the follow-up to the partial run in the parent
directory: a real Ubuntu GNOME Shell 46.0 / mutter 46.2 / GJS 1.80.2 session
as a nested Wayland compositor on the FerrumOS native `wl_shm` compositor.

## Serial evidence

```
WAYLAND-XWAYLAND-SURFACE client=0 id=22 surface=21 x=100 y=116
WAYLAND-XWAYLAND-SERIAL client=0 id=22 surface=21 serial=0x0000000000000002
WAYLAND-MAP client=0 surface=21 x=100 y=116 w=800 h=600 scale=1
GNOME Shell-Message: ... GNOME Shell started at Sat Nov 28 2026 ...
```

The run logged **zero** `Clutter-WARNING` lines.

## Pixels

`fullscreen.png` is the 1280x800 QMP scanout; `gnome-window.png` is the
mapped 800x600 window at (100,116). It shows the GNOME top bar with the
Activities pill, the centered clock, a GNOME notification ("Logged in as a
privileged user"), the app-grid button, a cursor, and the blue GNOME
wallpaper.

Gate metrics on the window rectangle (computed with the gate's thresholds):

| check | pixels | threshold |
|---|---|---|
| dark top bar (`r,g,b < 60`) | 8711 | >= 1000 |
| bright Activities text (`r,g,b > 200`) | 363 | >= 40 |
| wallpaper below the bar (`any > 60`) | 25895 | >= 1000 |

Top scanout colors: `(24,32,40):16200`, `(32,40,48):16200`,
`(2,60,136):12685`, `(40,40,40):10600`, `(71,71,71):2760`,
`(56,80,104):1600`.

## Run

Host `jaguar` (16 vCPUs, `/dev/kvm`, QEMU 11.1.2), guest
`-M q35 -cpu max -m 1536 -smp 1`, virtio-gpu, image kernel SHA-256
`530a7e757aa27769cf346a425a4ebad921f3544d58dc4e0dd135395839c44ca5`.

Sequence: native session bus, native `wayland-native` compositor, Xwayland
24.1.6 (`-shm -rootless -xkbdir /disk/share/xkb ...`), `x11-wm`, `eglprobe`,
then `gnome-shell --nested --wayland --no-x11` through `gnome-launch`.

The live run's serial timestamps include a 120 s gdbus-marker timeout before
the compositor; the shell itself mapped about 40 s after launch.

## What made it work

- Kernel SysV SHM: allow `shmat` after `IPC_RMID` while an attachment
  remains (Linux parity). Mesa swrast marks its segment `IPC_RMID` right
  after `shmat` and later hands the shmid to Xwayland; FerrumOS returned
  `EIDRM`, Mesa skipped its `PutImage` fallback, and the stage got no pixels
  or damage. Regression: `tests/linux/sysv_ipc_probe.c`.
- Stage `libgweather-4/Locations.bin` and iso-codes (the date menu asserts
  without the former).
- Mesa softpipe + `/disk/lib/dri` (the staged libLLVM is a stub).
- `DBUS_SYSTEM_BUS_ADDRESS` points at the test session broker (the
  end-session dialog connects to the system bus during UI init).
- `--no-x11`: no unused inner Xwayland.
- Staged Ubuntu 46.2 libmutter patch: the X11 stage's `redraw_view` result is
  `PENDING_PRESENTED` and a bare X11 WM never sends presentation feedback;
  Clutter then dispatches its frame clock in a warning loop. The stager
  reports IDLE instead (byte-verified offset `0x1a6467`).

## Host gate attempt

The full `gnome_test.py --mode nested` run on the same KVM image reached the
EGL probe and then the host OOM-killed the QEMU (other guests + RAM-backed
`/tmp`); a local TCG attempt was likewise killed after Xwayland connect. The
mapped/painted evidence above is from the equivalent live run, not a claimed
full gate pass. The gate now runs `eglprobe` before the shell (an earlier EGL
client is required on these hosts) and no longer runs the inline SHM probe,
which perturbed Xwayland's rootless state before the shell.

### Reproducibility follow-up (same day, jaguar KVM)

Repeated full-gate runs on this image (including a run with the image on
`/dev/shm`, no snapshot overlay, and the `/disk` copy of `libmutter-14.so.0`
verified byte-identical to the stager's patched file) reached `EGLPROBE-DONE`
and then the shell entered the Clutter frame-clock warning loop:

```
(gnome-shell:7): Clutter-WARNING **: ... clutter-frame-clock.c:1146:
clutter_frame_clock_dispatch: code should not be reached
```

One 10-minute live probe logged 327,548 such warnings and no `WAYLAND-MAP`.
The warning is the frame-clock state-machine guard at dispatch entry, not the
frame-result switch. The one-site `libmutter` patch is therefore not the
complete fix: the binary still contains a `PENDING_PRESENTED` setter
(`mov $1,%esi`) at offset `0x1a657c`, and a scratch image patching both
`0x1a6467` and `0x1a657c` still looped. The mapped frame above is a real run,
but the automated gate is not yet deterministic. The smallest next step is to
supply real host-side `_NET_WM_FRAME_DRAWN`/presentation feedback from the X11
WM (or fix the frame-clock scheduling state) rather than patching the frame
result. No full gate pass is claimed.

## Non-claims

This is a nested development session. There is no `gnome-session`, system
bus, gsd/logind, colord, polkit, ibus, NetworkManager or GPU acceleration;
GNOME logs ServiceUnknown warnings for those absent services. Softpipe is
CPU-bound. No Firefox/Zen, physical-hardware, input-parity or
GNOME-Shell-network claim is made.
