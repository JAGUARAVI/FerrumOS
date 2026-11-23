# Graphics/GPU M1: feature probe, GEM, render node, PRIME and virgl clear

This document covers the GPU work that sits **above** the virtio-gpu KMS
front end documented in `docs/DRM_KMS.md`.  It is deliberately a measured
bring-up, not a claim of desktop GPU acceleration.

* The only GPU device supported is QEMU virtio-gpu (modern virtio 1.0 PCI),
  2D (`virtio-gpu-pci`) or virgl-capable (`virtio-gpu-gl-pci`).
* `/dev/dri/card0` is the KMS node and `/dev/dri/renderD128` is the render
  node (char 226:128).  Both appear only when the GPU is present.
* The render node accepts the generic/render subset: version/capability
  queries, GEM close, PRIME handle<->fd, sync objects and the Ferrum GEM /
  3D-clear ioctls.  KMS and dumb-buffer ioctls are rejected with `EACCES`,
  matching the Linux render-node permission rule.
* The in-tree Wayland compositor and desktop still use CPU XRGB composition.
  They do not use this path.
* No EGL, GLES, Vulkan, wgpu, OpenGL, libgbm or GBM backend is implemented or
  claimed.  `docs/VULKAN.md` records the host lavapipe capability, the exact
  kernel/WSI gaps and a staged plan (headless software Vulkan can start now;
  GPU-backed Vulkan needs a Venus-capable backend or a native driver).  `virtio-gpu-gl-pci` is exercised against QEMU's **software**
  virglrenderer/Mesa (llvmpipe) under Xvfb.  PRIME here is same-device only:
  there is no dma-buf attach/import ioctl, no cross-device dma-buf and no
  dma-fence attached to a render operation.

## Backend matrix (measured 2026-11-22/23, QEMU 8.2.2 TCG)

The test harness runs this host matrix before booting guests and writes it to
`build/gpu-host-matrix.txt`:

| QEMU backend | Host result | Guest feature word 0 | Capset probe | 3D clear |
|---|---|---|---|---|
| `-vga none -device virtio-gpu-pci -display none` | starts | `0x30000002` (VIRGL bit 0 **absent**) | `capset=0` | `EOPNOTSUPP`, no command sent |
| `-vga none -device virtio-gpu-gl-pci -display none` | refused: `-device virtio-gpu-gl-pci: opengl is not available` | — | — | — |
| `-vga none -device virtio-gpu-gl-pci -display egl-headless` | refused: `egl: no drm render node available` | — | — | — |
| `-vga none -device virtio-gpu-gl-pci -display gtk,gl=on` under Xvfb + `LIBGL_ALWAYS_SOFTWARE=1` | starts | `0x30000003` (VIRGL bit 0 **present**) | `capset[0] virgl (1) v1 308 bytes`, `capset[1] virgl2 (2) v2 1384 bytes` | executed and pixel-verified |

The `egl-headless` refusal is host-specific: this machine only exposes a
`simple-framebuffer` `card0` and no host DRM render node.  A host with a real
DRM render node may start that backend; the test records what it actually sees
rather than assuming.  Guest `/dev/dri/renderD128` is unrelated to the host's
render node.

For the successful GL leg the boot log is:

```
virtio-gpu: capset[0] virgl (1) v1 308 bytes fnv=0xc128506d
virtio-gpu: capset[1] virgl2 (2) v2 1384 bytes fnv=...
virtio-gpu: KMS card0 640x480 scanout=on (0:1:0) features=0x0000010130000003 virgl=on capset=2
virtio-gpu: renderD128 GEM/PRIME/syncobj (640x480)
```

The FNV-1a hash of the capset bytes is recorded, not hard-coded: it depends
on the host virglrenderer/GL version.

## What is implemented

### 1. Honest feature/capability probe

* Reads both virtio device feature words before negotiation and logs the raw
  64-bit value.
* Requires `VIRTIO_F_VERSION_1`; negotiates `VIRTIO_GPU_F_VIRGL` (bit 0)
  **only when the device offers it**.  No other GPU feature is negotiated.
* Records `VIRTIO_GPU_F_EDID`, `RESOURCE_UUID`, `RESOURCE_BLOB` and
  `CONTEXT_INIT` presence for reporting; the corresponding object commands
  are not implemented.
* With VIRGL negotiated, probes `GET_CAPSET_INFO` for indices 0..3 until the
  device reports no capset, then downloads each advertised capset with
  `GET_CAPSET` (bounded to 4000 bytes) and records a 32-bit FNV-1a hash.
* Exposes all of this through `FERRUM_GPU_INFO` (and boot serial lines), so a
  userspace client can distinguish "feature absent" from "command failed".

### 2. Virgl 3D clear, fence and readback

Only when `VIRTIO_GPU_F_VIRGL` was negotiated, the private
`FERRUM_GPU_3D_CLEAR` ioctl performs, per call:

1. `CTX_CREATE` (context id 1, debug name `ferrum`);
2. `RESOURCE_CREATE_3D` (`PIPE_TEXTURE_2D` target, `B8G8R8X8_UNORM` format,
   `VIRGL_BIND_RENDER_TARGET | VIRGL_BIND_SAMPLER_VIEW`, depth/array 1,
   level 0) plus `RESOURCE_ATTACH_BACKING` to the GEM object's pages;
3. `CTX_ATTACH_RESOURCE`;
4. `SUBMIT_3D` with a 19-dword virgl stream: create surface object, set the
   framebuffer state to that surface, and `glClear`-equivalent color clear.
   The command carries `VIRTIO_GPU_FLAG_FENCE` and a nonzero fence id; the
   kernel waits for the used-ring completion and verifies the response
   fence id;
5. `TRANSFER_FROM_HOST_3D` with the GEM stride and layer stride, writing the
   rendered pixels back into the GEM pages;
6. samples five pixels (four corners and centre), compares them with the
   requested color, and sets `FERRUM_GPU_CAP_VERIFIED_PIXELS` only on an exact
   match;
7. `CTX_DETACH_RESOURCE`, `RESOURCE_UNREF`, `CTX_DESTROY`.

The client independently verifies every pixel of the mapped GEM.  The result
is copied row-by-row into a KMS dumb buffer and presented so QMP can also
capture it.

This is a **clear-only** 3D path.  It proves context, 3D resource, command
submission, fence synchronization, transfer and readback.  It does not
implement shaders, vertex buffers, draws, textures, multiple contexts,
shared resources, or any GLES/EGL/Vulkan API.

### 3. Software GBM-like GEM allocator

`FERRUM_GEM_CREATE` allocates a bounded, contiguous PMM-backed object with:

* formats `DRM_FORMAT_XRGB8888` (`0x34325258`) and
  `DRM_FORMAT_ARGB8888` (`0x34325241`); all other fourcc values return
  `EINVAL`;
* modifier `DRM_FORMAT_MOD_LINEAR` (0) only; nonzero modifiers return
  `EINVAL`;
* width/height `1..=4096`, stride aligned up to 64 bytes, `size =
  stride * height`, max 64 MiB per object, 128 MiB total, 16 live objects;
* usage flags `SCANOUT`, `RENDER`, `TEXTURE`, `CPU` recorded but only
  advisory (the allocator is CPU/backing memory, not a tiled GPU allocation);
* one handle reference; every `FERRUM_GEM_MAP` + `mmap(MAP_SHARED)`, every
  PRIME dma-buf descriptor and every imported handle takes its own reference.
  `FERRUM_GEM_DESTROY` and the standard `DRM_IOCTL_GEM_CLOSE` drop a handle
  reference; pages are freed when the last handle, dma-buf, mapping or
  imported alias reference is released (address-space teardown releases
  mapping references).  A handle can therefore be closed while a mapping or
  dma-buf remains valid, and a forked child's mapping keeps the pages alive.

`FERRUM_GEM_INFO` reports format, modifier, stride, size, references and
usage.  There is no tiling, compression, swap, shrinker or per-file
destructor: a process that exits without closing its handles leaks bounded
slots and pages until QEMU exits, exactly as the existing dumb-buffer path
does.

### 4. Render node `/dev/dri/renderD128`

`/dev/dri/renderD128` is a second synthetic devtmpfs char node (226:128).  It
is created and removed with `card0`.  The ioctl gate is:

| class | card0 | renderD128 |
|---|---|---|
| `VERSION`, `GET_CAP`, `GEM_CLOSE` | yes | yes |
| `PRIME_HANDLE_TO_FD`, `PRIME_FD_TO_HANDLE` | yes | yes |
| `SYNCOBJ_CREATE/DESTROY/WAIT/RESET/SIGNAL` | yes | yes |
| `FERRUM_GPU_INFO`, `FERRUM_GEM_*`, `FERRUM_GPU_3D_CLEAR` | yes | yes |
| `MODE_*`, dumb buffers, `SETCRTC`, `DIRTYFB`, `PAGE_FLIP` | yes | `EACCES` |
| unknown request | `ENOTTY` | `ENOTTY` |

`GET_CAP` reports `DRM_CAP_PRIME = 3` (import and export),
`DRM_CAP_SYNCOBJ = 1`, `DRM_CAP_DUMB_BUFFER = 1` and
`DRM_CAP_DUMB_PREFERRED_DEPTH = 24`.

### 5. PRIME / dma-buf

* `DRM_IOCTL_PRIME_HANDLE_TO_FD` (`0x2d`) exports a caller-owned GEM handle as
  a new `FD_DMABUF` descriptor.  Flags may be 0 or `DRM_CLOEXEC`; the
  descriptor takes one GEM object reference.
* `DRM_IOCTL_PRIME_FD_TO_HANDLE` (`0x2e`) imports a `FD_DMABUF` descriptor as
  a new handle owned by the caller.  The handle is a new per-process `Gem`
  object that shares the exporter's physical `GemAlloc`; the allocation has
  its own refcount and is freed only when the last alias object disappears.
  Importing a non-dma-buf descriptor returns `EINVAL`.
* The descriptor supports `mmap(MAP_SHARED)` (whole object or a page-aligned
  subrange), `read`, `write`, `pread64`, `pwrite64`, `dup`, `fork` and
  `SCM_RIGHTS` fd passing.  A mapping takes its own GEM reference, so closing
  the descriptor (or the exporter's handle) does not invalidate it.
* `fstat` reports a regular file with the object size.  There is no
  `DMA_BUF_IOCTL_SYNC`, no `dma_buf_attach`, no scatter-gather table, no
  cross-device import and no dma-fence.

The GPU probe exports the KMS source BO, paints a yellow marker through the
dma-buf mapping and presents the same pages through KMS; QMP verifies the
marker pixel, so the test does not rely on the kernel's own readback claim.

### 6. Binary sync objects

`SYNCOBJ_CREATE` allocates one of 16 per-process binary sync objects.
`CREATE_SIGNALED` starts it signaled; otherwise it starts unsignaled.
`SYNCOBJ_SIGNAL` and `SYNCOBJ_RESET` set/clear real state, `SYNCOBJ_WAIT`
observes it and `SYNCOBJ_DESTROY` removes it.

Wait semantics:

* `flags` may be 0 (wait for any) or `WAIT_ALL`; other flags return `EINVAL`.
* `timeout_nsec == 0` is a non-blocking poll and returns `ETIMEDOUT` when the
  condition is not met.
* A positive timeout is converted to PIT milliseconds (rounded up, at least
  1 ms).  A negative timeout means "infinite", but this M1 still caps the
  wait at **5 seconds** so a missed signal cannot wedge the BSP; the cap is
  documented and the probe measures a real 20 ms timed wait.
* The wait loop re-checks the sync object state after every sleep and honours
  pending signals with `EINTR`.
* Unknown handles return `ENOENT`; count 0/`> 16`, bad flags, a bad pad and a
  null handle array return `EINVAL`/`EFAULT`.

There is no syncobj fd, no timeline syncobj, no `SYNCOBJ_TRANSFER` and no
implicit signaling from a GPU render; `FERRUM_GPU_3D_CLEAR` still uses its
synchronous virtio-gpu command fence.

## UAPI

### Standard DRM requests

All use the Linux `'d'` ioctl encoding.  The kernel checks the type byte and
the request number; the encoded size is not used.  Structures match the Linux
x86_64 UAPI and are asserted by `tests/gpu/gpu_probe.c`.

| nr | request | struct (size) |
|---|---|---|
| `0x00` | `DRM_IOCTL_VERSION` | `drm_version` (64) |
| `0x09` | `DRM_IOCTL_GEM_CLOSE` | `drm_gem_close` (8) |
| `0x0c` | `DRM_IOCTL_GET_CAP` | `drm_get_cap` (16) |
| `0x2d` | `DRM_IOCTL_PRIME_HANDLE_TO_FD` | `drm_prime_handle` (12) |
| `0x2e` | `DRM_IOCTL_PRIME_FD_TO_HANDLE` | `drm_prime_handle` (12) |
| `0xbf` | `DRM_IOCTL_SYNCOBJ_CREATE` | `drm_syncobj_create` (8) |
| `0xc0` | `DRM_IOCTL_SYNCOBJ_DESTROY` | `drm_syncobj_destroy` (8) |
| `0xc3` | `DRM_IOCTL_SYNCOBJ_WAIT` | `drm_syncobj_wait` (32) |
| `0xc4` | `DRM_IOCTL_SYNCOBJ_RESET` | `drm_syncobj_array` (16) |
| `0xc5` | `DRM_IOCTL_SYNCOBJ_SIGNAL` | `drm_syncobj_array` (16) |

`GEM_CLOSE` on an unknown handle returns `EINVAL`; the private
`FERRUM_GEM_DESTROY` keeps `ENOENT`.  PRIME export with a bad flag returns
`EINVAL`; import of a non-dmabuf fd returns `EINVAL` and an invalid fd returns
`EBADF`.

### Ferrum private requests

These numbers are private to FerrumOS and are not Linux DRM ioctls.  They are
accepted on both nodes.

| nr | request | struct |
|---|---|---|
| `0xE0` | `FERRUM_GPU_INFO` | `ferrum_gpu_info` (144 bytes) |
| `0xE1` | `FERRUM_GEM_CREATE` | `ferrum_gem_create` (48) |
| `0xE2` | `FERRUM_GEM_INFO` | `ferrum_gem_info` (56) |
| `0xE3` | `FERRUM_GEM_MAP` | `ferrum_gem_map` (16) |
| `0xE4` | `FERRUM_GEM_DESTROY` | `ferrum_gem_destroy` (8) |
| `0xE5` | `FERRUM_GPU_3D_CLEAR` | `ferrum_gpu_clear` (40) |

`ferrum_gpu_info` carries the raw device/negotiated feature words, up to four
capsets (id, version, size, FNV hash), display size, live BO count and the
capability/stage/error/fence fields.  Capability bits are:

```
KMS=1<<0  VIRGL_FEATURE=1<<1  VIRGL_NEGOTIATED=1<<2  CAPSET=1<<3
3D_CONTEXT=1<<4  3D_RESOURCE=1<<5  3D_SUBMIT=1<<6  3D_TRANSFER=1<<7
FENCE=1<<8  GEM=1<<9  RESOURCE_BLOB=1<<10  CONTEXT_INIT=1<<11
EDID=1<<12  RESOURCE_UUID=1<<13  VERIFIED_PIXELS=1<<14
RENDER_NODE=1<<15  PRIME=1<<16  SYNCOBJ=1<<17  DMABUF=1<<18
```

## Test target and evidence

```
make test-gpu
```

The harness builds the static glibc `tests/gpu/gpu_probe.c`, injects it as
`/disk/bin/gpuprobe`, and runs four QEMU boots (sequentially):

1. **software** — q35, `-vga none -device virtio-gpu-pci`, `-display none`:
   feature bit absent, GEM allocator/mmap/reject/lifetime/fork tests, render
   node identity and ioctl gate, GEM_CLOSE, PRIME export/import with
   refcounts, dma-buf mmap/read/pwrite, `SCM_RIGHTS` and fork sharing,
   syncobj state/bounded wait, 3D ioctl returns `EOPNOTSUPP`, CPU-painted GEM
   copied to KMS, QMP screenshot checked for four quadrants, magenta centre
   and a yellow dma-buf-written marker.
2. **absent** — `-vga std`, no virtio-gpu: `card0` and `renderD128` are
   `ENOENT`, and the VBE console screenshot still contains text.
3. **virgl** — q35, `-vga none -device virtio-gpu-gl-pci`,
   `-display gtk,gl=on` on Xvfb with `LIBGL_ALWAYS_SOFTWARE=1`: VIRGL feature
   and capsets, the 3D clear/fence/transfer path, full pixel verification,
   the same render-node/PRIME/syncobj matrix, then KMS presentation and
   QMP/X11 capture of the magenta scanout plus the dma-buf yellow marker.
4. **UEFI software** — OVMF + `virtio-gpu-pci`: the same GEM/PRIME/syncobj/
   3D-absent/KMS probe exits 0.  The disk carries both BIOS and a FAT32 ESP;
   the harness relocates the flat kernel after the data partition so the BIOS
   and UEFI views do not overlap.

Latest PASS lines (BIOS + UEFI):

```
PASS host matrix: virtio-gpu-gl-pci starts only with gtk,gl=on + Xvfb; display=none/egl-headless refused
PASS software backend advertises no VIRTIO_GPU_F_VIRGL
PASS software GBM-like GEM: format/modifier/stride/size/info/reject
PASS GEM mmap pattern, handle lifetime and fork mapping lifetime
PASS 3D ioctl refused with EOPNOTSUPP and no VERIFIED_PIXELS
PASS renderD128: GEM create/map/info/close, KMS+dumb rejected EACCES
PASS PRIME handle->fd->handle, dmabuf mmap/read/pwrite, refcounts, SCM_RIGHTS, fork
PASS syncobj create/destroy/signal/reset and bounded timed wait
PASS software GEM -> KMS dumb present, QMP quadrants + dmabuf marker
PASS absent GPU: card0/renderD128 ENOENT, VBE console renders
PASS virtio-gpu-gl-pci: VIRTIO_GPU_F_VIRGL + VIRGL capset advertised
PASS 3D context, 3D resource and attach resource created
PASS SUBMIT_3D virgl clear + virtio-gpu fence completed
PASS TRANSFER_FROM_HOST_3D readback pixels verified in guest
PASS renderD128: GEM create/map/info/close, KMS+dumb rejected EACCES
PASS PRIME handle->fd->handle, dmabuf mmap/read/pwrite, refcounts, SCM_RIGHTS, fork
PASS syncobj create/destroy/signal/reset and bounded timed wait
PASS GPU-rendered BO presented through KMS, QMP magenta + dmabuf marker
PASS UEFI: virtio-gpu-pci software GEM/PRIME/syncobj + KMS probe exit 0
RESULT: PASS
```

Evidence files:

* `build/gpu-test.log` — full serial transcript.
* `build/gpu-host-matrix.txt` — host/QEMU backend matrix.
* `build/gpu-bios-software.ppm` / `.png` — KMS quadrants, centre and yellow
  dma-buf marker.
* `build/gpu-bios-virgl.ppm.x11.png` — Xvfb root capture; the QEMU window
  contains the magenta virgl scanout with the yellow dma-buf marker.  QMP
  `screendump` itself rejects the GL scanout on this QEMU build, so the
  harness records the X11 fallback explicitly.
* `build/gpu-bios-absent.ppm` / `.png` — VBE text console without a GPU.

The existing regression targets remain:

```
make test-drm            # 2D KMS/dumb-buffer/QMP, unchanged
make test-wayland-native # native Wayland compositor, CPU composition
make test                # mock selftest + BIOS + UEFI
make verify              # disk-image layout/kernel/ESP checks
```

## Bounds, limitations and gaps

* **No hardware GPU claim.**  QEMU TCG with software virglrenderer/Mesa
  llvmpipe is the only environment tested.  No physical Intel/AMD/NVIDIA
  driver, IOMMU, BAR resizing, power management or firmware GPU init exists.
* **No GBM, EGL, GLES, Vulkan, wgpu, OpenGL, Mesa or Wayland-GBM.**  The
  "GBM-like" allocator is a FerrumOS private buffer object, not libgbm; it
  only provides linear XRGB/ARGB memory and CPU mapping.
* **PRIME is same-device and fd-based, not dma-fence based.**  There is no
  `DMA_BUF_IOCTL_SYNC`, no dma-buf attach/scatter-gather, no cross-device
  import, no sync_file and no timeline syncobj.  The syncobj state is real
  but is not attached to a GPU submission.
* **No 3D when VIRGL is absent.**  The ioctl returns `EOPNOTSUPP` without
  sending any 3D command; software GEM, PRIME and syncobj still work.
* **Render node is not a full DRM render node.**  There is no DRM
  master/auth/lease, no GPU scheduler, no per-file DRM context, no hotplug,
  multiple CRTCs, cursor planes, vblank events or atomic modesetting.  The
  node is a bounded UAPI subset on the same single device.
* **3D scope is one clear.**  No shader/pipeline, draw, vertex/index buffer,
  texture sampling, multiple render targets, compute, blit, queries or
  resource sharing.  `RESOURCE_BLOB`, `RESOURCE_UUID`, `CONTEXT_INIT` and
  `EDID` are only detected, not implemented.
* **The allocator is contiguous and bounded.**  Large BOs can fail with
  `ENOMEM`; there is no scatter-gather backing, page cache, swap or memory
  reclaim.  Leaked handles without close consume a bounded slot.
* **The 3D resource is not scanned out directly.**  Verified pixels are
  copied to a dumb buffer for KMS.  Direct 3D scanout, per-plane formats and
  modifiers, and zero-copy presentation are future work.
* **No compositor integration.**  `user/wayland` and `user/desktop` were not
  modified; wiring a GBM/EGL backend into them requires a real GBM/EGL API
  and is out of scope for this milestone.

## Source map

* `kernel/src/drm.rs` — virtio transport, feature/capset probe, GEM/alloc
  tables, PRIME dma-buf descriptor, sync objects, virgl command stream, fence
  handling, render-node ioctl gate, mmap/fork/teardown lifetime.
* `kernel/src/devfs.rs` — `card0` and `renderD128` devtmpfs nodes and role
  dispatch.
* `kernel/src/pipe.rs`, `kernel/src/fdtable.rs`, `kernel/src/linux.rs` —
  minimal `FD_DMABUF` descriptor integration (release hook, readiness,
  read/write/pread/pwrite/mmap/fstat).
* `tests/gpu/gpu_probe.c` — raw-UAPI client with independent pixel/data,
  refcount, fork, SCM_RIGHTS and invalid-ioctl checks.
* `tests/gpu/gpu_test.py` — four-boot harness, host matrix, QMP/X11 oracles.
* `Makefile` — `test-gpu` target.
