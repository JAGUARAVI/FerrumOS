# Desktop session / DE gate

`de_session_test.py` is the `make test-de` gate.  It boots a BIOS q35 guest
with virtio-gpu and a virtio-tablet, installs the `.fpkg` desktop packages with
the guest `pkg` manager, lists sessions through `/bin/session`, starts Sway
1.9 (wlroots 0.17, Linux ABI, nested Wayland backend, pixman renderer), runs a
real GTK3 session client inside it, injects a QMP pointer click and keyboard
events, and checks the resulting red/yellow/white QMP pixels.  GNOME and
Hyprland packages are installed as honest unavailable descriptors and their
gap documents are read and asserted.

Host requirements (the same class as `make test-gtk`):

```
sudo apt install build-essential pkg-config libgtk-3-dev libgtk-3-0 \
    sway xkb-data python3
```

`sway` is the real Ubuntu/Debian Sway 1.9 package; its runtime closure is
copied into `ferrum-sway-*.fpkg`.  The guest does not use the host's kernel,
X11 or DRM stack: Sway runs as a FerrumOS Linux-ABI task and renders through
`wl_shm` into the native compositor.

The optional Weston build is not part of this gate.  The Sway package is the
third-party compositor proof; the native `ferrum-desktop` session remains the
first-party desktop.

Run:

```
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
make test-de
```

The gate is intentionally slow because `pkg install ferrum-sway` validates and
writes the full 25 MiB Sway + 32 MiB GTK3 closures through FFS2 under TCG.
