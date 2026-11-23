# DRM/KMS M1: virtio-gpu and `/dev/dri/card0`

FerrumOS M1 exposes a **bounded, polled virtio-gpu 1.0 KMS device** to Linux
userspace.  It is the prerequisite for a future GBM/EGL/Wayland backend, not a
Wayland/GBM/EGL implementation.  The native VBE console and desktop do not use
this path and are unchanged when the device is absent.

## What is implemented

* PCI discovery of QEMU `virtio-gpu-pci` (`1af4:1050`, class `0x03`); the
  legacy ID (`1af4:1010`) is recognised but modern virtio 1.0 capability
  layout is required.
* Modern virtio PCI common/notify capability validation, checked BAR mapping
  into the kernel device window with `PCD` (uncached), one control queue
  (`queue 0`), a two-descriptor command/response chain, polled used-ring
  completion with a 500 ms bound, and no MSI/MSI-X.
* `GET_DISPLAY_INFO`, `RESOURCE_CREATE_2D`,
  `RESOURCE_ATTACH_BACKING` (one contiguous backing entry),
  `SET_SCANOUT`, `TRANSFER_TO_HOST_2D`, `RESOURCE_FLUSH` and
  `RESOURCE_UNREF`.
* Synthetic devtmpfs nodes `/dev/dri/card0` (char major 226, minor 0) and
  `/dev/dri/renderD128` (226:128), created only when the GPU is present.  The
  existing `/dev` VFS snapshot still has no hotplug, udev or netlink.
* One virtual connector (`0x30`), encoder (`0x20`) and CRTC (`0x10`); the mode
  comes from the device display info and is advertised as preferred.
* Linux DRM ioctls:
  * `DRM_IOCTL_VERSION`
  * `DRM_IOCTL_GEM_CLOSE`
  * `DRM_IOCTL_GET_CAP` (`DUMB_BUFFER`, `DUMB_PREFERRED_DEPTH`, `PRIME`,
    `SYNCOBJ`)
  * `DRM_IOCTL_PRIME_HANDLE_TO_FD` / `PRIME_FD_TO_HANDLE`
  * `DRM_IOCTL_SYNCOBJ_CREATE` / `DESTROY` / `WAIT` / `RESET` / `SIGNAL`
  * `DRM_IOCTL_MODE_GETRESOURCES`
  * `DRM_IOCTL_MODE_GETCONNECTOR`
  * `DRM_IOCTL_MODE_GETCRTC`
  * `DRM_IOCTL_MODE_GETENCODER`
  * `DRM_IOCTL_MODE_CREATE_DUMB`
  * `DRM_IOCTL_MODE_MAP_DUMB`
  * `DRM_IOCTL_MODE_DESTROY_DUMB`
  * `DRM_IOCTL_MODE_DIRTYFB`
  * `DRM_IOCTL_MODE_SETCRTC` (synchronous; `fb_id = 0` disables scanout)
  * `DRM_IOCTL_MODE_PAGE_FLIP` with `flags == 0` only (synchronous commit, no
    vblank/event delivery); `EVENT`/`ASYNC` return `EINVAL`
* The render node (`renderD128`) accepts the generic/render ioctls above but
  rejects `MODE_*` and dumb-buffer requests with `EACCES`, matching the Linux
  render-node permission rule.  Unknown requests return `ENOTTY` on both
  nodes.
* `mmap(fd, dumb_offset, size, PROT_READ|PROT_WRITE, MAP_SHARED)` maps the
  dumb buffer's PMM pages into the high Linux arena.  Pages are marked
  `SHARED`, so address-space teardown never frees them behind the buffer's
  back.  The map offset is a synthetic token (`0x100000000 + slot * 0x100000000`);
  it is never a physical address.
* `DIRTYFB` (or a flag-less page flip) transfers the buffer, flushes it and
  binds scanout 0.  The test proves the pixels with a QEMU QMP `screendump`.

## Bounds, errors and ownership

* Dumb buffers: width/height `1..=4096`, `bpp == 32`, `flags == 0`, size
  `<= 16 MiB`, tight `pitch = width * 4` (the virtio-gpu 2D transfer has no
  stride field), contiguous PMM pages.
* At most 8 live buffers and 16 mapping records.  A handle is a monotonically
  increasing integer scoped to the creating thread group; invalid handles
  return `ENOENT`, bad flags/geometry return `EINVAL`, allocation failure
  returns `ENOMEM`.
* All user pointers and array counts go through the checked Linux copy
  helpers; counts are clamped to 64 entries.
* `DESTROY_DUMB` clears scanout, unrefs the host resource, unmaps only
  mappings in the caller's PML4 and frees the pages.  A mapping in another
  address space makes it return `EBUSY`.  Fork duplicates the mapping records
  so a parent cannot free pages a child still maps.
* A process that exits without destroying a buffer leaks its bounded slot and
  pages; there is no per-file DRM private object/destructor yet.  This is
  deliberate: a leaked handle must never leave a dangling PTE.

## Explicit non-goals

No GBM, EGL, GLES, Vulkan, llvmpipe, general GPU 3D/virgl (only the measured
clear path in `docs/GRAPHICS_GPU.md`), cross-device PRIME/dma-buf, dma-fence,
syncobj timeline, DRM master/auth/lease, hotplug, cursor plane, multiple
CRTCs/connectors, vblank events, hardware GPU drivers, physical-GPU claim,
Wayland compositor, libinput/libxkbcommon, X11/XWayland, udev netlink, or
session manager.  The native console still uses VBE and does not present
through virtio-gpu.

The separate GPU M1 work in `docs/GRAPHICS_GPU.md` adds a feature/capset
probe, a software GBM-like linear GEM allocator, a bounded
`/dev/dri/renderD128` UAPI subset (GEM close, PRIME handle<->fd, binary sync
objects) and one measured virgl clear path (with a synchronous virtio-gpu
command fence and transfer readback) on top of this KMS front end.  It still
has no GBM/EGL/GLES/Vulkan API, no cross-device dma-buf, no dma-fence and no
compositor integration; it does not change this document's 2D KMS limits.

## Test

```
make test-drm
```

`tests/drm/drm_test.py` builds the static glibc `tests/drm/drm_probe.c`, injects
it as `/disk/bin/drmprobe`, and boots a copy of the BIOS image twice:

1. `-vga none -device virtio-gpu-pci`: checks the KMS object graph and errors,
   creates and maps a 1280x800 dumb buffer, paints red/green/blue/white
   quadrants plus a magenta centre, commits with `DIRTYFB`, captures the QMP
   `screendump` and checks pixel colours, tests event-flip rejection and the
   synchronous flip, then destroys the buffer.  Evidence:
   `build/drm-virtio.ppm` / `build/drm-virtio.png`.
2. `-vga std` without virtio-gpu: `/dev/dri/card0` must not exist (`ENOENT`),
   and the VBE console screenshot must still contain text.  Evidence:
   `build/drm-fallback.ppm` / `build/drm-fallback.png`.

The probe exits 0 only when every check passes.  QEMU 8.2 TCG is the test
bench; this does not establish physical GPU support.

## GPU M1 additions (separate document)

`docs/GRAPHICS_GPU.md` describes the GPU feature/capset probe, the private
`FERRUM_GEM_*` / `FERRUM_GPU_3D_CLEAR` ioctl subset, the bounded software
GBM-like GEM allocator, the render node `/dev/dri/renderD128`, PRIME
handle<->fd export/import with refcounted GEM allocations, binary sync
objects, and the measured virgl clear + fence + `TRANSFER_FROM_HOST_3D`
pixel-verification path.  Run it with:

```
make test-gpu
```

There is still no GBM/EGL/GLES/Vulkan API, no cross-device dma-buf, no
dma-fence/syncobj-fd/timeline object and no compositor integration.
