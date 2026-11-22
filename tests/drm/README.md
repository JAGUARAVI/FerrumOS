# DRM/KMS M1 test

```
make test-drm
```

`drm_probe.c` is a static glibc Linux binary using raw DRM UAPI ioctls and no
libdrm.  `drm_test.py` injects it into a copy of the FerrumFS image and boots:

1. q35 + `-vga none -device virtio-gpu-pci`: require `/dev/dri/card0`,
   validate VERSION/GET_CAP/resources/connector/CRTC/encoder, create a
   dumb buffer at the connector mode, mmap it `MAP_SHARED`, paint coloured
   quadrants, commit with SETCRTC + DIRTYFB, verify the QMP screendump pixels,
   reject event page flips, accept a synchronous flip, destroy the buffer and
   exit 0.
2. q35 + `-vga std`, no virtio-gpu: `/dev/dri/card0` must be absent with
   `ENOENT`, and the native VBE console screenshot must still contain text.

Evidence is written to `build/drm-virtio.{ppm,png}`,
`build/drm-fallback.{ppm,png}` and `build/drm-test.log`.  See
`docs/DRM_KMS.md` for the implemented ioctl set and explicit non-goals.
