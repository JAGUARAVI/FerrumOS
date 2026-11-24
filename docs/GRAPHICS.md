# Graphics and GPU

FerrumOS has two independent graphics paths. The **firmware framebuffer**
console is used by the kernel log, shell and legacy desktop, and is also
mapped into native userland. The **virtio-gpu DRM/KMS** path is a separate,
optional device exposed as `/dev/dri/card0` and `/dev/dri/renderD128`; the
native Wayland compositor uses it for scanout.

There is no hardware GPU driver, no GBM/EGL/GLES/OpenGL API, no Vulkan
runtime and no GPU compute implementation. The only 3D operation is one
measured virgl colour clear with fence and readback. The test machine is QEMU
8.2.2 with TCG and no `/dev/kvm`; QEMU's virgl backend is software
(virglrenderer + Mesa llvmpipe) and does not expose Venus.

Status: framebuffer console **Implemented**; virtio-gpu 2D KMS **Implemented,
Bounded**; GEM/PRIME/syncobj **Implemented, Bounded**; virgl clear **Bounded**;
Vulkan loader/ICD probe **Implemented via the Linux ABI**; Vulkan compute
**Partial / not verified in this tree**; GBM/EGL/GLES, real GPU drivers,
display hotplug and a Vulkan runtime **Not implemented**.

## Framebuffer console

The BIOS stage2 loader asks VBE for a 32-bpp linear framebuffer and scores
modes with 1024x768 first, 1280x800 second and 800x600 third; failure falls
back to 80x25 VGA text. The UEFI loader selects a GOP RGBX/BGRX 32-bpp mode
with the same preference list and reports `fb_present=0` when no usable mode
exists. `kernel/src/console.rs` treats the firmware values as untrusted input.

* Geometry is accepted only for 32 bpp, non-zero width/height/pitch,
  dimensions `<= 16384`, `pitch >= width * 4`, `pitch <= 65536`, and a total
  size `<= 256 MiB`. The framebuffer must not overlap usable RAM or the low
  1 MiB, and must lie below the 52-bit physical limit.
* The framebuffer is used through the identity map when it is below
  `vmm::PHYS_MAX`; a higher buffer is mapped page-by-page `PCD|NX`, up to
  65,536 pages.
* Text is drawn with the shared Spleen 8x16 CP437 bitmap over a 16-colour
palette. A text
  shadow grid of up to 256x96 cells allows dirty-row blitting; larger screens
  render immediately. The ANSI/VT parser handles the subset needed by the
  shell and tests, and every line is mirrored to COM1 for the harness.
* Native userland gets the surface through `SYS_FB_INFO` (20), which returns
  address, width, height, pitch, bpp, colour masks and a present flag, and
  `SYS_FB_MAP` (21), which maps the physical range at `USER_FB_BASE`
  (`0x0000_0200_0000_0000`, 2 TiB) and returns that address. The legacy GUI
  composites into a CPU back buffer and copies to this mapping.
* The console remains the fallback presentation path when virtio-gpu is
  absent. `make test-drm` and `make test-gpu` assert that the VBE console
  still renders text in the no-GPU boots.

Evidence: `boot/stage2.S`, `boot/uefi/loader.c`, `kernel/src/console.rs`
(`fb_dimensions_ok`, `init_fb`, `fb_geometry`), `kernel/src/syscall.rs`
(`sys_fb_info`, `sys_fb_map`), `kernel/src/user.rs` (`USER_FB_BASE`).

## virtio-gpu discovery and transport

`kernel/src/drm.rs` probes PCI vendor `1af4` for device `0x1050` (modern) or
`0x1010` (transitional ID) with class `0x03`. Modern virtio 1.0 PCI
capabilities are required: common configuration and notification capabilities
are parsed from the capability list, BARs are bounds-checked, and each
capability BAR is mapped into a kernel-only `PCD|NX` window at
`0xFFFF_C400_0000_0000` (1 MiB per BAR, 16 MiB maximum BAR).
A legacy-only device is not driven through an I/O BAR.

* One control queue (`queue 0`), at most 8 descriptors (`MAX_Q = 8`), a
  two-descriptor command/response chain over one 4 KiB command page and one
  4 KiB response page. Completion is used-ring polling, not MSI/MSI-X.
* `VIRTIO_F_VERSION_1` is mandatory. `VIRTIO_GPU_F_VIRGL` (feature bit 0) is
  negotiated only when the device offers it. `EDID`, `RESOURCE_UUID`,
  `RESOURCE_BLOB` and `CONTEXT_INIT` are recorded for reporting but their
  object commands are not implemented.
* Commands used: `GET_DISPLAY_INFO`, `RESOURCE_CREATE_2D`,
  `RESOURCE_ATTACH_BACKING` (one contiguous entry), `SET_SCANOUT`,
  `TRANSFER_TO_HOST_2D`, `RESOURCE_FLUSH`, `RESOURCE_UNREF`, plus
  `RESOURCE_DETACH_BACKING` on teardown. 2D/KMS commands have a bounded TSC
  timeout; a timeout or malformed used-ring element marks the device broken.
* The mode comes from `GET_DISPLAY_INFO`; when that fails the driver falls
  back to 1024x768 with scanout disabled. One virtual connector (`0x30`),
  encoder (`0x20`) and CRTC (`0x10`) are advertised as a single preferred
  60 Hz mode. There are no multiple CRTCs/connectors, hardware cursor plane, atomic
  modeset or vblank events; the compositor draws a software cursor overlay.
* The device is optional. Without it `/dev/dri/card0` and
  `/dev/dri/renderD128` do not exist and the firmware console path is
  unchanged.

Evidence: `kernel/src/drm.rs` (`parse_caps`, `map_cap_bar`, `setup`,
`display_mode`), `tests/drm/drm_test.py`.

## KMS, dumb buffers and mmap

`/dev/dri/card0` is a synthetic devtmpfs char node at major 226, minor 0,
created only when the GPU is present. `/dev/dri/renderD128` (226:128) is the
render node.

| Request | nr | Notes |
|---|---|---|
| `DRM_IOCTL_VERSION` | `0x00` | driver name/date/description |
| `DRM_IOCTL_GEM_CLOSE` | `0x09` | unknown handle `EINVAL` |
| `DRM_IOCTL_GET_CAP` | `0x0c` | dumb, preferred depth, PRIME, syncobj |
| `DRM_IOCTL_MODE_GETRESOURCES` | `0xa0` | one CRTC/encoder/connector/fb |
| `DRM_IOCTL_MODE_GETCRTC` | `0xa1` | current mode/scanout |
| `DRM_IOCTL_MODE_SETCRTC` | `0xa2` | synchronous; `fb_id = 0` disables |
| `DRM_IOCTL_MODE_GETENCODER` | `0xa6` | one virtual encoder |
| `DRM_IOCTL_MODE_GETCONNECTOR` | `0xa7` | connected, preferred mode |
| `DRM_IOCTL_MODE_PAGE_FLIP` | `0xb0` | `flags == 0` only |
| `DRM_IOCTL_MODE_DIRTYFB` | `0xb1` | transfer + flush + bind scanout 0 |
| `DRM_IOCTL_MODE_CREATE_DUMB` | `0xb2` | 32 bpp, tight pitch |
| `DRM_IOCTL_MODE_MAP_DUMB` | `0xb3` | synthetic mmap offset token |
| `DRM_IOCTL_MODE_DESTROY_DUMB` | `0xb4` | clears scanout, unrefs, frees |

* Dumb buffers: width and height `1..=4096`, `bpp == 32`, `flags == 0`,
  pitch exactly `width * 4`, size `<= 16 MiB`, contiguous PMM pages. At most
  **8** live buffers and **16** mapping records.
* `MAP_DUMB` returns a token in the range starting at
  `0x0000_0001_0000_0000` with a 64 GiB stride; it is never a physical
  address. `mmap(fd, token, size, PROT_READ|PROT_WRITE, MAP_SHARED)` maps the
  buffer's pages into the caller's address space with `SHARED`, so address
  space teardown does not free pages behind the buffer's back.
* `DIRTYFB` and a flag-less `PAGE_FLIP` both transfer the buffer to the host,
  flush it and bind it to scanout 0. `SETCRTC` with `fb_id = 0` disables
  scanout. `PAGE_FLIP` with `EVENT` or `ASYNC` returns `EINVAL`; there is no
  vblank/event delivery.
* `DESTROY_DUMB` unmaps only mappings in the caller's PML4 and returns
  `EBUSY` if another address space still maps the buffer. Fork duplicates
  mapping records so a parent cannot free pages a child still maps.
* A process that exits without destroying a dumb buffer leaks a bounded slot
  and its pages. This is deliberate: a leaked handle must never leave a
  dangling PTE. There is no per-file DRM private object/destructor.

The render node rejects `MODE_*`, dumb-buffer, `SETCRTC`, `DIRTYFB` and
`PAGE_FLIP` requests with `EACCES`, matching the Linux render-node rule.
Requests outside the implemented set return `ENOTTY` on both nodes.

Evidence: `kernel/src/drm.rs` (`MAX_BUFFERS`, `MAX_MAPPINGS`,
`MAX_DUMB_BYTES`, `MAX_DUMB_DIM`, ioctl dispatch), `kernel/src/devfs.rs`
(`card0`, `renderD128`), `tests/drm/drm_probe.c`, `tests/drm/drm_test.py`.

## GEM, PRIME/dma-buf and sync objects

The GPU path adds a bounded linear GEM allocator and a render-node UAPI
subset. It is not libgbm and it is not a GPU memory manager.

* `FERRUM_GEM_CREATE` (`0xe1`) allocates contiguous PMM pages with formats
  `DRM_FORMAT_XRGB8888` (`0x34325258`) and `DRM_FORMAT_ARGB8888`
  (`0x34325241`), modifier `DRM_FORMAT_MOD_LINEAR` only, width/height
  `1..=4096`, stride aligned up to 64 bytes, `size = stride * height`, at most
  **64 MiB** per object, **128 MiB** total and **16** live objects. Usage
  flags (`SCANOUT`, `RENDER`, `TEXTURE`, `CPU`) are recorded but advisory: the
  backing is ordinary CPU/PMM memory, not a tiled GPU allocation.
* References: a handle owns one reference; every `FERRUM_GEM_MAP` +
  `mmap(MAP_SHARED)`, every exported dma-buf descriptor and every imported
  handle takes its own. `FERRUM_GEM_DESTROY` and `DRM_IOCTL_GEM_CLOSE` drop a
  handle reference. Pages are freed when the last handle, dma-buf, mapping or
  imported alias disappears. Mapping references are released on address-space
  teardown, so a handle may be closed while a mapping or dma-buf stays valid.
* `FERRUM_GEM_INFO` (`0xe2`) reports format, modifier, stride, size, references
  and usage. `FERRUM_GEM_MAP` (`0xe3`) returns a per-object token; the mapping
  is `MAP_SHARED` and must match a live object owned by the caller.
  `FERRUM_GPU_INFO` (`0xe0`) reports feature/capset state, display size, live
  BO count, fences, stage and last error.
* PRIME is same-device and fd-based. `DRM_IOCTL_PRIME_HANDLE_TO_FD` (`0x2d`)
  exports a GEM handle as a new `FD_DMABUF` descriptor; flags may be 0 or
  `DRM_CLOEXEC`. `DRM_IOCTL_PRIME_FD_TO_HANDLE` (`0x2e`) imports a dma-buf fd
  as a new handle that shares the exporter's physical allocation; a
  non-dma-buf fd returns `EINVAL`/`EBADF`. The descriptor supports
  `mmap`, `read`, `write`, `pread64`, `pwrite64`, `dup`, `fork` and
  `SCM_RIGHTS`; `fstat` reports a regular file of the object size. There is no
  `DMA_BUF_IOCTL_SYNC`, scatter-gather attach, cross-device import or
  dma-fence.
* Sync objects: `SYNCOBJ_CREATE/DESTROY/WAIT/RESET/SIGNAL` (`0xbf`, `0xc0`,
  `0xc3`, `0xc4`, `0xc5`), 16 per process. State is real:
  `CREATE_SIGNALED` starts signaled, `SIGNAL`/`RESET` flip it, and `WAIT`
  observes it. `WAIT_ALL` is accepted; other flags return `EINVAL`. A zero
  timeout is a non-blocking poll and returns `ETIMEDOUT` when unmet. A
  positive timeout is converted to PIT milliseconds; a negative ("infinite")
  timeout is still capped at **5 s** so a missed signal cannot wedge the BSP.
  Waits re-check state after every sleep and return `EINTR` on a pending
  signal. There is no syncobj fd, timeline, `SYNCOBJ_TRANSFER` or implicit
  signaling from a render.

Evidence: `kernel/src/drm.rs` (`gem_create_locked`, `mmap_dmabuf`,
`syncobj_*`, `SYNCOBJ_WAIT_MAX_NS`), `kernel/src/{pipe,fdtable,linux}.rs`
(`FD_DMABUF`), `tests/gpu/gpu_probe.c`, `tests/gpu/gpu_test.py`.

## virgl feature probe and 3D clear

When `VIRTIO_GPU_F_VIRGL` is offered and negotiated, the driver probes
`GET_CAPSET_INFO` for indices 0..3 until the device reports no capset, then
downloads each advertised capset with `GET_CAPSET` (bounded to 4000 bytes) and
records a 32-bit FNV-1a hash. Capset ID, version, size and hash are exposed by
`FERRUM_GPU_INFO`; the hash depends on the host virglrenderer/GL version and is
not hard-coded.

`FERRUM_GPU_3D_CLEAR` (`0xe5`) performs exactly one measured operation:

1. `CTX_CREATE` (context id 1, debug name `ferrum`).
2. `RESOURCE_CREATE_3D` (`PIPE_TEXTURE_2D`, `B8G8R8X8_UNORM` or
   `B8G8R8A8_UNORM`, render-target + sampler-view bind, level 0, one layer)
   and `RESOURCE_ATTACH_BACKING` to the GEM object's pages.
3. `CTX_ATTACH_RESOURCE`.
4. `SUBMIT_3D` with a 19-dword virgl stream: create a surface object, set the
   framebuffer state to that surface, and clear the colour. The command
   carries `VIRTIO_GPU_FLAG_FENCE` and a non-zero fence id; the kernel waits
   for used-ring completion and verifies the response fence id.
5. `TRANSFER_FROM_HOST_3D` with the GEM stride and layer stride, reading the
   pixels back into the GEM pages.
6. Samples five pixels (four corners and centre), compares them with the
   requested colour, and sets `FERRUM_GPU_CAP_VERIFIED_PIXELS` only on an
   exact match.
7. `CTX_DETACH_RESOURCE`, `RESOURCE_UNREF`, `CTX_DESTROY`.

The client independently verifies every pixel of the mapped GEM. The result is
copied row-by-row into a KMS dumb buffer and presented so QMP can capture it.
This is a **clear-only** path: no shaders, vertex/index buffers, draws,
textures, multiple render targets, compute, blit, queries, multiple contexts or
shared resources. Direct 3D scanout is not implemented; presentation goes
through the dumb-buffer copy.

Capability bits reported by `FERRUM_GPU_INFO` are `KMS`, `VIRGL_FEATURE`,
`VIRGL_NEGOTIATED`, `CAPSET`, `3D_CONTEXT`, `3D_RESOURCE`, `3D_SUBMIT`,
`3D_TRANSFER`, `FENCE`, `GEM`, `RESOURCE_BLOB`, `CONTEXT_INIT`, `EDID`,
`RESOURCE_UUID`, `VERIFIED_PIXELS`, `RENDER_NODE`, `PRIME`, `SYNCOBJ` and
`DMABUF`. The `RESOURCE_BLOB`, `CONTEXT_INIT`, `EDID` and `RESOURCE_UUID` bits
only report that the device offers the feature; the corresponding commands
are not implemented.

Evidence: `kernel/src/drm.rs` (`probe_capsets`, `gpu_3d_clear`,
`send_submit_3d`, `mark_3d`), `tests/gpu/gpu_test.py`.

## Vulkan loader/ICD probe

FerrumOS has no Vulkan implementation and no Vulkan ICD. The tree does have a
guest gate for a **software** Vulkan stack running through the Linux ABI:

* `compat/vulkan/stage.py` resolves the host `libvulkan.so.1` and lavapipe
  (`libvulkan_lvp.so`) `ldd` closure, rewrites `lvp_icd.json` to guest paths,
  and builds the probe.
* The default test creates a dedicated 512 MiB FerrumFS2 `/disk` containing
  the loader, lavapipe, the closure and `vkprobe`; a `--fast-disk` variant
  boots a kernel-only IDE image and attaches the data disk as virtio-blk.
* `tests/vulkan/vkprobe.c` is dynamically linked and runs via
  `linux-dyn /disk/bin/vkprobe`. It sets `VK_DRIVER_FILES`/`VK_ICD_FILENAMES`
  itself and prints loader version, instance result, physical-device count,
  name, type and API version. V0 accepts a positive device count whose name
  starts with `llvmpipe` and whose type is CPU, loader >= 1.3, clean exit 0.
* `tests/vulkan/vkcompute.c` plus the checked-in SPIR-V assembler
  `tests/vulkan/spirv_compute.py` implement the compute probe: instance,
  device, queue, host-visible storage buffer, descriptor set, compute
  pipeline, two dispatches with patterns `i * 2654435761 + seed`, a fence, and
  a check that the second 32-invocation dispatch leaves words 32..63 of the
  first pattern unchanged. `make test-vulkan-compute` is the gate.
* V0 enumeration is the primary loader/ICD gate. V1 compute is implemented
  but no pass transcript is checked in; treat V1 as unverified until a passing
  log exists.

This proves loader/ICD discovery and enumeration inside FerrumOS through the
Linux ABI. It does not create a guest Vulkan device, queue, swapchain, shader,
pipeline or rendered pixel through a FerrumOS GPU driver, and it does not use
virtio-gpu or Venus. Lavapipe is a CPU implementation, not hardware Vulkan.

Evidence: `compat/vulkan/stage.py`, `tests/vulkan/vkprobe.c`,
`tests/vulkan/vkcompute.c`, `tests/vulkan/spirv_compute.py`,
`tests/vulkan/vk_test.py`, `Makefile` (`test-vulkan`, `test-vulkan-compute`).

## Compositor and desktop integration

The native Wayland compositor (`user/wayland/`) is the only in-tree consumer
of the KMS node for presentation. `user/wayland/drm.rs` is a raw-UAPI client:
`VERSION`, `GET_CAP`, `GETRESOURCES`, `GETCONNECTOR`, `GETCRTC`, `SETCRTC`,
`CREATE_DUMB`, `MAP_DUMB`, `DIRTYFB`, `DESTROY_DUMB`. It allocates one
CPU-written XRGB8888 dumb buffer at the connector mode, composites client
`wl_shm` surfaces in software, and presents dirty rectangles with `DIRTYFB`.
There is no libdrm, GBM, EGL, GL, Vulkan, dmabuf, fence or page-flip event.

The native desktop is an ordinary Wayland client of the in-tree compositor;
it does not touch DRM or the kernel framebuffer. The legacy GUI draws into
the firmware framebuffer through `SYS_FB_MAP`. `make test-desktop` runs the
compositor on q35 with virtio-gpu and asserts pixel output,
focus/raise/drag/resize and maximise through QMP screenshots.
`make test-gui`/`test-gui-uefi` cover the legacy framebuffer desktop;
`make test-wayland-native` covers the compositor with native and libwayland
clients.

Evidence: `user/wayland/drm.rs`, `user/wayland/compositor.rs`,
`tests/desktop/desktop_test.py`, `tests/wayland/`, `user/gui/gfx.rs`.

## Screenshot evidence

All captures are real QEMU framebuffer/QMP captures from automated gates, not
mock-ups.  The dated 2026-11-24 gallery (32 PNGs with `SHA256SUMS`, rebuilt
from main `49ddb5f6`) is in
[`tests/screenshots/evidence-2026-11-24/`](../tests/screenshots/evidence-2026-11-24/);
see [`tests/screenshots/README.md`](../tests/screenshots/README.md) for the
per-gate manifest.  Selected frames live under `docs/` as `screenshot.png`
(BIOS boot console), `screenshot-gui.png` / `screenshot-gui-bios.png` (legacy
desktop), `screenshot-desktop.png`, `screenshot-desktop-about.png`,
`screenshot-desktop-maximize.png`, `screenshot-terminal.png` (native
desktop/compositor), `screenshot-browser.png` / `screenshot-browser-tls.png`,
`screenshot-wayland-native.png` / `screenshot-wayland-subsurface.png`
(compositor clients), `screenshot-gtk3.png` / `screenshot-gtk4.png`
(host-toolkit windows over the shipped compositor) and
`screenshot-drm-virtio.png` / `screenshot-drm-fallback.png` (KMS dumb-buffer
scanout and the no-GPU VBE fallback).

Graphics-specific gates write:

* `make test-drm`: `build/drm-virtio.ppm` (and `.png`) with four colour
  quadrants plus a magenta centre on a dumb buffer at the connector mode, and
  `build/drm-fallback.ppm`/`.png` proving the VBE console without a GPU.
* `make test-gpu`: `build/gpu-bios-software.ppm`/`.png` (CPU-painted GEM
  presented through KMS, quadrants plus a yellow dma-buf marker),
  `build/gpu-bios-virgl.ppm.x11.png` (Xvfb root capture: magenta virgl scanout
  plus the dma-buf marker; QMP `screendump` itself rejects the GL scanout on
  this QEMU build, so the harness records the X11 fallback explicitly),
  `build/gpu-bios-absent.ppm`/`.png` (VBE text without a GPU), and
  `build/gpu-host-matrix.txt` for the backend matrix.
* `make test-desktop`/`test-wayland-native`: `build/desktop-*.ppm`/`.png` and
  `build/wayland-*.ppm`/`.png` frames.
* `make screenshot`: `build/screenshot.ppm`/`.png` after `uname`.

The GPU harness records the host backend matrix before booting guests. On this
host `virtio-gpu-gl-pci` starts only with `-display gtk,gl=on` under Xvfb with
`LIBGL_ALWAYS_SOFTWARE=1`; `-display none` and `-display egl-headless` are
refused because no host DRM render node is available. This is a host property;
the guest `/dev/dri/renderD128` is unrelated to the host render node.

Evidence: `tests/drm/drm_test.py`, `tests/gpu/gpu_test.py`,
`tests/desktop/desktop_test.py`, `Makefile`.

## Limits and non-goals

* **No hardware GPU claim.** No Intel/AMD/NVIDIA driver, no firmware GPU
  initialisation, no BAR resizing, no IOMMU, no power management, no physical
  GPU validation. QEMU TCG with software virglrenderer/Mesa llvmpipe is the
  only tested environment.
* **No GBM, EGL, GLES, OpenGL, Vulkan or wgpu.** The "GBM-like" allocator is
  a FerrumOS private buffer object that provides linear XRGB/ARGB memory and
  CPU mapping only.
* **No Vulkan runtime, driver, ICD or WSI.** V0 is Linux-ABI loader/ICD
  enumeration; V1 is an unverified compute probe. There is no offscreen
  graphics, windowed swapchain, WSI integration or GPU-backed Vulkan.
* **PRIME is same-device and fd-based.** No cross-device dma-buf, no
  dma-buf attach/scatter-gather, no `DMA_BUF_IOCTL_SYNC`, no dma-fence,
  sync_file or timeline syncobj. Syncobj state is real but not attached to a
  GPU submission.
* **No 3D when VIRGL is absent.** `FERRUM_GPU_3D_CLEAR` returns
  `EOPNOTSUPP` without sending a 3D command; GEM, PRIME and syncobj still
  work.
* **The render node is a bounded UAPI subset**, not a full DRM render node:
  no DRM master/auth/lease, GPU scheduler, per-file DRM context, reset,
  hotplug, multiple CRTCs, hardware cursor planes, vblank/event delivery or
  atomic modesetting; the CPU compositor has a software cursor overlay.
* **3D scope is one clear.** No shader/pipeline, draw, vertex/index buffer,
  texture sampling, multiple render targets, compute, blit, query or resource
  sharing. Blob resources, context-init and EDID are detected, not used.
* **The allocator is contiguous and bounded.** Large BOs can fail with
  `ENOMEM`; there is no scatter-gather backing, page cache, swap or reclaim.
  Leaked handles consume a bounded slot.
* **No display hotplug.** The connector mode is fixed at probe time; there is
  no EDID read, no output change event and no udev/netlink integration.
* **The native console does not present through virtio-gpu.** It remains a
  firmware-framebuffer consumer; only the DRM client and compositor use KMS.
* **No compositor GPU acceleration.** The in-tree compositor uses CPU XRGB
  composition and CPU-visible dumb buffers; it does not use GEM, PRIME,
  virgl or any GPU 3D path.

## Evidence

* `kernel/src/frame.rs` is the page/frame database, not a graphics module;
  the framebuffer code is `kernel/src/console.rs` and `kernel/src/font.rs`.
* `kernel/src/drm.rs` — virtio-gpu transport, KMS, dumb buffers, GEM/PRIME/
  syncobj, render-node gate, capset probe, virgl clear.
* `kernel/src/devfs.rs` — `/dev/dri/card0`, `/dev/dri/renderD128`.
* `kernel/src/syscall.rs` — `SYS_FB_INFO`/`SYS_FB_MAP`.
* `boot/stage2.S`, `boot/uefi/loader.c` — VBE/GOP mode selection.
* `tests/drm/`, `tests/gpu/`, `tests/vulkan/`, `tests/desktop/`,
  `tests/wayland/`, `tests/browser/` (browser rendering is [BROWSER](BROWSER.md)).
* `Makefile` — `test-drm`, `test-gpu`, `test-vulkan`, `test-vulkan-compute`,
  `test-gui`, `test-gui-uefi`, `test-desktop`, `test-wayland-native`,
  `screenshot`.
