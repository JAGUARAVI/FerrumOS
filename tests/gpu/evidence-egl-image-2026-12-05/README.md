# EGLImage / dma-buf interop evidence (2026-12-05)

Branch `egl-full`, based on main `742a8929`; worktree
`/home/ubuntu/ferrum-worktrees/egl-full`.

Host: Ubuntu 24.04, QEMU 8.2.2, **no `/dev/kvm` (TCG)**, no physical GPU.
`vgem` provides `/dev/dri/renderD128`; QEMU runs `-display egl-headless
-device virtio-gpu-gl-pci`, so the host renderer inside virglrenderer is Mesa
llvmpipe.  Host verification:

```sh
tools/gpu-virgl-host.sh status
# qemu=qemu-system-x86_64 device=True egl-headless=True \
#   render_node=/dev/dri/renderD128 virgl_init=True   reason: none
```

Every command below used `QEMU_SLOTS=1 TEST_TMPDIR=/tmp/opencode/egl-full`,
one QEMU at a time, on the BIOS kernel-only/virtio-gpu image.

## Gates

| Gate | Command | Exit | Result |
|---|---|---|---|
| `test-egl` | `make test-egl` | 0 | PASS (softpipe, QMP pixels) |
| `test-virgl` | `FERRUM_GPU=require make test-virgl` | 0 | PASS (virgl) |
| `test-egl-gbm` | `FERRUM_GPU=require make test-egl-gbm` | 0 | PASS (virgl, trace) |
| `test-egl-image` | `FERRUM_GPU=require make test-egl-image` | 0 | PASS (virgl) |
| `test-dmabuf` | `FERRUM_GPU=require make test-dmabuf` | 0 | PASS (no regression) |
| `test-gl-clients` | `make test-gl-clients` | 2 | FAIL — see below |

`test-egl` is the **softpipe** gate (`renderer=softpipe`, QMP pixels at
500,300 blue / 780,300 white / 500,500 red / 780,500 green / 640,400 magenta
and the same five in the Wayland `wl_shm` surface).  It is never called a
virgl pass.

`test-virgl` reports `PASS Mesa virgl renderer, shader draw and host
readback`, submit counter `0 -> 3`, and the unmodified `eglinfo` client
selecting `virgl (LLVMPIPE (LLVM 20.1.2, 256 bits))` for both GL and GLES.

`test-egl-gbm` binds virgl resource `16385` to scanout 0: QEMU trace 166
events, 2 `set_scanout`, 72 `res_flush`, submitted by the virgl client.
QEMU 8.2 still answers QMP `screendump` with `no surface` for a GL-texture
scanout; that exact error is recorded, not replaced by a pixel claim.

`test-dmabuf` is the regression check for the backing-size change: an
independent GBM/EGL client exports two virgl frames with `gbm_bo_get_fd`,
the compositor imports them through `PRIME_FD_TO_HANDLE`, `ADDFB2` and
scanout 0, and QEMU's trace shows resources `0x4001`/`0x4005` with no
host->guest transfer.

`test-egl-image` is the new gate (`tests/gpu/egl_image_probe.c`).  On this
run (`test-egl-image-serial.log`) it proves, on the **virgl** renderer:

* `EGL_PLATFORM_SURFACELESS_MESA` display, EGL 1.5, and the extension set
  `EGL_KHR_image_base`, `EGL_KHR_gl_texture_2D_image`,
  `EGL_MESA_image_dma_buf_export`, `EGL_EXT_image_dma_buf_import`,
  `EGL_EXT_image_dma_buf_import_modifiers`, `EGL_KHR_fence_sync`,
  `EGL_KHR_surfaceless_context`.
* Render target texture -> `eglCreateImageKHR(EGL_GL_TEXTURE_2D_KHR)` ->
  `eglExportDMABUFImageMESA`: `fourcc=0x34324241 nplanes=1 modifier=0x0
  stride=1024 offset=0`, `fstat size=262144`.
* The exported fd mapped by a CPU reader contains the rendered pixels
  (`EGLIMG-DMABUF-MMAP-FRESH-BGRA OK`); a second render through the same
  EGLImage is visible on a re-map (`EGLIMG-DMABUF-FRAME2-FRESH OK`), i.e. no
  stale frames across reads.
* The exported fd re-imported with `EGL_EXT_image_dma_buf_import` (real
  fourcc/stride/offset/modifier attributes) round-trips
  (`EGLIMG-IMPORT-ROUNDTRIP OK`), binds with
  `glEGLImageTargetTexture2DOES`, and samples the exact five-colour pattern
  into a *separate* FBO.
* Two GLES2 contexts across two surfaces, switched six times
  (`EGLIMG-MULTI-CONTEXT-MAKECURRENT OK`), with the first surface's pixels
  unchanged afterwards (`EGLIMG-CONTEXT-ISOLATION OK`).
* A real GLES3 context (`client_version=3`): `glGenVertexArrays`,
  `glBindVertexArray`, `glTexStorage2D`, `glVertexAttribIPointer`,
  `glVertexAttribDivisor`, `glDrawArraysInstanced` all resolved through
  `eglGetProcAddress`, an instanced draw with a per-draw attribute, and the
  exact drawn pixel `rgba=255,128,0` (the clear was `64,128,191`).
* `EGL_PLATFORM_GBM_KHR` display, GBM window surface, `eglSwapInterval(dpy,1)`
  accepted (`EGLIMG-GBM-SWAP-INTERVAL-1 OK`), `eglSwapBuffersWithDamageKHR`
  accepted (`EGLIMG-SWAP-WITH-DAMAGE OK`), `eglSwapBuffers` accepted, and the
  GBM front buffer read back with all five colours
  (`EGLIMG-GBM-FRONT layout=bgra-top-down OK`).
* EGL fence sync satisfied: `EGLIMG-FENCE client_wait=0x30f6 SATISFIED`.

Recorded limits on this platform: Mesa's `EGL_DRM` (GBM) platform does not
advertise `EGL_KHR_swap_buffers_with_damage` (`EGLIMG-GBM-EXT ... absent`)
and answers neither `EGL_MIN/MAX_SWAP_INTERVAL`; the probe prints those
results rather than assuming a range.  `test-egl-image` accepts an explicit
rejection or absence, never a silent pass.

## Kernel bug this gate found and fixed

`virtgpu_backing_size()` trusted `drm_virtgpu_resource_create.size`
unconditionally.  Ubuntu Mesa's virgl winsys passes `stride * block size`
(one row) for a wrapped GBM/EGLImage texture, so an EGLImage export of a
256x256 RGBA texture produced a **1-byte** GEM object; `PRIME_HANDLE_TO_FD`
then exported a 1-byte dma-buf and every import/mmap failed `EINVAL`
(`fstat size=1`).  The kernel now sizes every non-`PIPE_BUFFER` backing by
`max(caller size, stride*height*depth*layers*levels)`, the layer-stride
formula Mesa's own `virgl_resource_layout` uses; a byte buffer still honours
the caller's exact size.  After the fix: `fstat size=262144`, the dma-buf
maps, and the imported EGLImage samples the pattern.

## `test-gl-clients` status (not green on this host, not a renderer failure)

`test-gl-clients` returned exit 2.  Measured facts from the run:

* The staged client proves a **direct GLX context on virgl**:
  `GLXPROBE-GL version=4.3 (Compatibility Profile) ... renderer=virgl
  (LLVMPIPE (LLVM 20.1.2, 256 bits))`, `GLXPROBE-CURRENT ok`.
* The glvnd vendor is mapped in that same process:
  `GLXPROBE-VENDOR libGLX_mesa=5 libgallium=5 loaded` (from the guest's own
  `/proc/self/maps`).
* `glxinfo -B` reported `direct rendering: Yes` and
  `OpenGL renderer string: virgl (LLVMPIPE (LLVM 20.1.2, 256 bits))`.
* The run then failed waiting for the X11 WM / a later serial step.  The
  host carried a load average of ~24-33 from other lanes (three other QEMU
  guests and several concurrent `make`/`rustc` builds were running); under
  that contention the in-guest Xwayland/X11-WM startup exceeded its budget.

The gate was made honest and load-tolerant (bounded `LD_DEBUG` diagnostic
that is now non-blocking, `/proc/self/maps` vendor proof, in-guest client
timeouts matched to the harness budget), but a full green
glxgears + GTK3/GTK4 QMP-pixel run was **not** obtained after those changes
on this host.  It is therefore **not** claimed as passing here.

## Non-claims

* Host vgem + virglrenderer + Mesa llvmpipe; no physical GPU, no Venus.
* `test-egl-image` is virgl over QEMU TCG, not hardware.
* No dmabuf scanout/zero-copy claim in this evidence set (that is
  `make test-dmabuf`); no UEFI GPU run.
* QEMU 8.2 cannot QMP-capture a GL-texture scanout; direct scanout is proven
  by KMS ids plus the QEMU trace, not QMP pixels.
