# X11 / Xwayland runtime provenance

FerrumOS does not vendor or reimplement Xwayland.  The X11 M1 gate runs the
real Ubuntu 24.04 amd64 Xwayland 24.1.6 binary through the FerrumOS Linux
ABI, exactly as the Firefox gate runs the real Mozilla binary.  This directory
contains the pinned acquisition/staging scripts and the package licenses.

## Pinned packages

| Package | Version | SHA-256 |
|---|---|---|
| `xwayland_24.1.6-1_amd64.deb` | 24.1.6-1 (noble) | `fb8630653242ed3bf28b2659aa74cdbc54071baf2de7ffc85b298e0035f8d424` |
| `x11-apps_7.7+11build3_amd64.deb` | 7.7+11build3 (noble) | `e81cbe75a3e46797bba360205d0ecb45809959c0137b52fda47d321fc556149b` |
| `libxcvt0_0.1.2-1build1_amd64.deb` | 0.1.2-1build1 (noble) | `73215b31e1585e042aa2b9dc97cf4dfcfc6287fb0f6eca8bcab0b1f30a51c8e7` |
| `libxcb-damage0_1.15-1ubuntu2_amd64.deb` | 1.15-1ubuntu2 (noble) | `d028756c2a2059c7f034c5e39a4a121c3664ddd39ff69feca04d99329bcbdf7f` |

Source: `http://archive.ubuntu.com/ubuntu/pool/main/...` (noble-updates as of
the gate).  `fetch.sh` verifies every SHA-256 before extraction.

## Why 24.1.6

The older Ubuntu 23.2.6 Xwayland's `wl_shm` window-buffer copy stays zero in
the software (`-shm`) rootless path on this compositor, so a real X client's
window is not visible even though the X server's own `GetImage` contains the
pixels.  Xwayland 24.1.6's rootless software path copies correctly and renders
both `xeyes` and the in-tree Xlib probe.  This was measured, not assumed; the
23.2.6 attempt is recorded in the X11 milestone notes and is not shipped.

## Licenses

- Xwayland: MIT/X11 (X.Org).  See `licenses/xwayland.copyright` (from the
  Debian/Ubuntu package, which also lists the many bundled X server licenses).
- x11-apps (`xeyes`): MIT/X11 and per-app licenses.  See
  `licenses/x11-apps.copyright`.
- libxcvt: MIT.  See `licenses/libxcvt.copyright`.
- libxcb-damage: MIT.  See `licenses/libxcb-damage.copyright`.
- The host shared-library closure (`libX11`, `libxcb`, `libwayland-client`,
  `libXt`, `libXmu`, `libXi`, `libXext`, `libXrender`, `libXcomposite`,
  `libXau`, `libXdmcp`, `libSM`, `libICE`, `libxcb-*`, `libXfont2`,
  `libfontenc`, `libfreetype`, `libpng`, `libbrotli`, `libbz2`, `libz`,
  `libpixman`, `libdrm`, `libepoxy`, `libgbm`, `libdecor`, `libxshmfence`,
  `libgcrypt`, `libgpg-error`, `libtirpc`, `libgssapi_krb5`, `libkrb5`,
  `libk5crypto`, `libkrb5support`, `libcom_err`, `libkeyutils`, `libresolv`,
  `libexpat`, `libffi`, `libbsd`, `libmd`, `libuuid`, `libGL`, `libGLX`,
  `libGLdispatch`, `libm`, `libc`, `ld-linux`) comes from the Ubuntu 24.04
  packages on the build host.  Their copyright files remain in
  `/usr/share/doc/*/copyright` on the host and are not duplicated here.

## Build/run

```
bash compat/x11/fetch.sh          # one-time, network, verifies SHA-256
python3 tests/x11/x11_test.py --build-only
python3 compat/x11/stage.py       # copies the closure into compat/x11/stage
make test-x11                     # BIOS QEMU gate
```

`compat/x11/cache` and `compat/x11/stage` are gitignored; only the scripts,
pinned hashes and license texts are tracked.

## Boundary

This is a real Xwayland binary and real X clients, not an X11 protocol
reimplementation.  The compositor implements the `xwayland_shell_v1` surface
role, `wl_shm` buffer import, placement/focus/raise and the existing
`wl_seat`/`wl_data_device_manager` path.  It does **not** implement an XWM
that mirrors X11 window titles, properties or icons into xdg_toplevels;
rootless Xwayland delegates that to the compositor, and this M1 manages the
X surfaces directly.  There is no Xorg server, Xvfb, Xephyr, GLX/EGL/GBM,
DRI3, XTEST, XKB extension parity, multi-screen, or physical-hardware claim.
