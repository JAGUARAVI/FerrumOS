# EGL Wayland driver-selection fix evidence (2026-12-02)

Branch `egl-fix`, based on main `5ea61ec8`; the gate ran on the durable
worktree `/home/ubuntu/ferrum-worktrees/egl`.

## Command

```sh
QEMU_SLOTS=1 TEST_TMPDIR=/tmp/opencode/egl-fix make test-egl
```

## Result

`RESULT: PASS` (exit 0), BIOS + virtio-gpu, TCG.

* `egl_probe`: EGL 1.5 surfaceless/GLES2 softpipe render, five exact
  offscreen pixels, GBM linear BO, KMS dumb-buffer presentation.
* QMP KMS screendump 1280x800 at 480,280: blue/white/red/green quadrants
  and magenta centre all exact.
* Native compositor on `card0` 1280x800.
* `egl-wl-client`: `EGL-WL-STAGE post-initialize` at 62582 ms (first EGL
  screen, no `libEGL warning` in the client transcript), GL
  `renderer=softpipe`, shm pixels `TL=ff0000 TR=ffffff BL=0000ff
  BR=00ff00 C=ff00ff`, `EGL-WL-PRESENT`, `EGL-WL-DONE`.
* QMP Wayland screendump 1280x800, surface 16,48 320x240: all five
  quadrant pixels exact.  `egl-wl.png` and `egl-qmp.png` are
  byte-identical to `evidence-2026-11-28/` (same SHA-256), so the pixels
  are the same deterministic shader pattern.

## Root cause / fix

The guest's completed PCI/sysfs surface lets Mesa's surfaceless EGL probe
resolve `renderD128` to `virtio_gpu`.  On the 2D QEMU model
(`VIRTGPU_PARAM_3D_FEATURES=0`) the virgl driver cannot create a screen,
so the unforced client printed

```
libEGL warning: egl: failed to create dri2 screen
libEGL warning: DRI2: failed to create screen
```

and only then fell back to `kms_swrast`.  That two-driver path (two 15 MiB
FFS2 driver loads plus a failed screen) is what filled the client's old
300 s window on a loaded TCG host; the probe already allowed 900 s for
the same Mesa closure.  The client now sets `LIBGL_ALWAYS_SOFTWARE=1`, so
the first surfaceless screen is the `kms_swrast`/softpipe screen, and the
gate rejects a client transcript that contains `libEGL warning`, lacks
`EGL-WL-STAGE post-initialize`, or prints `EGL-WL-CRASH`.  The client
read timeout is 900 s, matching the probe.

`MESA_LOADER_DRIVER_OVERRIDE=swrast` was tried and rejected: with a render
node enumerated, Mesa 25.2's surfaceless platform combines the DRM device
with the null-winsys software screen and SIGSEGVs in the guest
(`EGL-WL-CRASH signal=11`).  The forced `kms_swrast` screen is the working
software path.

## Sibling gates

`make test-egl-gbm` and `make test-virgl` print
`VIRGL-SKIP reason=no /dev/dri/renderD* render node` on this host (only
`card0` is exposed), exit 0, and make no pass claim.  They share no code
with the changed client, and `stage_mesa.py` was not touched.

## Non-claims

Software softpipe through the Linux ABI; no hardware GPU, virgl 3D,
llvmpipe/JIT, dmabuf Wayland path, or physical-hardware validation.
