# Graphics/GPU M1: feature probe, software GBM-like GEM and virgl clear

This document covers the GPU work that sits **above** the virtio-gpu KMS
front end documented in `docs/DRM_KMS.md`.  It is deliberately a measured
bring-up, not a claim of desktop GPU acceleration.

* The only GPU device supported is QEMU virtio-gpu (modern virtio 1.0 PCI),
  2D (`virtio-gpu-pci`) or virgl-capable (`virtio-gpu-gl-pci`).
* `/dev/dri/card0` remains the single DRM node.  There is **no**
  `/dev/dri/renderD128`; the new GPU/GEM operations are a private ioctl
  subset on `card0` (see the UAPI below).
* The in-tree Wayland compositor and desktop still use CPU XRGB composition.
  They do not use this path.
* No EGL, GLES, Vulkan, wgpu, OpenGL, libgbm, PRIME/dmabuf, dma-fence/syncobj,
  GPU compute, shaders, or physical-hardware GPU support is implemented or
  claimed.  `virtio-gpu-gl-pci` is exercised against QEMU's **software**
  virglrenderer/Mesa (llvmpipe) under Xvfb.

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
`simple-framebuffer` `card0` and no DRM render node.  A host with a real DRM
render node may start that backend; the test records what it actually sees
rather than assuming.

For the successful GL leg the boot log is:

```
virtio-gpu: capset[0] virgl (1) v1 308 bytes fnv=0xc128506d
virtio-gpu: capset[1] virgl2 (2) v2 1384 bytes fnv=...
virtio-gpu: KMS card0 640x480 scanout=on (0:1:0) features=0x0000010130000003 virgl=on capset=2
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
* one handle reference; every `FERRUM_GEM_MAP` + `mmap(MAP_SHARED)` takes a
  mapping reference.  `FERRUM_GEM_DESTROY` drops the handle reference; pages
  are freed when the last mapping reference is released (address-space
  teardown).  A handle can therefore be destroyed while a mapping remains
  valid, and a forked child's mapping keeps the pages alive.

`FERRUM_GEM_INFO` reports format, modifier, stride, size, references and
usage.  There is no fd export/import, no dma-buf, no tiling, no compression,
no swap, no shrinker, and no per-file destructor: a process that exits
without destroying its handles leaks bounded slots until QEMU exits, exactly
as the existing dumb-buffer path does.

### 4. KMS presentation

The GPU test does not scan out the 3D resource directly.  It copies the
verified GEM rows into the existing dumb-buffer/KMS path
(`MODE_CREATE_DUMB`/`MODE_MAP_DUMB`/`SETCRTC`/`DIRTYFB`).  That keeps the
proven 2D scanout path separate from the new 3D command path and leaves a
simple, auditable bridge.

## Private UAPI on `/dev/dri/card0`

All requests are `_IOWR('d', nr, struct)`; the kernel checks the DRM ioctl
type/direction and ignores the encoded size.  These numbers are private to
FerrumOS and are not Linux DRM ioctls.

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
capability/stage/error/fence fields.  See `tests/gpu/gpu_probe.c` for the
exact field layout and `_Static_assert` sizes.  Capability bits are:

```
KMS=1<<0  VIRGL_FEATURE=1<<1  VIRGL_NEGOTIATED=1<<2  CAPSET=1<<3
3D_CONTEXT=1<<4  3D_RESOURCE=1<<5  3D_SUBMIT=1<<6  3D_TRANSFER=1<<7
FENCE=1<<8  GEM=1<<9  RESOURCE_BLOB=1<<10  CONTEXT_INIT=1<<11
EDID=1<<12  RESOURCE_UUID=1<<13  VERIFIED_PIXELS=1<<14
```

No `/dev/dri/renderD128` exists; attempting to open it returns `ENOENT`.  The
test asserts that explicitly.

## Test target and evidence

```
make test-gpu
```

The harness builds the static glibc `tests/gpu/gpu_probe.c`, injects it as
`/disk/bin/gpuprobe`, and runs four QEMU boots (sequentially):

1. **software** — q35, `-vga none -device virtio-gpu-pci`, `-display none`:
   feature bit absent, GEM allocator/mmap/reject/lifetime/fork tests, 3D ioctl
   returns `EOPNOTSUPP`, CPU-painted GEM copied to KMS, QMP screenshot checked
   for four quadrants plus magenta centre.
2. **absent** — `-vga std`, no virtio-gpu: `card0` and `renderD128` are
   `ENOENT`, and the VBE console screenshot still contains text.
3. **virgl** — q35, `-vga none -device virtio-gpu-gl-pci`,
   `-display gtk,gl=on` on Xvfb with `LIBGL_ALWAYS_SOFTWARE=1`: VIRGL feature
   and capsets, the 3D clear/fence/transfer path, full pixel verification,
   then KMS presentation and QMP/X11 capture of the magenta 640x480 scanout.
4. **UEFI software** — OVMF + `virtio-gpu-pci`: the same GEM/3D-absent/KMS
   probe exits 0.  The disk carries both BIOS and a FAT32 ESP; the harness
   relocates the flat kernel after the data partition so the BIOS and UEFI
   views do not overlap.

Latest PASS lines (BIOS + UEFI):

```
PASS host matrix: virtio-gpu-gl-pci starts only with gtk,gl=on + Xvfb; display=none/egl-headless refused
PASS software backend advertises no VIRTIO_GPU_F_VIRGL
PASS software GBM-like GEM: format/modifier/stride/size/info/reject
PASS GEM mmap pattern, handle lifetime and fork mapping lifetime
PASS 3D ioctl refused with EOPNOTSUPP and no VERIFIED_PIXELS
PASS software GEM -> KMS dumb present, QMP quadrants match
PASS absent GPU: card0/renderD128 ENOENT, VBE console renders
PASS virtio-gpu-gl-pci: VIRTIO_GPU_F_VIRGL + VIRGL capset advertised
PASS 3D context, 3D resource and attach resource created
PASS SUBMIT_3D virgl clear + virtio-gpu fence completed
PASS TRANSFER_FROM_HOST_3D readback pixels verified in guest
PASS GPU-rendered BO presented through KMS, QMP magenta
PASS UEFI: virtio-gpu-pci software GEM + KMS probe exit 0
RESULT: PASS
```

Evidence files:

* `build/gpu-test.log` — full serial transcript.
* `build/gpu-host-matrix.txt` — host/QEMU backend matrix.
* `build/gpu-bios-software.ppm` / `.png` — 1280x800 KMS quadrants.
* `build/gpu-bios-virgl.ppm.x11.png` — 1400x900 Xvfb root capture; the
  QEMU window contains exactly 640x480 magenta pixels rendered by virgl.
  QMP `screendump` itself rejects the GL scanout on this QEMU build, so the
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
* **No dmabuf/PRIME, no fd export/import, no dma-fence/syncobj/eventfd.**
  The only fence is a synchronous virtio-gpu command fence; it cannot be
  waited on by userspace as an object.
* **No 3D when VIRGL is absent.**  The ioctl returns `EOPNOTSUPP` without
  sending any 3D command; software GEM still works.
* **No render node.**  There is no `/dev/dri/renderD128`; all private
  operations go through the card node.  DRM master/auth/lease, hotplug,
  multiple CRTCs, cursor planes, vblank events and atomic modesetting remain
  absent.
* **3D scope is one clear.**  No shader/pipeline, draw, vertex/index buffer,
  texture sampling, multiple render targets, compute, blit, queries or
  resource sharing.  `RESOURCE_BLOB`, `RESOURCE_UUID`, `CONTEXT_INIT` and
  `EDID` are only detected, not implemented.
* **The allocator is contiguous and bounded.**  Large BOs can fail with
  `ENOMEM`; there is no scatter-gather backing, page cache, swap or memory
  reclaim.  Leaked handles without destroy consume a bounded slot.
* **The 3D resource is not scanned out directly.**  Verified pixels are
  copied to a dumb buffer for KMS.  Direct 3D scanout, per-plane formats and
  modifiers, and zero-copy presentation are future work.
* **No compositor integration.**  `user/wayland` and `user/desktop` were not
  modified; wiring a GBM/EGL backend into them requires a real GBM/EGL API
  and is out of scope for this milestone.

## Source map

* `kernel/src/drm.rs` — virtio transport, feature/capset probe, GEM table,
  virgl command stream, fence handling, private ioctls, mmap/fork/teardown
  lifetime.
* `tests/gpu/gpu_probe.c` — raw-UAPI client with independent pixel checks.
* `tests/gpu/gpu_test.py` — four-boot harness, host matrix, QMP/X11 oracles.
* `Makefile` — `test-gpu` target.
