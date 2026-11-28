# EGL/GLES/GBM gate evidence (2026-11-28)

`make test-egl` on branch `gpu-full`, commit `e88e5665`, BIOS QEMU 8.2.2
(TCG, q35, virtio-gpu-pci, 1280x800), kernel built from the same tree.

* `make-test-egl.log` -- harness stdout: `RESULT: PASS` and the five
  KMS/compositor pixel checks.
* `egl-test.log` -- guest serial transcript: render-node UAPI/GEM/PRIME, EGL
  softpipe shader render with five exact offscreen pixels, GBM linear BO
  map, KMS dumb-buffer presentation, compositor `WAYLAND-MAP`, and the
  EGL -> `wl_shm` client with five exact compositor pixels.
* `egl-qmp.png` -- QMP screendump of the KMS-presented EGL frame
  (blue/white/red/green quadrants, magenta centre).
* `egl-wl.png` -- QMP screendump of the native compositor presenting the
  EGL -> `wl_shm` client at (16,48).

Non-claims: software Mesa softpipe only, no hardware GPU, no virgl 3D on
this 2D QEMU model, no GBM EGL platform, no GBM PRIME export of dumb
buffers, no dmabuf Wayland path.
