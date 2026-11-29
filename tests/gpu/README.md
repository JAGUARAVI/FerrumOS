# GPU / EGL gate

`make test-egl` proves a real Mesa **softpipe** EGL/GLES2 client through the
FerrumOS Linux ABI, on the in-tree virtio-gpu render node, with offscreen,
KMS and Wayland `wl_shm` pixel checks.

## Files

| File | Purpose |
|---|---|
| `egl_probe.c` | Linux-ABI dynamic probe: render-node VERSION/GET_CAP/GETPARAM/GET_CAPS, Ferrum GEM + PRIME round trip, EGL surfaceless + GLES2 shader render, GBM linear BO map, KMS dumb-buffer presentation |
| `egl_wl_client.c` | real `libwayland-client` + xdg-shell client: EGL render -> `glReadPixels` -> `wl_shm` -> compositor scanout |
| `stage_mesa.py` | stages the host Mesa runtime into `build/mesa-host`, generates the softpipe LLVM symbol stub, writes `provenance.json` |
| `egl_test.py` | gate: builds clients, stages FFS2 over virtio-blk, boots QEMU, checks serial markers and QMP pixels |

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

## What passes

* EGL 1.5 surfaceless, GLES2 context, real shader compile/link/draw.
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
* No dmabuf Wayland path; the compositor has no dmabuf import.  The gate uses
  EGL readback + `wl_shm`.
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

Non-claims: the test machine's host renderer is software virglrenderer +
Mesa llvmpipe, there is no physical GPU, no compute/Venus, no direct 3D
scanout and no dmabuf presentation path.
