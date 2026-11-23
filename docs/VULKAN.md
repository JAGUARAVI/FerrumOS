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

## 7. V0 implementation

V0 is now implemented (the guest gate is the remaining evidence):

| Artifact | Purpose |
|---|---|
| `compat/vulkan/stage.py` (wrapper `stage.sh`) | resolves the real `ldd` closure of `libvulkan.so.1` + `libvulkan_lvp.so`, copies it under SONAME names into a cached stage tree, rewrites `lvp_icd.json` to guest paths, builds the probe |
| `tests/vulkan/vkprobe.c` | dynamic Linux-ABI probe: loader version, instance, physical-device enumeration, name/type/API markers |
| `tests/vulkan/vk_test.py` | creates a dedicated 512 MiB FerrumFS2 `/disk` from the stage tree, wraps it into `build/vulkan-bios.img`, boots BIOS, runs `linux-dyn /disk/bin/vkprobe`, asserts the markers and clean exit |
| `make test-vulkan` | the gate |

Guest layout (the stage tree maps 1:1 onto `/disk`):

```
/disk/bin/vkprobe
/disk/lib/libc.so.6
/disk/lib64/ld-linux-x86-64.so.2
/disk/usr/lib/x86_64-linux-gnu/<loader + lavapipe + SONAME closure>
/disk/vulkan/lvp_icd.json
/disk/usr/share/vulkan/icd.d/lvp_icd.json
```

The probe sets `VK_DRIVER_FILES`/`VK_ICD_FILENAMES` itself, so the gate does
not depend on guest shell environment support.  The image is cached by a hash
of the closure metadata, probe source, ICD manifest and compiler version; the
190.2 MiB stage is 33 libraries.

Host-side validation (not guest evidence): running the staged loader and probe
against the host ICD prints `VK-PROBE-LOADER 1.3.275`,
`VK-PROBE-DEVICES count=1 result=0`, `name="llvmpipe (LLVM 20.1.2, 256 bits)"`,
`api=1.4.318`, `type=CPU` and exits 0.

The guest gate requires exactly that enumeration inside FerrumOS, with the
kernel reporting `linux-dyn: pid N exited (0)`.  Until that log exists, V0 is
**not** passed.

**Fast-disk V0 (DMA data disk).** The normal V0 image embeds the FFS2 closure
on the IDE disk.  QEMU's IDE PIO emulation moves only about 100 KiB/s of guest
data even after the `atafast` kernel replaces 256 `inw`s per sector with
`rep insw` (measured 19 MB in 3:41 via QEMU `rchar`).  The test therefore has
a `--fast-disk` variant: boot a kernel-only 64 MiB IDE image and attach the
existing hybrid image as a second **virtio-blk** drive.  The kernel's boot scan
auto-mounts the virtio FFS2 at `/disk`, so the 137 MiB closure is paged in
over DMA instead of PIO.  This is a TCG test-bench fix, not a hardware or
performance claim; real hardware still uses the ATA/AHCI paths.

The first fast-disk run booted, auto-mounted the virtio FFS2 at `/disk`, and
reached `vkprobe`.  At 3:41 QEMU had read 169 MB, *more* than the 143 MB
closure, because the 32 MiB page cache is evicting and re-reading mapped
pages.  The remaining V0 wall is therefore the page-cache capacity/eviction
path (ledger audit P1 #2), not the disk.  The probe did not print a marker in
that window; a PA hash + eviction list (or a larger cache) is the next kernel
change to test, separately from the V0 gate itself.

**Guest result (2026-11-23):** the guest booted and the kernel logged
`linux-dyn: pid 2 started (/disk/bin/vkprobe)`, but no probe marker appeared
within 3600 s and the child did not exit.  The loader never reached `main`:
the 137 MiB lavapipe/LLVM closure was still being paged in (127 MiB read in
about 20 minutes, ~100 KiB/s) on the single-word ATA PIO path.  This is a
load-throughput blocker, not an ICD/loader rejection.  The `atafast` branch
(`rep insw/outsw`) has `test-ffs2` PASS; the A/B rerun uses
`FERRUM_VULKAN_KERNEL=<atafast>/build/kernel.bin`.

**Measured load cost (2026-11-23):** the first guest run read 127 MiB of the
137 MiB closure in about 20 minutes (~100 KiB/s) on the single-word ATA PIO
path, before relocation processing.  The `atafast` branch replaces the 256
port instructions per sector with `rep insw/outsw`; `tests/vulkan/vk_test.py`
honours `FERRUM_VULKAN_KERNEL=<path>` so the same guest image can be A/B-tested
against that kernel.  The default probe timeout is 3600 s and the gate writes
its transcript even on failure.

## 8. V1 (headless compute): implemented, host-blocked

V1 is implemented but **not passed**:

| Artifact | Purpose |
|---|---|
| `tests/vulkan/spirv_compute.py` | checked-in SPIR-V 1.0 assembler (no host glslang needed); `spirv-val` clean |
| `tests/vulkan/vkcompute.c` | instance/device/queue, host-visible storage buffer, descriptor set, compute pipeline, two dispatches, fence, exact u32 verification |
| `tests/vulkan/vk_test.py --compute` | V1 gate (same staged image as V0) |
| `make test-vulkan-compute` | the gate |

The probe checks two patterns (`i * 2654435761 + seed`) and that the second
32-invocation dispatch leaves words 32..63 of the first pattern unchanged.

**Host-side blocker (2026-11-23):** lavapipe 25.2.8 / LLVM 20.1.2 crashes in a
JIT worker thread on the first dispatch with a write fault at a page
boundary.  Reproduced with our validated module, a
`glslangValidator`-generated reference module, and the trivial
`data[gl_global_invocation_id.x] = 7u` shader.  `LP_NUM_THREADS=0/1`,
`LP_NATIVE_VECTOR_WIDTH=64/128`, `LP_DEBUG=nopt`, a disabled Mesa shader
cache and unmapping the buffer during dispatch do not change it.  Instance,
device, buffer, shader module and compute pipeline creation all succeed; the
fault occurs at the first fence wait.  SwiftShader is not installed and the
Ubuntu archive used here has no package for it.

Therefore the V1 guest gate is **not run/claimed** until a working software
ICD is available.  Smallest next step: stage SwiftShader (or a newer/older
Mesa lavapipe) and rerun `make test-vulkan-compute`.  The guest itself does not
need a kernel change for V1.

## 9. Non-claims

This document does not claim Vulkan support, GPU acceleration, Vulkan CTS
conformance, hardware validation, a Vulkan window, Firefox/WebKit GPU use, or
that lavapipe is a hardware driver.  Lavapipe is a CPU implementation; it is
useful for API/loader/WSI bring-up and correctness tests, not performance.
