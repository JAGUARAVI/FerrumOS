# GPU parity plus evidence (2026-12-02)

Host: Ubuntu 24.04, QEMU 8.2.2, no `/dev/kvm` (TCG), no physical GPU.
`vgem` provides `/dev/dri/renderD128`; QEMU uses `-display egl-headless` +
`virtio-gpu-gl-pci` (firmware VGA scanout for QMP), so the host
virglrenderer renderer is Mesa llvmpipe.  This is guest virgl over QEMU TCG,
not hardware.

Host setup:

```sh
tools/gpu-virgl-host.sh status
# qemu=qemu-system-x86_64 device=True egl-headless=True
# render_node=/dev/dri/renderD128 virgl_init=True
```

Focused gates run on BIOS (the GPU gates boot the BIOS kernel-only/GNOME
image):

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
export QEMU_SLOTS=1
export TEST_TMPDIR=/tmp/opencode/gpu-parity-plus

python3 tests/gpu/virgl_test.py            # PASS
python3 tests/gpu/virgl_test.py --egl-gbm  # PASS
FERRUM_GPU=require python3 tests/desktop/gnome_test.py --mode glx --gpu require
# ^ test-gl-clients: PASS
make verify                                # PASS 21/0
```

## test-virgl (BIOS) PASS

`test-virgl` runs the real Mesa `virtio_gpu_dri.so` through EGL/GBM, a
GLES2 shader draw and `TRANSFER_FROM_HOST_3D` readback, with the submit
counter advancing.  It also runs the unmodified host `mesa-utils-bin`
`eglinfo` through EGL surfaceless: EGL 1.5, Mesa 25.2.8, desktop GL 4.3,
GLES 3.2, both renderers `virgl (LLVMPIPE (LLVM 20.1.2, 256 bits))`.  A guest
softpipe/llvmpipe renderer is rejected.  Artifact:
`test-virgl-console.log`.

## test-egl-gbm (BIOS) PASS

The Mesa virgl EGL/GBM front buffer is registered with `ADDFB2` and bound to
scanout 0; live `GETFB`/`GETCRTC`/`GETPLANE` ids match, and QEMU's trace shows
`virtio_gpu_cmd_set_scanout`/`res_flush` for the guest-reported resource
`16385` (`0x4001`).  QMP still reports `no surface` for the GL-texture
scanout, so the gate records that blocker and does not substitute a copy.
Artifacts: `test-egl-gbm-console.log`, `egl-gbm-trace.log`.

## test-gl-clients (BIOS) PASS

The GNOME image stages Mesa's glvnd vendor `libGLX_mesa.so.0` (it was
previously missing, which made `glxinfo` report no RGB GLX visual/fbconfig
while Xwayland logged `GLX: Initialized glamor GL provider for screen 0`).
`gpu-exec` selects `__GLX_VENDOR_LIBRARY_NAME=mesa`.

* `glxinfo -B`: **PASS**, direct rendering `Yes`, `OpenGL renderer string:
  virgl (LLVMPIPE (LLVM 20.1.2, 256 bits))`, GLX server 1.4, 260 X visuals,
  500 server fbconfigs, 260 chosen RGB window fbconfigs.  `LD_DEBUG=libs`
  shows `calling init: .../libGLX_mesa` (vendor load count > 0).
* `glxgears -info`: **PASS**, real unmodified GLX client, 400x300 window,
  QMP frame with 9,072/30,000 sampled lit pixels (`glxgears-qmp.png`).  The
  first buffer is black; the gate waits for the first non-black
  compositor `WAYLAND-DRAW`.
* GTK3 and GTK4 `GtkGLArea`: **PASS** on the 2026-12-03 merged-main run,
  both `renderer=virgl`, 21,600/21,600 sampled green QMP pixels
  (`gtk3-gl-qmp.png`, `gtk4-gl-qmp.png`).  A TCG startup timeout is recorded
  as `GTK-GL-SKIP reason=startup-timeout`; it is never counted as a pass.

The transcript is `test-gl-clients-console.log`; the full serial log with
GLX visuals/fbconfigs and Wayland draws is `test-gl-clients-serial.log`.

## Non-claims

* Host vgem + virglrenderer + Mesa llvmpipe; no physical GPU.
* GNOME/Hyprland present through CPU `wl_shm` composition; this is GPU render
  plus CPU readback/composite, not dmabuf scanout or zero-copy.
* QEMU 8.2 cannot QMP-capture a GL-texture scanout; direct scanout is proven
  by KMS ids plus QEMU trace, not QMP pixels.
* No UEFI runtime GPU boot was run: the DRM/virgl gates boot the BIOS image
  by design.  `make verify` validates both BIOS and UEFI image structure
  (21 passed, 0 failed; `verify.log`).
