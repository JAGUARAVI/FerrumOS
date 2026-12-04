# GPU / EGL gate

`make test-egl` proves a real Mesa **softpipe** EGL/GLES2 client through the
FerrumOS Linux ABI, on the in-tree virtio-gpu render node, with offscreen,
KMS and Wayland `wl_shm` pixel checks.

## Host render node (vgem) and truthful detection

QEMU's `virtio-gpu-gl-pci` needs an openable DRM render node even when the
host has no physical GPU.  `tools/gpu-virgl-host.sh` is the explicit,
reversible setup helper:

```sh
tools/gpu-virgl-host.sh status    # facts + a real QEMU virgl init probe
tools/gpu-virgl-host.sh enable    # modprobe vgem if absent, chmod 666 renderD*
tools/gpu-virgl-host.sh disable   # restore modes, unload vgem if we loaded it
```

`enable` records the original node modes under
`$XDG_STATE_HOME/ferrum/gpu-virgl-host` (default
`~/.local/state/ferrum/`), so `disable` restores exactly what it changed.  It
does not edit `/etc`, modules-load.d or the repository.

`tests/gpu/virgl_host.py` is the shared detector used by the GPU and desktop
gates.  It requires all of: QEMU advertises `virtio-gpu-gl-pci`, QEMU
advertises `egl-headless`, a `/dev/dri/renderD*` node is openable, and a
disposable GL QEMU stays alive while virglrenderer initialises.  If any fact
is missing the gates print the exact reason and either skip (`test-virgl`) or
fall back to 2D + softpipe (GNOME/Hyprland).  `FERRUM_GPU=require` turns a
fallback into a hard failure.  A `SKIP` or a 2D boot is never recorded as a
GPU pass.


## Desktop GPU path and the GNOME nested-X11 blocker

`make test-de-hyprland` runs Hyprland's EGL/GLES renderer as `virgl` on the
GPU render node and reads its output FBO back into Aquamarine's `wl_shm`
buffer (`renderer=virgl` in Hyprland's log plus QMP pixels).  That is GPU
render with CPU presentation, not dmabuf scanout.

The native compositor advertises legacy `wl_drm` and imports Xwayland's
prime buffers by mapping the `FD_DMABUF` descriptor (native `SYS_MMAP_FD`
supports `FD_DMABUF`).  Xwayland is not forced onto softpipe: the kernel
creates one virgl context per DRM open description, so Xwayland's glamor and
Mutter's Cogl own separate contexts and can share real virgl resources.  The
compositor calls `FERRUM_DMABUF_SYNC` before each commit that reads an
imported buffer, which issues `TRANSFER_FROM_HOST_3D` into the mapped pages.

`python3 tests/desktop/gnome_test.py --mode nested --gpu require` now passes:
`EGLPROBE-PIXEL rgba=255,0,0,255 glerr=0x0 OK`, Mutter/Cogl
`GL_RENDERER: virgl`, and QMP pixels for the GNOME stage (800x600 at
(100,116); `bar=8783`, `label=319`, `wallpaper=25896`).  This is GPU render
plus CPU readback/composite.  It is **not** dmabuf scanout, explicit-fence,
zero-copy or physical-GPU evidence.

Two UAPI/limit bugs surfaced on this path: `VIRTGPU_GETPARAM.value` is a
user pointer (a zero pointer made every real GPU look 2D), and Mutter's
effect batch referenced 104 BO handles in one `EXECBUFFER`; the old
64-handle bound returned `EINVAL` and left Xwayland compositing black.  The
kernel now accepts up to 512 handles.


## Files

| File | Purpose |
|---|---|
| `egl_probe.c` | Linux-ABI dynamic probe: render-node VERSION/GET_CAP/GETPARAM/GET_CAPS, Ferrum GEM + PRIME round trip, EGL surfaceless + GLES2 shader render, GBM linear BO map, KMS dumb-buffer presentation |
| `egl_wl_client.c` | real `libwayland-client` + xdg-shell client: EGL render -> `glReadPixels` -> `wl_shm` -> compositor scanout |
| `stage_mesa.py` | stages the host Mesa runtime into `build/mesa-host`, generates the softpipe LLVM symbol stub, writes `provenance.json` |
| `virgl_probe.c` | Linux-ABI virgl probe: GBM/EGL window or pbuffer, GLES2 draw, host readback |
| `egl_gbm_kms.c` | Linux-ABI virgl EGL/GBM window -> PRIME fd/mmap check -> `drmModeAddFB2` -> `drmModeSetCrtc`/`PageFlip` direct scanout (QMP cannot capture a GL scanout) |
| `dmabuf_wl_client.c` | Linux-ABI GBM/EGL producer -> `zwp_linux_dmabuf_v1` v3 -> native compositor `PRIME_FD_TO_HANDLE`/`ADDFB2`/`SETCRTC`; never maps or reads back the buffer |
| `dmabuf_test.py` | compositor linux-dmabuf gate: two imported resources in QEMU `SET_SCANOUT`/`RES_FLUSH`, zero host->guest transfers, plus a `wl_shm` QMP companion |
| `virgl_host.py` | shared host detector: QEMU device/backend, openable render node, live virglrenderer probe |
| `../desktop/xpaint.c` | minimal X11 prime-buffer/DRI3 client used to reproduce and regression-check the nested X11 GPU path |
| `egl_test.py` | gate: builds clients, stages FFS2 over virtio-blk, boots QEMU, checks serial markers and QMP pixels |
| `virgl_test.py` | gate: virgl EGL/GLES2 host readback (`--egl-gbm` selects the ADDFB2/KMS gate) |

## Provenance / license

* Mesa `25.2.8-0ubuntu0.24.04.5` host runtime (MIT).  Source tarball
  `mesa-25.2.8.tar.xz` SHA-256
  `097842f3e49d996868b38688db87b006f7d4541e93ce86d2f341d8b3e7be7c93`.
  `build/mesa-host/provenance.json` records every staged file's SHA-256.
* glibc / `ld-linux-x86-64.so.2` from the host (LGPL) are staged only as the
  Linux-ABI runtime.
* `libwayland-client` (MIT) is staged for the Wayland client.
* The staged `libLLVM.so.20.1` is **not LLVM**: `stage_mesa.py` generates a
  symbol-complete, versioned stub from libgallium's undefined `LLVM_20.1`
  symbols.  The gate forces `GALLIUM_DRIVER=softpipe` and asserts
  `renderer=softpipe`; llvmpipe/JIT would not work with the stub.
* The Wayland client also sets `LIBGL_ALWAYS_SOFTWARE=1`.  The guest now
  exposes complete PCI/sysfs data, so Mesa's surfaceless probe resolves
  `renderD128` to the virgl driver; on the 2D virtio-gpu model
  (`VIRTGPU_PARAM_3D_FEATURES=0`) that screen fails and only the
  `kms_swrast` fallback renders.  Forcing the software probe makes the first
  screen the `kms_swrast`/softpipe screen (one driver load, no failed
  attempt); the gate rejects a client transcript containing `libEGL warning`
  so this selection cannot silently regress.

## What passes

* EGL 1.5 surfaceless, GLES2 context, real shader compile/link/draw.
* The Wayland client's first surfaceless EGL screen succeeds (no failed
  driver probe), with `EGL-WL-STAGE` markers for display, initialize,
  config, pbuffer, context, make-current, link, draw, read-pixels and
  terminate.
* Five exact offscreen pixels: blue/white/red/green quadrants and magenta
  centre.
* Same five pixels in a QMP screendump after KMS dumb-buffer presentation.
* GBM device on `renderD128` + linear XRGB8888 BO create/map (`stride=1024`).
* EGL -> `wl_shm` -> native compositor -> QMP pixels.

## Honest non-claims

* No hardware GPU, no virgl 3D on the 2D QEMU model
  (`VIRTGPU_GETPARAM(3D_FEATURES)=0`), no Venus/Vulkan runtime.
* No llvmpipe/JIT, no GLES3+/desktop GL client proof.
* GBM PRIME export of a dumb buffer fails `ENOENT`; the EGL GBM platform has
  no pbuffer config.  The working EGL platform is surfaceless.
* The softpipe `make test-egl` client uses EGL readback + `wl_shm`; the
  compositor's separate `zwp_linux_dmabuf_v1` path is proven by
  `make test-dmabuf` with a virgl producer.
* QEMU TCG is the test machine; physical hardware is not validated.

## Run

```sh
make test-egl
```

Requires host Mesa runtime (`libegl-mesa0`, `libgl1-mesa-dri`, `libgbm1`),
`libdrm-dev` headers, `libwayland-client` and a host `gcc`.  `stage_mesa.py`
runs automatically if `build/mesa-host` is absent.  For the optional in-tree
minimal Mesa build, set `FERRUM_MESA_BUILD` to a Mesa 25.2.8 build configured
with `-Dgallium-drivers=softpipe -Dllvm=disabled -Dglvnd=false`.

## Virgl 3D gate (`make test-virgl`)

`make test-virgl` is the accelerated 3D gate.  It stages Mesa's real
`virtio_gpu_dri.so` (the virgl gallium driver), `libgallium`, `libEGL`,
`libGLESv2` and `libgbm`, then boots a kernel-only BIOS image with
`-display egl-headless -device virtio-gpu-gl-pci` and a 256 MiB FFS2 data disk
over virtio-blk.

`tests/gpu/virgl_probe.c`:

* validates `DRM_IOCTL_VERSION` (`name=virtio_gpu`, major 0),
  `VIRTGPU_GETPARAM` 3D/context/capset bits, `drmGetDevice2`/`drmGetDevices2`
  (`nodes=0x5`), and a raw `PIPE_BUFFER` `RESOURCE_CREATE` + `WAIT` +
  `GEM_CLOSE`;
* creates a GBM device on `renderD128`, an EGL GBM display, a GLES2 context
  and a real shader program (pbuffer, or a GBM window if the config has no
  pbuffer support);
* draws a known quad and reads the host-rendered pixels back through the
  virgl transfer path;
* requires `GL_RENDERER` to start with `virgl` (the host-side renderer can be
  `llvmpipe` inside virglrenderer) and rejects a guest `softpipe` fallback;
* checks that the kernel GPU-info `fences_waited` counter advanced, proving
  `VIRTGPU_EXECBUFFER` reached the host queue.

If the host has no openable `/dev/dri/renderD*`, QEMU lacks
`virtio-gpu-gl-pci`/`egl-headless`, or QEMU exits while initializing
virglrenderer, the gate prints one `VIRGL-SKIP reason=...` line and exits 0.
It does not fake a pass; `make test-egl` remains the independent softpipe
gate.

The same gate also stages Ubuntu's unmodified `mesa-utils-bin`
`eglinfo` (`stage_mesa_utils.py`, with package/deb/binary SHA-256 provenance)
and runs it through EGL surfaceless.  On the 2026-12-02 TCG host it reports
EGL 1.5, desktop GL 4.3, GLES 3.2 and `virgl (LLVMPIPE ...)`; the gate rejects
a guest softpipe/llvmpipe renderer.  A diagnostic `es2_info` EGL/X11 run also
reported `GL_RENDERER: virgl`, but is not part of the default gate.

Xwayland GLX is now green in `make test-gl-clients`: the GNOME image
stages Mesa's glvnd vendor `libGLX_mesa.so.0` (previously missing, which made
`glxinfo` report no RGB GLX visual/fbconfig even though Xwayland initialized
its glamor GLX provider). `gpu-exec` selects `__GLX_VENDOR_LIBRARY_NAME=mesa`;
the gate runs unmodified `glxinfo -B` (direct DRI3, renderer=virgl, the vendor
load proven via `LD_DEBUG=libs`), `glxgears -info` with QMP pixels, and GTK3
and GTK4 GtkGLArea with QMP green frames.  No non-virgl renderer is accepted.


Non-claims: the test machine's host renderer is software virglrenderer +
Mesa llvmpipe, there is no physical GPU, no compute/Venus and no dmabuf
presentation path.

## EGL/GBM direct scanout gate (`make test-egl-gbm`)

`make test-egl-gbm` runs `tests/gpu/egl_gbm_kms.c` on the same virgl guest.
The client creates a real GBM window surface, renders the GLES2 pattern,
verifies the GL readback and the front-buffer CPU map, registers the front
buffer with `ADDFB2`, and binds it to scanout 0 with `SETCRTC` + `PAGE_FLIP`.
`GETFB`/`GETCRTC`/`GETPLANE` must report the ADDFB2 id, and the kernel GPU
submit counter must advance.

QEMU 8.2's egl-headless keeps every `virtio-gpu-gl` scanout in
`SCANOUT_TEXTURE` (its virgl `SET_SCANOUT` handler always calls
`dpy_gl_scanout_texture`, even for a 2D resource), so QMP `screendump` returns
`no surface`.  The gate therefore proves the direct binding from the live KMS
ids and QEMU's `virtio_gpu_cmd_set_scanout`/`res_flush` trace and records the
QMP error.  It does not substitute a 2D copy or claim QMP direct pixels; the
2D softpipe gate `make test-egl` is the QMP pixel gate.

Non-claims: one full-display plane and texture only, no atomic KMS, scaling,
overlay/cursor plane or flip event.  This probe does not go through the
compositor; the compositor path is the next gate.

## EGLImage / dma-buf interop gate (`make test-egl-image`)

`make test-egl-image` runs `tests/gpu/egl_image_probe.c` on
`virtio-gpu-gl-pci` with the real Mesa `virtio_gpu_dri.so`, and proves the
EGL surface a toolkit/compositor uses:

* `eglExportDMABUFImageQueryMESA`/`eglExportDMABUFImageMESA` of an FBO
  render target, with fourcc/planes/modifier/stride/offset and an `fstat`;
* a CPU map of the exported dma-buf holding the rendered pixels, and a
  second frame visible on a re-map (no stale frames);
* `EGL_EXT_image_dma_buf_import` of that fd round-tripping the metadata,
  `glEGLImageTargetTexture2DOES`, and sampling into a separate FBO;
* two GLES2 contexts across two surfaces with pixel isolation, a GLES3
  context with VAOs/`glTexStorage2D`/`glVertexAttribIPointer`/instancing and
  a drawn-pixel check;
* `EGL_PLATFORM_GBM_KHR` window, `eglSwapBuffersWithDamageKHR`,
  `eglSwapBuffers`, and a GBM front-buffer readback;
* `EGL_KHR_fence_sync` create/wait.

The gate prints the real guest renderer and only reports a virgl pass when
the renderer starts with `virgl`; `--require-virgl` makes a softpipe
fallback fail.  Mesa's GBM platform does not advertise
`EGL_KHR_swap_buffers_with_damage` or answer `EGL_MIN/MAX_SWAP_INTERVAL`; the
probe records that instead of assuming it.

The gate found and fixed a kernel bug: a **wrapped** virgl texture
(GBM/EGLImage) sends `size = stride * block size` (one row), and the kernel
had made that the whole GEM object, so the exported dma-buf was 1 byte and
every import/mmap failed.  `virtgpu_backing_size` now uses
`max(size, stride*height*depth*layers*levels)` for non-`PIPE_BUFFER`
targets.

Evidence: `tests/gpu/evidence-egl-image-2026-12-05/`.

## Compositor linux-dmabuf scanout gate (`make test-dmabuf`)

`make test-dmabuf` starts the native compositor with `--direct-scanout` and
runs `dmabuf_wl_client.c`, a GBM/EGL virgl producer that exports two frames
with `gbm_bo_get_fd()` and commits them through `zwp_linux_dmabuf_v1` v3.
The compositor imports each fd into a card0 GEM handle with
`PRIME_FD_TO_HANDLE`, registers it with `ADDFB2`, and calls `SETCRTC`.  The
gate requires both host resource ids in QEMU's
`virtio_gpu_cmd_set_scanout`/`res_flush` trace, no
`TRANSFER_FROM_HOST_3D` for either resource, two
`WAYLAND-DMABUF-DIRECT` binds and a buffer release after replacement.  It
then runs a `wl_shm` client before the first GL scanout and requires its
map/frame path to complete, so the CPU fallback is still exercised on the
same compositor.  QEMU 8.2's egl-headless refuses QMP for every
`virtio-gpu-gl` console (including the 2D text console), so this gate makes
no QMP pixel claim; the Wayland/desktop gates cover wl_shm QMP pixels.

The release is a bounded **hold-until-replaced** rule, not a vblank fence:
the wl_buffer stays held while it is on scanout 0 and is released only after
a newer buffer (or surface teardown/client disconnect) replaces it.  Any
second surface, popup, visible software cursor, tiling border, scale/crop or
ARGB8888 buffer falls back to the CPU composite; `--direct-scanout` suspends
the software arrow because there is no hardware cursor plane.

Non-claims: no explicit dma-fence/atomic KMS, no hardware cursor/overlay
plane, no multi-plane composition, no physical GPU, and QEMU 8.2 cannot
QMP-capture the GL-texture scanout (the gate records the exact `no surface`
error and makes no direct-frame pixel claim).

## Native AMD/NVIDIA stack

`native_test.py` (also `make test-gpu-hw`) runs `cargo test` in `gpu/core` —
the real AMD/NVIDIA driver sequencing against the deterministic register
model — and boots the guest with and without virtio-gpu to prove the native
driver declines cleanly when no matching hardware exists.  QEMU 8.2's
`pci-testdev` rejects a vendor/device override, so a synthetic AMD/NVIDIA PCI
function cannot be presented here; the test records that as SKIP instead of
faking enumeration.  See `docs/GRAPHICS_GPU.md` for what is simulated versus
what a real card must verify.
