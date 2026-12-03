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
| `x11-xkb-utils_7.7+8build2_amd64.deb` | 7.7+8build2 (noble) | `69df4191e165f8b89d067f6234fcce89a4923d27d1e66dd92e6d63d6da93cdb0` |
| `xkb-data_2.41-2ubuntu1.1_all.deb` | 2.41-2ubuntu1.1 (noble) | `e99f2a0b4c56cdf35dec489e56b6a8418826cab8ce6306ec6d0bd98e2cd0014a` |
| `dash_0.5.12-6ubuntu5_amd64.deb` | 0.5.12-6ubuntu5 (noble) | `e97728d8deaa51300255f0572bbd68b9549e0894a184c056dc420fc4e0ba0781` |
| `x11-utils_7.7+6build2_amd64.deb` | 7.7+6build2 (noble) | `ffcc681f98ad4bd1857456f09c5464b5bdcb95a1162582899b2d93abaf361c74` |
| `x11-xserver-utils_7.7+10build2_amd64.deb` | 7.7+10build2 (noble) | `ed933dc434b230239073640278f6eada663e6321e831f1f487743f8bf0558356` |
| `xinput_1.6.4-1build1_amd64.deb` | 1.6.4-1build1 (noble) | `9bdea92f6f257982a7c0c06fa0b2b40e15ab53350445bb830e7991f65a2a2512` |
| `xterm_390-1ubuntu3_amd64.deb` | 390-1ubuntu3 (noble universe) | `3541b6956d6c4be71db7b66ec91985bd5eb128fb130e806f1c879f9d94a97c72` |
| `mesa-utils-bin_9.0.0-2_amd64.deb` | 9.0.0-2 (noble universe) | `d64539eb18416708948d7857506946a024637e4c6147d91a28a42868e038cb00` |
| `xbitmaps_1.1.1-2.2_all.deb` | 1.1.1-2.2 (noble) | `be00b7ea28e33a6e8342ddc0608dd32d9c255a329b57fb7589c650fecd5fe58c` |
| `xfonts-base_1.0.5+nmu1_all.deb` | 1.0.5+nmu1 (noble) | `5fbb9f9e954cdde7a5c1b1c3b6c1fe3b4bf4a3aedc952b7b9745afe5dd9dc1eb` |

Source: `http://archive.ubuntu.com/ubuntu/pool/main/...` (noble-updates as of
the gate).  `fetch.sh` verifies every SHA-256 before extraction.  The pool
directory is the source package name, which is not always the binary package
name: `xkb-data` is published under `x/xkeyboard-config/`, not `x/xkb-data/`.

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
- x11-xkb-utils (`xkbcomp`): MIT/X11 and per-app licenses.  See
  `licenses/x11-xkb-utils.copyright`.
- xkb-data: MIT and per-layout licenses.  See `licenses/xkb-data.copyright`.
- dash: BSD-style.  See `licenses/dash.copyright`.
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
make x11-artifacts                # one-time: fetch, build fixtures, stage
make test-x11                     # BIOS QEMU gate
```

`make x11-artifacts` is self-contained on a cold checkout.  It builds
`build/diskbin/wayland`, then runs `fetch.sh` (download, SHA-256 verify,
extract) before `tests/x11/x11_test.py --build-only`.  The order matters:
`--build-only` refuses to stage when `compat/x11/cache/root` is absent, so the
fetch cannot follow it.  The target needs `curl`, `dpkg-deb`, host `xkbcomp`,
`gcc` and the libX11/libXcomposite development headers.

`make test-x11` reuses the acquired closure and performs no network I/O.
Remove `compat/x11/cache` and `compat/x11/stage` to force a fresh acquisition.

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
