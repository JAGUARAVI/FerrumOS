# GPU parity plus evidence (2026-12-02)

Host: Ubuntu 24.04, QEMU 8.2.2, no `/dev/kvm` (TCG), no physical GPU.
`vgem` provides `/dev/dri/renderD128`; QEMU uses `-display egl-headless` +
`virtio-gpu-gl-pci`, so the host virglrenderer renderer is Mesa llvmpipe.
This is guest virgl over QEMU TCG, not hardware.

Host setup:

```sh
tools/gpu-virgl-host.sh status
# qemu=qemu-system-x86_64 device=True egl-headless=True
# render_node=/dev/dri/renderD128 virgl_init=True
```

Focused gates run on BIOS (the GPU gates use a BIOS kernel-only image):

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
export QEMU_SLOTS=1
export TEST_TMPDIR=/tmp/opencode/gpu-parity-plus

python3 tests/gpu/virgl_test.py            # PASS
python3 tests/gpu/virgl_test.py --egl-gbm  # PASS
```

`test-virgl` now also runs the unmodified host `mesa-utils-bin` `eglinfo`
through EGL surfaceless.  It reports EGL 1.5, Mesa 25.2.8, desktop GL 4.3,
GLES 3.2 and `virgl (LLVMPIPE (LLVM 20.1.2, 256 bits))`; the gate rejects a
guest softpipe/llvmpipe renderer.  `test-egl-gbm` still binds the Mesa EGL/GBM
front buffer to scanout 0 (`ADD FB2`) and proves the same host resource id in
QEMU's `virtio_gpu_cmd_set_scanout`/`res_flush` trace; QMP still reports
`no surface` for a GL-texture scanout.

## Remaining blocker: Xwayland GLX

The real-client GNOME lane found a blocker, recorded in
`gnome-gl-clients-blocked.log`:

* `eglinfo` (EGL surfaceless) and `es2_info` (EGL/X11) both PASS with
  `renderer=virgl` (GL_RENDERER `virgl (LLVMPIPE ...)`).
* Xwayland logs `GLX: Initialized glamor GL provider for screen 0`, but
  `glxinfo -B` reports `Error: couldn't find RGB GLX visual or fbconfig`.
* The image originally missed Mesa's glvnd vendor library
  `libGLX_mesa.so.0`; `tests/desktop/gnome_stage.py` now stages it and
  `tests/gpu/gpu_exec.c` selects `__GLX_VENDOR_LIBRARY_NAME=mesa`.  A pass
  with that fix is **not** recorded here, so GLX, `glxgears` QMP pixels and
  GTK3/GTK4 GtkGLArea are not claimed.

No UEFI GPU boot was run: the DRM/virgl gates boot the BIOS kernel-only
image by design.  `make verify` was rerun on this build: 21 passed, 0 failed
(BIOS + UEFI image structure, stage2, ESP and FFS2 extents; `verify.log`).
