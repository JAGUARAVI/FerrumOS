# DRM/KMS M1 test

```
make test-drm
```

`drm_probe.c` is a static glibc Linux binary using raw DRM UAPI ioctls and no
libdrm.  `drm_auth_probe.c` is a second static binary for the primary-node
master/auth, client-cap, plane and property surface.

`drm_test.py` injects both into a copy of the FFS2 image and boots:

1. q35 + `-vga none -device virtio-gpu-pci`: require `/dev/dri/card0`,
   validate VERSION/GET_CAP/resources/connector/CRTC/encoder, create a
   dumb buffer at the connector mode, mmap it `MAP_SHARED`, paint coloured
   quadrants, commit with SETCRTC + DIRTYFB, verify the QMP screendump pixels,
   reject event page flips, accept a synchronous flip, destroy the buffer and
   exit 0.  Then run `/bin/drmauthprobe`, which covers:
   * `GET_UNIQUE`, distinct `GET_MAGIC` values, master-only `AUTH_MAGIC`,
     exclusive `SET_MASTER`, `DROP_MASTER` errno and idempotence;
   * master release on close and on child-process death (fork);
   * non-master `SETCRTC`/`DIRTYFB`/`PAGE_FLIP` `EACCES` while master is held;
   * render-node `EACCES` for master/auth/unique/client-cap/planes/properties
     and KMS;
   * honest `GET_CAP` values (vblank/timestamp/atomic/modifier caps are 0),
     `SET_CLIENT_CAP(UNIVERSAL_PLANES)` accepted and
     `ATOMIC`/`STEREO_3D`/`ASPECT_RATIO` rejected with `EOPNOTSUPP`;
   * one XRGB8888 primary plane, its immutable `type` property and the
     `GETPROPBLOB` no-blob `ENOENT` contract.
2. q35 + `-vga std`, no virtio-gpu: `/dev/dri/card0` must be absent with
   `ENOENT`, and the native VBE console screenshot must still contain text.

Evidence is written to `build/drm-virtio.{ppm,png}`,
`build/drm-fallback.{ppm,png}` and `build/drm-test.log`.  See
`docs/GRAPHICS.md` for the implemented ioctl set, exact errno contract and
explicit non-goals (no atomic, no vblank events, no GBM/EGL).
