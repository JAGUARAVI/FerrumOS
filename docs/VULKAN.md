# Vulkan on FerrumOS: feasibility, prerequisites and staged plan

Status: **no Vulkan API is implemented or claimed.**  This document records the
measured host/guest state, the exact kernel and userland gaps, and a staged
program with a first milestone that can start immediately.

## 1. What exists today

- `/dev/dri/card0` (KMS) and `/dev/dri/renderD128` (render node), GEM
  allocations, same-device PRIME handle→fd→handle, `mmap`/`read`/`write` on a
  dma-buf fd, and **software** sync objects with bounded wait
  (`docs/GRAPHICS_GPU.md`, A101/A121).
- A virgl `VIRTIO_GPU_F_VIRGL` path: 3D context, 3D resource, fenced
  `SUBMIT_3D` clear and `TRANSFER_FROM_HOST_3D` readback.  It is a measured
  bring-up, not a GL/Vulkan implementation.
- No GBM, EGL, GLES, OpenGL, Vulkan, wgpu or Mesa integration.
- No dma-fence attached to rendering, no timeline syncobj, no
  `dma_buf_attach`/scatter-gather, no cross-device PRIME, no GPU virtual
  memory or per-context command submission beyond the clear ioctl.
- Native userland is static `ET_EXEC` with no dynamic linker; the Linux ABI
  has `ld-linux`/glibc and file-backed mmap, and is the interim path for
  dynamic Vulkan binaries.

## 2. Host capability measured 2026-11-23

| Item | Result |
|---|---|
| Vulkan loader | `libvulkan.so.1.3.275` (`libvulkan-dev` present) |
| ICDs | `lvp` (lavapipe), `intel`, `radeon`, `nouveau`, `asahi`, `gfxstream`, `virtio` |
| lavapipe probe | `vkCreateInstance` + enumerate: **devices=1**, `llvmpipe (LLVM 20.1.2, 256 bits)`, API **1.4.318**, type CPU |
| lavapipe closure | `libLLVM.so.20.1` (137 MiB), `libdrm`, `libX11/xcb`, `libwayland-client`, `libstdc++`, `libgcc_s`, `libzstd`, `libexpat`, `libz` |
| QEMU | 8.2.2; `virtio-gpu-gl-pci` needs `gtk,gl=on` + Xvfb; **no Venus property**; virglrenderer 1.0.0 exposes `VK_MESA_venus_protocol` but QEMU does not expose it |
| WSI | host Wayland/XCB libs exist; guest compositor has `wl_shm`/xdg-shell but no `wl_drm`/dmabuf |

The `vkprobe` used for the table is a ~40-line C program: create instance,
enumerate physical devices, print name/type/API.  It confirms a working
software Vulkan stack exists on the host, not in FerrumOS.

## 3. What a real Vulkan stack requires

1. **Loader + ICD manifest** (`libvulkan.so.1`, `*.json`, dispatch, layers).
2. **ICD runtime**: instance/physical-device/device, queues, memory
   heaps/types, buffers/images, command buffers, descriptor sets, pipelines,
   render passes/dynamic rendering, queries, fences/semaphores/events/timeline
   semaphores.
3. **Shader path**: SPIR-V consumption and validation; a compiler or
   precompiled SPIR-V.  Lavapipe compiles through LLVM; a native driver needs
   its own compiler/backend.
4. **Kernel GPU UAPI**: GEM/BO allocation and mapping, dma-buf
   attach/import/cross-device, **dma-fence/timeline syncobj**, GPU virtual
   memory, per-context command submission, residency, cache coherency and
   context isolation.
5. **WSI**: a surface/swapchain integration (`VK_KHR_wayland_surface`,
   `VK_KHR_xcb_surface`, `VK_KHR_display` or a headless extension) plus
   present/fence semantics.
6. **Conformance**: Vulkan CTS or a documented subset; otherwise only API
   bring-up is claimed.

## 4. Gap matrix

| Layer | Current | Needed for software/headless Vulkan | Needed for GPU/windowed Vulkan |
|---|---|---|---|
| Loader/ICD | none | stage host loader + lavapipe + closure | native/static loader or Linux ABI |
| CPU backend | host lavapipe works | guest stage + syscalls (`dlopen`, mmap, futex, eventfd) | — |
| DRM UAPI | render node, GEM, PRIME, software syncobj | none for lavapipe headless | dma-fence/timeline, dma-buf attach, GPU VM/submission |
| WSI | `wl_shm`/xdg-shell only | none (headless) | `wl_drm`/dmabuf or `VK_KHR_display` |
| Shaders | none | precompiled SPIR-V or host glslang | shader compiler/backend |
| Testing | no Vulkan test | `vkprobe` + compute buffer byte check | offscreen render + WSI pixels + CTS subset |

## 5. Staged plan

### V0 — Loader/device probe via Linux ABI (start now)

Stage `libvulkan.so.1`, `libvulkan_lvp.so`, a guest-path-rewritten
`lvp_icd.json` and the `ldd` closure into `/disk/vulkan`; build a small
dynamically linked `vkprobe` (the host program above) and run it as a Linux
task with `LD_LIBRARY_PATH` and `VK_ICD_FILENAMES`.

Gate: guest prints `devices=1`, `name=llvmpipe`, API ≥1.3; exit 0.  No kernel
change, no window, no GPU claim.  This is the first real Vulkan evidence.

### V1 — Headless compute

Add a compute pipeline with a precompiled SPIR-V shader that writes a known
pattern into a storage buffer; read it back through a host-mapped buffer and
compare exact bytes.  This exercises instance/device, queue, command buffer,
descriptor set, memory, submission and fence.

Gate: host-verified 256-byte pattern and a second dispatch with a different
pattern; `vkQueueWaitIdle`/fence timeout is bounded.

### V2 — Offscreen graphics

Render pass + graphics pipeline + triangle/clear to an offscreen image,
read back and compare pixels; optionally save a PNG.  No swapchain yet.

Gate: exact pixel hash for a deterministic scene; no WSI.

### V3 — Windowed WSI

Add `VK_KHR_wayland_surface` + `VK_KHR_swapchain` (or `VK_KHR_display`) and
present to the native compositor.  This requires either `wl_drm`/dmabuf
support in the compositor or a CPU `wl_shm` copy path, and the kernel
dma-buf/fence work if zero-copy is claimed.  Use the native dynamic-linker
work or a Linux-ABI client first.

Gate: a real `WAYLAND-TOPLEVEL`/surface, a presented frame captured by QMP,
and clean exit.  No "Vulkan desktop" claim until this is green.

### V4 — GPU-backed Vulkan

Only after a Vulkan-capable virtio-gpu backend (Venus) or a native GPU
driver: kernel timeline fences, dma-buf attach/cross-device, GPU VM and
command submission, then an ICD backend.  QEMU 8.2/virgl 1.0 as measured here
does **not** expose Venus, so this is not startable in the current test
environment.  A real Intel/AMD/NVIDIA Vulkan driver is a multi-year effort
and is not scheduled.

## 6. When can work start?

- **Immediately:** V0 and V1 (Linux-ABI lavapipe, headless).  They need no
  kernel GPU changes and produce a real Vulkan API/compute result.
- **After V1 and the GPU UAPI milestone:** V2 (offscreen) can start as soon
  as loader/device works; V3 (windowed) additionally needs WSI and, for
  zero-copy, dma-buf attach/fences.  The next kernel GPU gate is therefore
  timeline syncobj/dma-fence + dma-buf attach, not a full driver.
- **Not yet:** GPU-accelerated Vulkan.  It needs a Venus-capable host
  (QEMU/virglrenderer) or a native hardware driver; neither is present.

## 7. First concrete task

1. `compat/vulkan/stage.sh`: stage `libvulkan.so.1`, `libvulkan_lvp.so`,
   `lvp_icd.json` (guest paths) and the `ldd` closure under `/disk/vulkan`.
2. `tests/vulkan/vkprobe.c`: the instance/device enumeration probe, built
   dynamically for the Linux ABI.
3. `tests/vulkan/vk_test.py`: boot BIOS, run
   `LD_LIBRARY_PATH=/disk/vulkan/lib VK_ICD_FILENAMES=/disk/vulkan/lvp_icd.json /disk/vulkan/vkprobe`,
   require `devices=1` and `llvmpipe`, and a clean exit.
4. Only then add the compute shader and the byte comparison.

## 8. Non-claims

This document does not claim Vulkan support, GPU acceleration, Vulkan CTS
conformance, hardware validation, a Vulkan window, Firefox/WebKit GPU use, or
that lavapipe is a hardware driver.  Lavapipe is a CPU implementation; it is
useful for API/loader/WSI bring-up and correctness tests, not performance.
