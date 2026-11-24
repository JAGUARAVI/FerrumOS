# Vulkan on FerrumOS: feasibility, prerequisites and staged plan

Status: **V0 loader/ICD enumeration is verified through the Linux ABI.**
FerrumOS itself still has no Vulkan API or GPU driver, and V1 compute is
host-blocked.  This document records the measured state, exact gaps and the
staged program.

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
kernel reporting `linux-dyn: pid N exited (0)`.

**V0 PASS (2026-11-23, fast-disk).** The IDE-embedded FFS2 image is too slow
under QEMU: IDE PIO emulation moves about 100 KiB/s even with the `atafast`
kernel's `rep insw` (19 MB in 3:41), because QEMU emulates each PIO word.  The
`--fast-disk` variant boots a kernel-only 64 MiB IDE image and attaches the
existing hybrid image as a second **virtio-blk** drive; the kernel's boot scan
auto-mounts the FFS2 at `/disk` over DMA.  The guest then printed:

```
virtio-blk: vd0 at PCI 00:04.0 1572864 sectors x 512 B, flush=1 ro=0 probe=ok
disk: FerrumFS2 mounted at /disk (512 MiB, 82008 blocks free)
linux-dyn: pid 2 started (/disk/bin/vkprobe)
VK-PROBE-LOADER 1.3.275
VK-PROBE-INSTANCE result=0
VK-PROBE-DEVICES count=1 result=0
VK-PROBE-DEV 0 name="llvmpipe (LLVM 20.1.2, 128 bits)" type=CPU api=1.4.318 driver=104865800
VK-PROBE-OK devices=1 name="llvmpipe (LLVM 20.1.2, 128 bits)" api=1.4.318 type=CPU
linux-dyn: pid 2 exited (0)
```

The gate printed `VULKAN-V0: PASS`.  The run used the existing
`build/kernel.bin` (20:41, before the A127 security merge); the Vulkan path
does not depend on A127, and a post-A127 rebuild/rerun is the remaining
current-main confirmation.  This is loader/ICD enumeration only: no Vulkan
device, queue, swapchain, shader, pixel, GPU or Venus claim.

**Load cost / page cache.** At 3:41 the fast-disk run had read 169 MB (later
236 MB) for a 143 MB closure, because the 32 MiB page cache evicts and
re-reads mapped pages.  The audit P1 #2 PA-hash/eviction-list remains a
worthwhile kernel optimization, but it is no longer a V0 blocker: the gate
passes in a few minutes.  The IDE baseline read 127 MiB in about 20 minutes
and produced no marker in 3600 s; `atafast` remains a real-hardware PIO
optimization, not a TCG fix.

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

## 8.1 Host RTX 4060 Vulkan baseline (2026-11-24)

The real-GPU laptop is reachable at `jaguar@100.116.115.73` over Tailscale
(`zephyrus-g14-cachyos`).  It has an RTX 4060 Laptop GPU (driver 615.78.08),
KVM, QEMU 11.1.2, virglrenderer 1.3.0 with the Venus protocol, and the NVIDIA
Vulkan ICD (`api_version` 1.4.351).  This is a **host** Vulkan baseline, not
FerrumOS guest Vulkan.

Host probe and compute results, using the checked-in
`tests/vulkan/vkprobe.c` and `vkcompute.c` against
`/usr/share/vulkan/icd.d/nvidia_icd.json`:

```text
VK-PROBE-LOADER 1.4.363
VK-PROBE-DEV 0 name="NVIDIA GeForce RTX 4060 Laptop GPU" type=DISCRETE_GPU api=1.4.351
VK-COMPUTE-DEVICE name="NVIDIA GeForce RTX 4060 Laptop GPU" type=DISCRETE_GPU api=1.4.351
VK-COMPUTE-OK pattern=A count=64 seed=12345678
VK-COMPUTE-OK pattern=B count=32 seed=9e3779b9
VK-COMPUTE-TAIL-OK unchanged=32
VK-COMPUTE-PASS
```

This exposed a real probe bug: the V1 code dispatched pattern B as `COUNT/2`
(32) workgroups of 64 invocations, so words 32..63 were overwritten.  The
fix (commit `69fc0a6c`) dispatches one 32-invocation workgroup; the SPIR-V
also validates with `spirv-val`.  The same corrected probe now passes on the
RTX 4060.

**Guest blocker:** FerrumOS has a bounded virtio-gpu KMS driver but no
Venus context, no virtio-gpu Vulkan transport, no blob-resource/fence path and
no guest Vulkan ICD; `docs/DRM_KMS.md` lists no GBM/EGL/GLES/Vulkan.  The V0/V1
guest tests therefore still exercise lavapipe (CPU llvmpipe), not the RTX
4060.  No guest GPU/Venus/WSI claim is made.  The next real-GPU step is the
Venus transport (`VIRGL_RENDER_MODE_VENUS`, blob resources/fences, guest ICD)
and then a guest compute test on this laptop over KVM.

## 9. Non-claims

This document does not claim Vulkan support, GPU acceleration, Vulkan CTS
conformance, hardware validation, a Vulkan window, Firefox/WebKit GPU use, or
that lavapipe is a hardware driver.  Lavapipe is a CPU implementation; it is
useful for API/loader/WSI bring-up and correctness tests, not performance.
