# Graphics and GPU

FerrumOS has two independent graphics paths. The **firmware framebuffer**
console is used by the kernel log, shell and legacy desktop, and is also
mapped into native userland. The **virtio-gpu DRM/KMS** path is a separate,
optional device exposed as `/dev/dri/card0` and `/dev/dri/renderD128`; the
native Wayland compositor uses it for scanout.

There is no hardware GPU driver, no Vulkan runtime and no GPU compute
implementation.  Two Mesa paths run through the Linux ABI on the render node:

* **softpipe** EGL/GLES2 (`make test-egl`), a CPU-only guest renderer with no
  virgl traffic; and
* **virtio_gpu_dri.so (virgl)** EGL/GLES2 (`make test-virgl`), where the guest
  sends virgl resources and command buffers to QEMU's host virglrenderer and
  reads the host-rendered pixels back through `TRANSFER_FROM_HOST_3D`; and
* the same virgl driver through an EGL **GBM window surface** registered with
  `ADDFB2` and bound to scanout 0 without a guest copy (`make test-egl-gbm`);
  and
* **EGLImage <-> dma-buf interop** on both the surfaceless and GBM platforms
  (`make test-egl-image`): `EGL_MESA_image_dma_buf_export` of a render
  target, `EGL_EXT_image_dma_buf_import` of the exported fd with its real
  fourcc/stride/offset/modifier, `glEGLImageTargetTexture2DOES` sampling,
  a CPU map of the same dma-buf (fresh on a second frame), two GLES2
  contexts switched across two surfaces, a GLES3 context exercising VAOs,
  `glTexStorage2D`, `glVertexAttribIPointer`, `glVertexAttribDivisor` and an
  instanced draw, plus `eglSwapBuffersWithDamageKHR` and `eglSwapBuffers` on
  the GBM window with a front-buffer readback.

The test machine is QEMU 8.2.2 with TCG and no `/dev/kvm`; its virgl backend
is software (virglrenderer + Mesa llvmpipe), so no physical-GPU or Venus claim
is made.  The guest renderer string is `virgl (<host renderer>)` and the
kernel submit counter advances; that is what distinguishes this path from a
local softpipe fallback.  `make test-virgl` reports `VIRGL-SKIP reason=...`
when the host has no openable DRM render node or QEMU cannot initialize
virglrenderer.

Status: framebuffer console **Implemented**; virtio-gpu 2D KMS **Implemented,
Bounded**; primary-node master/auth **Implemented, Bounded**; caps and
read-only plane/property enumeration **Implemented, Bounded**;
GEM/PRIME/syncobj **Implemented, Bounded**; render-node virtgpu UAPI
**Implemented, Bounded**; Mesa softpipe EGL/GLES2 through the Linux ABI
**Implemented, Bounded**; Mesa virgl EGL/GLES2/GLES3 3D through the Linux ABI
**Implemented, Bounded** (host virglrenderer required); GBM linear BO
create/map **Implemented, Bounded**; EGL GBM window surface through the Linux
ABI **Implemented, Bounded**; ADDFB2 direct full-display virgl scanout
**Implemented, Bounded**; Wayland EGL-readback -> `wl_shm`
presentation **Implemented, Bounded**; real `eglinfo` client on virgl
**Implemented, Bounded**; EGLImage <-> dma-buf export/import, multi-context,
GLES3 entry points and GBM `eglSwapBuffersWithDamageKHR`
**Implemented, Bounded** (`make test-egl-image`); Xwayland GLX
`glxinfo`/`glxgears` and GTK3/GTK4 GtkGLArea **Implemented, Bounded** (QMP
pixels; see `tests/gpu/evidence-egl-image-2026-12-05/README.md` for a run
where only the direct-context half was measured); virgl clear and Mesa 3D
submit/readback **Bounded**; Vulkan loader/ICD probe **Implemented via the Linux ABI**;
Vulkan compute **Partial / not verified in this tree**; fence-fd/syncobj
execbuffer, blob/host-visible resources, **GBM PRIME export of a wrapped
texture** (worked around in the kernel by sizing the backing to the whole
image; Mesa's EGL_DRM export metadata is linear/offset 0), dmabuf Wayland
presentation, `EGL_KHR_swap_buffers_with_damage` advertisement on the GBM
platform, integer swap-interval ranges on the GBM platform, llvmpipe-in-guest,
atomic KMS, vblank events, scaling/plane composition, real GPU drivers,
display hotplug and a Vulkan runtime **Not implemented**.

QMP pixel capture of a direct virgl scanout is blocked by QEMU 8.2: the
egl-headless backend leaves every virtio-gpu-gl scanout in `SCANOUT_TEXTURE`
and QMP `screendump` reports `no surface`.  `make test-egl-gbm` therefore
proves the direct binding from the live CRTC/plane framebuffer id, the exact
host resource id, and QEMU's `virtio_gpu_cmd_set_scanout`/`res_flush` trace,
and records the QMP error rather than fabricating pixels.  QMP pixel evidence
for an EGL/GLES2 client remains the 2D softpipe gate `make test-egl`; direct
virgl QMP pixels are not claimed.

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

### Text console on the virtio-gpu scanout

A machine can have **no** linear framebuffer and a virtio-gpu at the same
time: `qemu -vga none -device virtio-gpu-pci`, or a UEFI boot where GOP
selection fails.  The console then has no CPU-visible scanout, and before
this work the display stayed blank until a userland compositor mapped a
buffer.

`drm::init` now detects that combination (`console::fb_geometry().8 == 0`
after the device is usable) and allocates a text surface through the KMS
path it already owns:

* `text_console_attach` allocates one contiguous `width * height * 4` run
  from the PMM, issues `RESOURCE_CREATE_2D` (XRGB8888), `RESOURCE_ATTACH_BACKING`
  and `SET_SCANOUT` for resource `0x00c0ffee` on scanout 0, and returns the
  backing physical address.  The resource id is reserved: client dumb buffers
  use `0x100 + slot` and GEM uses `0x4000 + n`.
* `console::init_drm_text` adopts that page as `Console.fb` with XRGB8888
  masks, so the existing glyph/scroll/dirty-row renderer draws into device
  memory unchanged.  `Console::flush` sends `TRANSFER_TO_HOST_2D` and
  `RESOURCE_FLUSH` for the coalesced dirty pixel-row range on every batch;
  `clear` and the scroll blit mark their whole range.  A transfer that loses
  `DRM_LOCK.try_lock()` stays pending and is retried at the next flush, so
  console output never spins behind a DRM ioctl that is itself waiting on the
  virtio control queue.
* `commit_buffer`/`PAGE_FLIP`/`SETCRTC` mark the text surface off-screen when
  a client buffer becomes the scanout, and `text_console_resume` (called by
  `gui` after the desktop exits) re-takes scanout 0 and repaints the retained
  text grid.

This is a console *sink*, not a general DRM framebuffer console: there is no
double buffering, no damage tracking beyond the text grid, no mode-set from
the console and no interaction with GEM/PRIME.  It also does not change
`SYS_FB_INFO`/`SYS_FB_MAP`, which keep reporting only a firmware
framebuffer.  `make test-console-drm` proves the pixels.

Evidence: `kernel/src/drm.rs` (`text_console_attach`,
`text_console_flush`, `text_console_resume`), `kernel/src/console.rs`
(`init_drm_text`, `adopt_drm_text`, `resume_drm_text`),
`kernel/src/shell.rs` (`start_gui`), `tests/desktop/console_drm_test.py`.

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
render node.  Devtmpfs applies each device row's declared permission bits
(0666 for both), so an unprivileged graphical session can open the render
node `O_RDWR`; the 2026-12-02 DM run caught the old generic 0644 default,
where root rendered virgl but uid 1000 received `EACCES` and fell back to
softpipe.  Applying the table also required tightening two rows that had
been declaring 0666 without ever being exercised: the system console is
0600 (root-only, so a user cannot inject escape/log output into the kernel
monitor) and evdev nodes are 0644 read-only for the compositor.

| Request | nr | Notes |
|---|---|---|
| `DRM_IOCTL_VERSION` | `0x00` | driver name/date/description |
| `DRM_IOCTL_GET_UNIQUE` | `0x01` | bounded PCI bus-ID string; render `EACCES` |
| `DRM_IOCTL_GET_MAGIC` | `0x02` | per-open nonzero magic; render `EACCES` |
| `DRM_IOCTL_GEM_CLOSE` | `0x09` | unknown handle `EINVAL` |
| `DRM_IOCTL_GET_CAP` | `0x0c` | honest bounded capability set (below) |
| `DRM_IOCTL_SET_CLIENT_CAP` | `0x0d` | universal planes accepted; atomic/stereo/aspect rejected |
| `DRM_IOCTL_AUTH_MAGIC` | `0x11` | master authenticates another live client magic |
| `DRM_IOCTL_SET_MASTER` | `0x1e` | one owner at a time; conflict `EACCES` |
| `DRM_IOCTL_DROP_MASTER` | `0x1f` | current master only; otherwise `EINVAL` |
| `DRM_IOCTL_MODE_GETRESOURCES` | `0xa0` | one CRTC/encoder/connector/fb |
| `DRM_IOCTL_MODE_GETCRTC` | `0xa1` | current mode/scanout |
| `DRM_IOCTL_MODE_SETCRTC` | `0xa2` | synchronous; `fb_id = 0` disables; master-gated |
| `DRM_IOCTL_MODE_GETENCODER` | `0xa6` | one virtual encoder |
| `DRM_IOCTL_MODE_GETCONNECTOR` | `0xa7` | connected, preferred mode |
| `DRM_IOCTL_MODE_GETPROPERTY` | `0xaa` | one immutable plane `type` enum |
| `DRM_IOCTL_MODE_GETPROPBLOB` | `0xac` | bounded; no blob properties, `ENOENT` |
| `DRM_IOCTL_MODE_GETFB` | `0xad` | legacy framebuffer description |
| `DRM_IOCTL_MODE_ADDFB` | `0xae` | register a dumb/GEM framebuffer, 32 bpp/depth 24 |
| `DRM_IOCTL_MODE_RMFB` | `0xaf` | remove a framebuffer, releases its GEM reference |
| `DRM_IOCTL_MODE_PAGE_FLIP` | `0xb0` | `flags == 0` only; master-gated |
| `DRM_IOCTL_MODE_DIRTYFB` | `0xb1` | transfer + flush + bind scanout 0; master-gated |
| `DRM_IOCTL_MODE_CREATE_DUMB` | `0xb2` | 32 bpp, tight pitch |
| `DRM_IOCTL_MODE_MAP_DUMB` | `0xb3` | synthetic mmap offset token |
| `DRM_IOCTL_MODE_DESTROY_DUMB` | `0xb4` | clears scanout, unrefs, frees; `EBUSY` while an FB holds it |
| `DRM_IOCTL_MODE_GETPLANERESOURCES` | `0xb5` | one primary plane ID |
| `DRM_IOCTL_MODE_GETPLANE` | `0xb6` | formats and live CRTC/fb binding |
| `DRM_IOCTL_MODE_ADDFB2` | `0xb8` | one-plane XRGB8888, no modifiers; virgl direct scanout |
| `DRM_IOCTL_MODE_OBJ_GETPROPERTIES` | `0xb9` | plane `type` property/value |
| `DRM_IOCTL_MODE_GETFB2` | `0xce` | one-plane framebuffer description |

* Dumb buffers: width and height `1..=4096`, `bpp == 32`, `flags == 0`,
  pitch exactly `width * 4`, size `<= 16 MiB`, contiguous PMM pages. At most
  **8** live buffers and **16** mapping records.
* `MAP_DUMB` returns a token in the range starting at
  `0x0000_0001_0000_0000` with a 64 GiB stride; it is never a physical
  address. `mmap(fd, token, size, PROT_READ|PROT_WRITE, MAP_SHARED)` maps the
  buffer's pages into the caller's address space with `SHARED`, so address
  space teardown does not free pages behind the buffer's back.
* `DIRTYFB` and a flag-less `PAGE_FLIP` transfer a dumb buffer to the host,
  flush it and bind it to scanout 0; for an ADDFB2 virgl resource they bind the
  host texture (when not already bound) and flush it without a guest copy.
  `SETCRTC` with `fb_id = 0` disables scanout. `PAGE_FLIP` with `EVENT` or
  `ASYNC` returns `EINVAL`; there is no vblank/event delivery.
* `DESTROY_DUMB` unmaps only mappings in the caller's PML4 and returns
  `EBUSY` if another address space still maps the buffer, or if an ADDFB
  framebuffer still references it. Fork duplicates mapping records so a
  parent cannot free pages a child still maps.
* A process that exits without destroying a dumb buffer leaks a bounded slot
  and its pages. This is deliberate: a leaked handle must never leave a
  dangling PTE. There is no per-file DRM private object/destructor.

The render node rejects primary-node master/auth, `SET_CLIENT_CAP`, plane and
property enumeration, `SETCRTC`, `DIRTYFB` and `PAGE_FLIP` requests with
`EACCES`, matching the Linux render-node rule.  Dumb-buffer
create/map/destroy are allowed on the render node (Linux allows them; they are
GEM allocations with a CPU mapping, and GBM's `kms_swrast` needs them).
`GET_CAP`, `VERSION`, GEM/PRIME/syncobj, the Linux virtgpu UAPI and the Ferrum
private GPU ioctls stay available. Requests outside the implemented set return
`ENOTTY` on both nodes.

Evidence: `kernel/src/drm.rs` (`MAX_BUFFERS`, `MAX_MAPPINGS`,
`MAX_DUMB_BYTES`, `MAX_DUMB_DIM`, ioctl dispatch), `kernel/src/devfs.rs`
(`card0`, `renderD128`), `tests/drm/drm_probe.c`, `tests/drm/drm_test.py`.

## Primary-node master/auth, caps and plane enumeration

This is a bounded Linux-UAPI subset for one primary node, not a DRM device
lease or session manager.

### Client identity and lifetime

Every open of `card0` or `renderD128` allocates one entry in a **16-entry**
DRM client table. The token is stored in the open file description, so
`dup`, `dup2` and `fork` share one client, and the client is released when the
last descriptor reference is closed. Process teardown closes the descriptor
table, so a dead compositor's master/auth state is released without an explicit
`DROP_MASTER`; a master is never silently leaked. If the table is full the
`open(2)` fails with `ENOMEM` rather than aliasing another client.

The client row records a nonzero 32-bit magic, an `authenticated` flag and the
per-open client-capability flags. There is no per-file GEM handle namespace
change in this milestone: GEM handles remain owner-tagged by thread-group id,
as before.

| Request | card0 contract | renderD128 |
|---|---|---|
| `GET_UNIQUE` | returns `pci:0000:bb:dd.f` including NUL; a short buffer receives the required length and no bytes; a large enough `NULL` buffer is `EFAULT` | `EACCES` |
| `GET_MAGIC` | stable nonzero magic for this open description; repeat calls return the same value; `NULL` is `EFAULT` | `EACCES` |
| `AUTH_MAGIC` | only the current master may authenticate; marks a live target magic authenticated and returns 0 (repeat 0); non-master `EACCES`; zero/unknown magic `EINVAL`; `NULL` `EFAULT` | `EACCES` |
| `SET_MASTER` | first client 0; same client idempotent 0; any other live master `EACCES`; the argument is ignored | `EACCES` |
| `DROP_MASTER` | current master 0; otherwise `EINVAL` | `EACCES` |

There is at most one master for the whole virtio-gpu device. `AUTH_MAGIC`
success is real per-client state, but no implemented ioctl is currently
gated on it: the kernel does not implement the legacy authenticated-only
`ADD_MAP`/`IRQ_BUSID` family. Authenticated state is therefore observable only
through the `AUTH_MAGIC` return contract, not through a second ioctl.

When **no client holds master**, legacy `SETCRTC`, `PAGE_FLIP` and `DIRTYFB`
keep working for every card0 client. This preserves the existing in-tree
compositor and KMS tests, which predate master acquisition. Once a client
holds master, those three write ioctls return `EACCES` for every other card0
client; the master itself passes. Read-only KMS queries, dumb-buffer
create/map/destroy and GEM/PRIME/syncobj are not master-gated. This is a
deliberate M1 rule, not Linux's stricter "KMS writes always require master".
It gives a compositor real exclusivity after it acquires master without
breaking the shipped client. `SET_MASTER` is not restricted by euid or
capability: FerrumOS has no seat/session or login manager yet, and all DRM
nodes are mode `0666`.

### Capabilities and client caps

`GET_CAP` returns the following values on both nodes; an unknown capability is
`EINVAL`. A value of 0 is used wherever the corresponding behavior is absent.

| Capability | Value | Meaning |
|---|---|---|
| `DRM_CAP_DUMB_BUFFER` | 1 | `CREATE/MAP/DESTROY_DUMB` exists on card0 |
| `DRM_CAP_VBLANK_HIGH_CRTC` | 0 | no `WAIT_VBLANK` |
| `DRM_CAP_DUMB_PREFERRED_DEPTH` | 24 | XRGB8888 scanout |
| `DRM_CAP_DUMB_PREFER_SHADOW` | 1 | CPU writes are transferred to the host |
| `DRM_CAP_PRIME` | 3 | same-device import and export only |
| `DRM_CAP_TIMESTAMP_MONOTONIC` | 0 | no vblank/flip timestamps are delivered |
| `DRM_CAP_ASYNC_PAGE_FLIP` | 0 | flag-less flips only |
| `DRM_CAP_CURSOR_WIDTH` / `HEIGHT` | 0 / 0 | no hardware cursor plane |
| `DRM_CAP_ADDFB2_MODIFIERS` | 0 | `ADDFB2` exists but no modifier list is advertised |
| `DRM_CAP_PAGE_FLIP_TARGET` | 0 | no target flips |
| `DRM_CAP_CRTC_IN_VBLANK_EVENT` | 0 | no vblank events |
| `DRM_CAP_SYNCOBJ` | 1 | binary sync objects exist |
| `DRM_CAP_SYNCOBJ_TIMELINE` | 0 | no timeline/fd syncobj |
| `DRM_CAP_ATOMIC_ASYNC_PAGE_FLIP` | 0 | no atomic commits |

Consequences are stated rather than papered over: Aquamarine's
`checkFeatures()` hard-fails when `TIMESTAMP_MONOTONIC` or
`CRTC_IN_VBLANK_EVENT` is absent, so a Hyprland/Aquamarine backend cannot pass
its DRM feature gate on this tree yet. That is the honest result; this
milestone does not fake vblank events.

`SET_CLIENT_CAP` is per open description and primary-node only (render node
`EACCES`):

| Capability | Value 1 | Other value |
|---|---|---|
| `DRM_CLIENT_CAP_UNIVERSAL_PLANES` | 0, idempotent | `EINVAL` |
| `DRM_CLIENT_CAP_ATOMIC` | `EOPNOTSUPP` | `EINVAL` |
| `DRM_CLIENT_CAP_STEREO_3D` | `EOPNOTSUPP` | `EINVAL` |
| `DRM_CLIENT_CAP_ASPECT_RATIO` | `EOPNOTSUPP` | `EINVAL` |
| `DRM_CLIENT_CAP_WRITEBACK_CONNECTORS` | `EOPNOTSUPP` | `EINVAL` |
| `DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT` | `EOPNOTSUPP` | `EINVAL` |
| unknown | `EINVAL` | `EINVAL` |

Accepting `UNIVERSAL_PLANES` is honest because a primary plane object exists.
It does not hide or reveal anything: there are no overlay or cursor planes, so
the single plane is always returned by `GETPLANERESOURCES`. Rejecting
`ATOMIC` is essential: there is no `ATOMIC` ioctl, no property setter, no
commit object and no atomic plane state, so returning success would be a false
capability.  (`ADDFB2` itself is implemented as a synchronous framebuffer
registration ioctl, but that is not atomic KMS.) `STEREO_3D` and
`ASPECT_RATIO` are rejected because no mode carries 3D or aspect-ratio flags.

### Plane and property objects

One immutable primary plane is exposed with synthetic object IDs above the
dumb/FB handle band:

| Object | ID |
|---|---|
| plane | `0x3000_0001` |
| plane `type` property | `0x3000_0002` |

* `GETPLANERESOURCES` reports exactly one plane. A count query (`ptr = NULL`,
  `count = 0`) succeeds; a nonzero count with a `NULL` pointer is `EFAULT`.
* `GETPLANE` for the plane ID returns `possible_crtcs = 1` (CRTC index 0),
  `gamma_size = 0`, exactly one supported format, `DRM_FORMAT_XRGB8888`
  (`0x34325258`), and the live `crtc_id`/`fb_id` (the ADDFB2 id, or a legacy
  dumb-buffer handle, while scanout is bound; otherwise 0). A wrong or zero ID
  is `ENOENT`; a nonzero format count with a `NULL` pointer is `EFAULT`. No
  modifiers are advertised and ARGB8888 is not a KMS format here.
* `GETPROPERTY` for the `type` property returns
  `DRM_MODE_PROP_ENUM | DRM_MODE_PROP_IMMUTABLE`, name `type`,
  `count_values = 1`, value `1` (Primary), `count_enum_blobs = 1`, and the enum
  entry value `1` named `Primary`. A wrong ID is `ENOENT`; `NULL` arrays are
  `EFAULT`. The property is read-only because no atomic/property-set ioctl
  exists.
* `OBJ_GETPROPERTIES` accepts the plane ID with `obj_type` 0 (ANY) or
  `DRM_MODE_OBJECT_PLANE`, and returns the one property/value pair. A wrong
  object or type is `ENOENT`; `NULL` arrays are `EFAULT`.
* `GETPROPBLOB` is recognized and bounded, but no blob-backed property exists
  (no EDID blob, no `IN_FORMATS`, no `MODE_ID`), so it returns `ENOENT`.
  `CREATE/DESTROYPROPBLOB`, `SETPLANE`, `ATOMIC`, `CURSOR/CURSOR2` and leases
  are not implemented (`ENOTTY` on card0).

This is read-only plane enumeration, not atomic KMS. A compositor can discover
one plane and its type, but it cannot set plane properties or commit
atomically.  It can register a framebuffer with `ADDFB2` and set the CRTC
synchronously.

### Framebuffer objects and direct virgl scanout

`ADDFB`, `ADDFB2`, `RMFB`, `GETFB` and `GETFB2` are implemented for both dumb
buffers and virgl GEM resources.  ADDFB ids occupy `0x4000_0000 + n` and are
disjoint from dumb handles, GEM handles (`0x1000_0000`) and sync objects
(`0x2000_0000`).  At most **8** framebuffers exist; an ADDFB2 GEM framebuffer
holds one GEM reference, so closing the GEM handle does not free the resource
while it is registered.  `RMFB` releases that reference.  A process that exits
without `RMFB` leaks its bounded slot and reference, matching the existing
leaked-dumb-buffer rule; there is no per-file DRM destructor yet.

* Only `DRM_FORMAT_XRGB8888` is accepted on the plane.  ARGB8888 GEM objects
  can be created for rendering but are rejected by ADDFB, matching the single
  format advertised by `GETPLANE`.
* One plane, offset 0, no multiplanar formats, no modifiers
  (`DRM_CAP_ADDFB2_MODIFIERS = 0`), no interlacing.  `ADDFB` requires
  `bpp = 32`, `depth = 24`.
* The width, height, pitch and (for a virgl resource) pipe target must match
  the backing object and the display mode.  A dumb buffer referenced by an
  ADDFB framebuffer cannot be destroyed until `RMFB` returns `EBUSY`.
* `SETCRTC`, flag-less `PAGE_FLIP` and `DIRTYFB` accept an ADDFB2 id, an
  ADDFB id, a legacy dumb-buffer handle, or `fb_id = 0` to disable scanout.
  A raw GEM handle is not a framebuffer id; a virgl resource must be
  registered first.  `GETCRTC`/`GETPLANE` report the live ADDFB id.
* For a virgl GEM framebuffer, the kernel ensures the host 3D resource exists
  and is attached to the single context, sends `SET_SCANOUT` for that host
  resource id when it is not already bound, and sends `RESOURCE_FLUSH` for the
  display rectangle.  There is no guest-memory copy on this path; QEMU
  imports the host GL texture.  The resource must be `PIPE_TEXTURE_2D` at the
  exact display size and must have been created with a
  `B8G8R8X8_UNORM`-compatible format.  The kernel does not copy guest pages on
  this path, so a CPU-written GEM must be transferred with
  `VIRTGPU_TRANSFER_TO_HOST` before it is registered or flipped.
* Scanout changes are synchronous.  There are still no page-flip events,
  vblanks, atomic commits, scaling, overlays or hardware cursor planes.
* QEMU 8.2's `egl-headless` backend can render the imported texture (and its
  own egl-headless blit path reads it into a 2D surface internally), but QMP
  `screendump` refuses a GL-texture scanout with `no surface` because
  `qemu_console_surface()` returns NULL for `SCANOUT_TEXTURE`.  This applies to
  every scanout on a `virtio-gpu-gl` device, including 2D resources, because
  QEMU's virgl `SET_SCANOUT` handler always calls `dpy_gl_scanout_texture`.
  Direct-scanout evidence therefore comes from the live CRTC/plane fb id and
  QEMU's `virtio_gpu_cmd_set_scanout`/`res_flush` trace, not from QMP.  The
  separate 2D `virtio-gpu-pci` softpipe gate (`make test-egl`) is the QMP pixel
  gate.

### Arch limits and non-claims

* The client table, magic allocator and object-ID bands are fixed kernel data,
  not a general DRM object-ID allocator. They are single-GPU and single-master.
* There is no lease, no `master` file descriptor, no seatd/logind handoff, no
  VT switching, no euid/capability gate and no per-node permission policy.
* There is no authenticated-only ioctl family, so `AUTH_MAGIC` is a bounded
  ownership/authentication contract rather than a security boundary.
* Master is released on the last close and on process death, but there is no
  `close(2)` notification visible to userspace and no `dropmaster` signal.
* This master/plane work alone does not make a compositor or toolkit run: the
  separate render-node path does execute Mesa GBM/EGL/GLES clients, but the
  absent vblank/timestamp capabilities keep Aquamarine's feature check failing
  and there is no HDR/atomic/lease support for Hyprland or a session manager.

Evidence: `kernel/src/drm.rs` (`DrmClient`, `client_open`,
`client_release`, master/auth ioctl handlers, plane/property handlers),
`kernel/src/devfs.rs` (`open_desc`, `release_desc`), `kernel/src/fdtable.rs`
(per-open token), `tests/drm/drm_auth_probe.c`, `tests/drm/drm_test.py`.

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
  `DRM_CLOEXEC`.  Export itself does not read the host rendering back into
  guest pages; `mmap`, `read`, or `FERRUM_DMABUF_SYNC` performs that transfer
  on demand, so a GPU consumer can import and scan out without a CPU copy.
  `DRM_IOCTL_PRIME_FD_TO_HANDLE` (`0x2e`) imports a dma-buf fd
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

## Render-node virtgpu UAPI, Mesa EGL/GLES and Wayland shm

This milestone closes the "no GBM/EGL/GLES" gap for a **software** Mesa
client.  It is deliberately split into three layers so the hardware boundary
stays visible.

### Linux virtgpu UAPI on `renderD128`

The render node accepts the Linux virtgpu command range
(`DRM_COMMAND_BASE + 0x01..0x0b`):

| Request | nr | Contract |
|---|---|---|
| `VIRTGPU_MAP` | `0x41` | maps a GEM handle to the synthetic `mmap` token; `mmap(MAP_SHARED)` uses the existing refcounted GEM object |
| `VIRTGPU_EXECBUFFER` | `0x42` | bounded opaque virgl command stream (512 `bo_handles` max); every handle's host 3D resource is attached to the caller's per-open context, submitted with a fence, and waited synchronously |
| `VIRTGPU_GETPARAM` | `0x43` | honest values: 3D features/context-init follow `VIRTIO_GPU_F_VIRGL` negotiation; blob/host-visible/cross-device are 0; supported-capset IDs is the downloaded set.  Linux ABI: the request's `value` field is a **user pointer** to the u64 output, not the output value; a zero pointer returns `EFAULT` |
| `VIRTGPU_RESOURCE_CREATE` | `0x44` | 2D texture target, linear `B8G8R8X8`/`B8G8R8A8`, one level/layer/sample; allocates a Ferrum GEM object when `bo_handle == 0` and creates/attaches the host 3D resource |
| `VIRTGPU_RESOURCE_INFO` | `0x45` | `bo_handle`, host `res_handle`, size, `blob_mem = 0` |
| `VIRTGPU_TRANSFER_FROM_HOST` / `TO_HOST` | `0x46`/`0x47` | bounded box/level/stride transfer through `TRANSFER_FROM/TO_HOST_3D` |
| `VIRTGPU_WAIT` | `0x48` | validates the GEM handle; submissions are synchronous, so there is no outstanding fence to wait for |
| `VIRTGPU_GET_CAPS` | `0x49` | copies one capset payload downloaded at probe time |
| `VIRTGPU_CONTEXT_INIT` | `0x4b` | one context per DRM open description (client slot + 1), capset id 1/2; duplicate init on the same description returns `EEXIST`; rings/poll-rings are rejected or no-op as appropriate |

`DRM_IOCTL_VERSION` now follows Linux's `min(caller capacity, strlen + 1)`
copy rule instead of requiring spare capacity; libdrm's two-call
`drmGetVersion` path works.  Dumb-buffer create/map/destroy are allowed on
the render node (matching Linux, and required by GBM's `kms_swrast`
backend); primary/master/plane/atomic requests remain `EACCES` there.

The execbuffer/resource/transfer path has two truthful host outcomes.  On
the 2D `virtio-gpu-pci` model, `VIRTIO_GPU_F_VIRGL` is absent, so
`VIRTGPU_GETPARAM(3D_FEATURES)` is 0 and `make test-egl` records that value.
With `virtio-gpu-gl-pci` + `egl-headless` and an openable host render node,
`make test-virgl` proves `3D_FEATURES=1`, context init, a shader draw and
`TRANSFER_FROM_HOST_3D` readback; `make test-egl-gbm` proves the same driver
through an EGL GBM window and the ADDFB2/scanout binding.  The desktop
launchers (`tests/desktop/gnome_launch.c`, `user/programs/session.rs`) must
pass a user pointer in `value`; passing 0 makes the kernel return `EFAULT`
and falsely reports a 2D fallback even on a virgl device.

The nested GNOME X11 path exercises the multi-client case: Xwayland and
Mutter each own a virgl context, the host resource lives on the shared GEM
allocation with an attached-context mask, and the native parent maps the
`wl_drm` prime buffer and calls `FERRUM_DMABUF_SYNC` before compositing.
`gnome_test.py --mode nested --gpu require` paints a non-black 1024x768 QMP
frame (stage 800x600 at `(100,116)`, `wallpaper=25896`) after the EGL Xlib
probe returns a red pixel.  Presentation is GPU render + CPU composite into
the parent `wl_shm`/firmware scanout, not dmabuf scanout or zero-copy.

### Mesa softpipe EGL/GLES2

`tests/gpu/stage_mesa.py` stages the host Ubuntu Mesa
`25.2.8-0ubuntu0.24.04.5` EGL/GLES/GBM runtime (Mesa is MIT; provenance and
per-file SHA-256 are written to `build/mesa-host/provenance.json`).  The
gate forces `GALLIUM_DRIVER=softpipe`; the staged `libLLVM.so.20.1` is a
symbol-complete versioned **stub** generated from libgallium's undefined
`LLVM_20.1` symbols because softpipe never calls LLVM, while loading the real
143 MiB LLVM over TCG/FFS2 costs many minutes.  This is not an LLVM runtime
and llvmpipe must not be selected with it; the gate asserts
`renderer=softpipe`.

`tests/gpu/egl_probe.c` is a dynamic Linux-ABI client that:

* queries render-node VERSION/GET_CAP/GETPARAM/GET_CAPS and the Ferrum GPU
  info;
* creates, maps, PRIME-exports/imports and closes a Ferrum GEM object;
* creates an EGL surfaceless pbuffer, a GLES2 context, compiles a real
  vertex/fragment shader, draws a two-triangle full-screen quad and reads
  back five exact pixels (blue/white/red/green quadrants and magenta centre);
* writes `/disk/egl-SURFACELESS.ppm`;
* creates a GBM device on `renderD128`, creates a linear XRGB8888 BO through
  the dumb path, maps it and writes a gradient, then tries PRIME export and
  an EGL GBM-platform pbuffer;
* copies the EGL readback into a card0 dumb buffer, `DIRTYFB`s it, and
  prints the geometry so QMP can verify the same five pixels on the
  virtio-gpu scanout.

The GBM **linear BO map** succeeds.  GBM **PRIME export** of a dumb buffer
fails with `ENOENT` (dumb buffers are not GEM objects in this driver), and
the EGL **GBM platform** has no pbuffer config (`EGL_BAD_CONFIG`); the gate
records both failures instead of hiding them.  The working EGL platform is
`EGL_PLATFORM_SURFACELESS_MESA`.

### EGLImage and dma-buf interop

`make test-egl-image` runs `tests/gpu/egl_image_probe.c` on the same
virtio-gpu-gl render node.  It is the EGL surface a real GTK/WebKit
compositor needs, and it is deliberately separate from the offscreen
softpipe gate:

* **Export**: an FBO render-target texture ->
  `eglCreateImageKHR(EGL_GL_TEXTURE_2D_KHR)` (with the owning context; Mesa
  dereferences it) -> `eglExportDMABUFImageQueryMESA`/`...MESA`.  The probe
  prints the fourcc, plane count, modifier, stride and offset and fstats the
  fd.
* **CPU read**: maps the exported dma-buf and checks it holds the rendered
  pixels, then renders a second frame and re-maps, so a compositor read is
  provably fresh (no stale frame).
* **Import**: `EGL_EXT_image_dma_buf_import` with the exported
  fourcc/stride/offset/modifier, re-export (round-trip identity),
  `glEGLImageTargetTexture2DOES`, and sampling into a *separate* FBO (a
  texture cannot be sampled into its own attachment).
* **Contexts**: two GLES2 contexts across two surfaces, switched repeatedly,
  with the first surface's pixels unchanged; and a real GLES3 context
  (`EGL_CONTEXT_CLIENT_VERSION=3`) exercising VAOs, `glTexStorage2D`,
  `glVertexAttribIPointer`, `glVertexAttribDivisor` and an instanced draw
  whose result pixel differs from the clear colour.
* **Window**: `EGL_PLATFORM_GBM_KHR`, a GBM window surface,
  `eglSwapBuffersWithDamageKHR`, `eglSwapBuffers`, and a GBM front-buffer
  readback of all five colours.
* **Fence**: `EGL_KHR_fence_sync` create/wait.

The gate prints the actual guest renderer and only calls itself a virgl pass
when the renderer string starts with `virgl`; `--require-virgl` turns a
softpipe fallback into a failure.

This gate found a real kernel bug.  Ubuntu Mesa's virgl winsys passes
`size = stride * format block size` (one row) in
`DRM_IOCTL_VIRTGPU_RESOURCE_CREATE` for a **wrapped** (GBM/EGLImage)
texture, and only an unwrapped resource passes its whole byte count.  The
kernel trusted that value, so exporting a 256x256 RGBA EGLImage produced a
1-byte GEM object: `PRIME_HANDLE_TO_FD` handed out a 1-byte dma-buf and every
import/mmap failed `EINVAL`.  `virtgpu_backing_size` now sizes every
non-`PIPE_BUFFER` backing by `max(caller size, stride*height*depth*layers*
levels)` (the formula Mesa's `virgl_resource_layout` uses); a byte buffer
still honours the caller's exact size.

Recorded platform limits: Mesa's `EGL_DRM` (GBM) platform does not advertise
`EGL_KHR_swap_buffers_with_damage` and does not answer
`EGL_MIN/MAX_SWAP_INTERVAL`; the probe prints those results and `make
test-egl-image` accepts an explicit rejection/absence, never a silent pass.
Mesa's virgl EGLImage export is linear (`modifier=0`, `offset=0`); no
non-linear modifier or fence-fd/`dma_fence` export is claimed.

### Wayland presentation

`tests/gpu/egl_wl_client.c` is a real `libwayland-client` + xdg-shell client.
It renders the same GLES2 pattern through EGL, reads it back, copies it into
a `wl_shm` memfd buffer and commits an xdg_toplevel.  The in-tree native
compositor presents it on card0.  This is the explicit **EGL readback +
wl_shm** fallback path.

### linux-dmabuf import and zero-copy fullscreen scanout

The compositor also implements `zwp_linux_dmabuf_v1` v3:

* the global advertises `DRM_FORMAT_XRGB8888` and `DRM_FORMAT_ARGB8888`, each
  with explicit `DRM_FORMAT_MOD_LINEAR` (the only modifier the kernel's
  GEM/PRIME/ADDFB2 path accepts);
* `zwp_linux_buffer_params_v1.add/create/create_immed` validate one plane,
  fd ownership, width/height, fourcc, stride and modifier; a rejected buffer
  sends `failed`, and the fd is closed exactly once (params/listener or the
  `wl_buffer`'s `ShmMap` owner);
* dma-bufs are retained lazily.  The direct path never maps guest pages; the
  CPU fallback maps on first use and calls `FERRUM_DMABUF_SYNC` through the
  existing `mmap_dmabuf` transfer.

With `--direct-scanout`, a scene consisting of exactly one mapped surface
that covers the whole output with a linear XRGB8888 dma-buf is bound without
a CPU copy: the compositor opens card0, imports the client fd with
`PRIME_FD_TO_HANDLE`, registers the imported handle with `ADDFB2`, and calls
`SETCRTC`.  QEMU's `virtio_gpu_cmd_set_scanout` therefore receives the same
host resource id the client created; `RESOURCE_FLUSH` publishes it.  There
is no `TRANSFER_FROM_HOST_3D` in this path: `PRIME_HANDLE_TO_FD` is a
metadata/refcount operation, and the CPU sync remains demand-driven for
`mmap`/`read`/`FERRUM_DMABUF_SYNC`.  Any second surface, popup, tiling
border, scaled/cropped frame, ARGB buffer or visible cursor falls back to the
existing CPU composite and dumb-buffer scanout; the software cursor is
suspended only while the opt-in direct mode is active because this KMS
driver has no cursor/overlay plane.

Buffer lifetime is a bounded **hold-until-replaced** fence, not a vblank
dma-fence: the compositor keeps the wl_buffer and its imported handle while
it is on scanout 0, and sends `wl_buffer.release` only after a newer buffer
has been bound, the surface is unmapped/destroyed, or the client disconnects
(which first rebinds the CPU dumb buffer).  A client must double-buffer; this
matches normal GBM/EGL producers but is weaker than an explicit fence and is
documented as such.

`make test-dmabuf` boots `virtio-gpu-gl-pci` + `egl-headless` under TCG,
runs `tests/gpu/dmabuf_wl_client.c` (two virgl/GBM frames, no
`glReadPixels`/`gbm_bo_map`) against the native compositor, and requires both
imported resource ids in the QEMU `SET_SCANOUT`/`RESOURCE_FLUSH` trace with
zero host->guest transfers.  It also runs a wl_shm client on the same
compositor before the first GL scanout and requires its map/frame path to
complete, proving the CPU fallback stays intact.  QEMU 8.2's egl-headless
backend refuses QMP screendump for any `virtio-gpu-gl` console (the kernel
text console as well as the GL texture), so the gate records that exact
`no surface` error and makes no QMP pixel claim for this QEMU configuration;
`make test-wayland-native` and `make test-desktop` remain the QMP
wl_shm/desktop pixel gates.  Evidence:
`tests/gpu/evidence-2026-12-02-dmabuf/` (serial transcript, 237-event QEMU
trace, `SHA256SUMS`).

### Evidence and gate

`make test-egl` builds both clients, stages Mesa, creates a 256 MiB FFS2 data
disk over virtio-blk (DMA; IDE PIO is too slow under TCG), boots a
kernel-only BIOS image, runs the probe, captures QMP pixels, starts the
compositor and runs the EGL Wayland client.  It writes:

* `build/egl-test.log` — full serial transcript;
* `build/egl-serial.log` — raw serial bytes;
* `build/egl-SURFACELESS.ppm` / `.png` — offscreen EGL readback;
* `build/egl-qmp.ppm` / `.png` — QMP scanout of the KMS-presented EGL frame;
* `build/egl-wl.ppm` / `.png` — QMP scanout of the compositor presenting the
  EGL -> `wl_shm` client.

The passing transcript shows `renderer=softpipe`, five exact offscreen
pixels, `EGL-PROBE-KMS-PRESENT`, five exact QMP pixels at the centred KMS
surface, `WAYLAND-MAP`, `EGL-WL-SHM-PIXELS`, `EGL-WL-PRESENT` and five exact
QMP pixels inside the compositor surface.  This is software EGL/GLES2 on the
FerrumOS Linux ABI, not a GPU or Firefox/WebGL claim.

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
This private ioctl is a **clear-only** path: no shaders, vertex/index buffers,
draws, textures, multiple render targets, compute, blit, queries, multiple
contexts or shared resources.  It deliberately goes through the dumb-buffer
copy; the ADDFB2 path below is the separate direct-scanout path used by a real
Mesa EGL/GBM client.

Capability bits reported by `FERRUM_GPU_INFO` are `KMS`, `VIRGL_FEATURE`,
`VIRGL_NEGOTIATED`, `CAPSET`, `3D_CONTEXT`, `3D_RESOURCE`, `3D_SUBMIT`,
`3D_TRANSFER`, `FENCE`, `GEM`, `RESOURCE_BLOB`, `CONTEXT_INIT`, `EDID`,
`RESOURCE_UUID`, `VERIFIED_PIXELS`, `RENDER_NODE`, `PRIME`, `SYNCOBJ` and
`DMABUF`. The `RESOURCE_BLOB`, `CONTEXT_INIT`, `EDID` and `RESOURCE_UUID` bits
only report that the device offers the feature; the corresponding commands
are not implemented.

Evidence: `kernel/src/drm.rs` (`probe_capsets`, `gpu_3d_clear`,
`send_submit_3d`, `mark_3d`), `tests/gpu/gpu_test.py`.

### Mesa virgl UAPI and 3D resources

The render node now implements the Linux virtgpu ioctl surface Mesa's virgl
winsys uses, not just the private clear path.  `DRM_IOCTL_VERSION` reports
driver name `virtio_gpu`, major 0, minor 0.  Major 0 is what Mesa's
`virgl_drm_winsys` requires; minor 0 deliberately selects its legacy fence
path because this driver submits synchronously and does not implement
dma-fence fds.  The DRI loader therefore loads the staged
`virtio_gpu_dri.so` instead of a software driver.

| ioctl | Implemented contract |
|---|---|
| `VIRTGPU_GETPARAM` | `3D_FEATURES=1` when `VIRTIO_GPU_F_VIRGL` was negotiated; `CAPSET_QUERY_FIX=1`; `CONTEXT_INIT=1`; `SUPPORTED_CAPSET_IDS` is the real bitmask (virgl/virgl2); blob, host-visible, cross-device and explicit-debug-name report 0.  Unknown parameters return `EINVAL`; an unwritable value pointer returns `EFAULT`. |
| `VIRTGPU_GET_CAPS` | Returns the capset payload downloaded by the boot probe.  The caller's size is bounded by 4000 bytes and the host size; a caller may request version 0 as Mesa does.  No capsets -> `ENOSYS`; unknown id/version -> `EINVAL`. |
| `VIRTGPU_CONTEXT_INIT` | Accepts `CAPSET_ID` 1 (virgl) or 2 (virgl2) only when advertised, creates the single context 1 with the Linux `context_init` bitmask, and returns `EEXIST` if it is already live.  `NUM_RINGS` must be 0; poll rings and nonzero rings return `EOPNOTSUPP`.  A debug-name parameter is accepted but not forwarded, matching `EXPLICIT_DEBUG_NAME=0`. |
| `VIRTGPU_RESOURCE_CREATE` | Accepts `PIPE_BUFFER` (0) through `PIPE_TEXTURE_1D_ARRAY` (6), an opaque virgl format, pipe bind flags, and explicit depth/array/level/sample fields.  `size` is the guest backing byte count (Mesa sends `1` for staging textures); when zero the kernel derives a bounded size.  The backing is one contiguous run, page-rounded for the host attach, attached to the context, and returned as a GEM handle plus host resource id. |
| `VIRTGPU_RESOURCE_INFO` | Returns the host resource id, logical size and `blob_mem=0`. |
| `VIRTGPU_TRANSFER_TO_HOST` / `FROM_HOST` | Validates box bounds, level, offset and stride against the resource geometry/backing, ensures the shared context has the resource attached, then sends the 3D transfer. |
| `VIRTGPU_EXECBUFFER` | Copies up to 72 KiB of opaque virgl commands, accepts up to 64 BO handles, materializes/attaches each resource, submits `SUBMIT_3D` with a nonzero virtio-gpu fence, waits for the used ring and verifies the returned fence id.  Fence-fd flags, multiple rings and syncobjs return `EOPNOTSUPP`; malformed sizes/pointers return `EINVAL`/`EFAULT`. |
| `VIRTGPU_WAIT` | A live GEM handle has no outstanding asynchronous work because submit is synchronous; unknown handles return `ENOENT` and invalid flags `EINVAL`.  `NOWAIT` never reports a fabricated `EBUSY`. |
| `VIRTGPU_MAP`, `GEM_CLOSE`, `PRIME_*` | `MAP` returns the synthetic mmap token; `GEM_CLOSE` drops the object and, on the last reference, sends `CTX_DETACH_RESOURCE` and `RESOURCE_UNREF` for a host resource; PRIME handle<->dma-buf uses the existing refcounted GEM allocation.  A PRIME alias has no inherited host resource and creates its own on first use. |

Limits are 128 GEM objects, 64 MiB per object and 128 MiB total.  The command
run is one contiguous 72 KiB allocation; a larger submit is rejected before
the queue, so a malicious `EXECBUFFER` cannot exceed the descriptor or walk
past the command buffer.  A host timeout marks the device broken and returns
`ETIMEDOUT`; closing resources after that skips host release instead of
freeing a dangling id.

The DRM sysfs topology also carries the PCI `vendor`, `device`, `revision`,
`subsystem_vendor`, `subsystem_device` and `device` alias under
`/sys/dev/char/226:{0,128}/device`.  libdrm's `drmGetDevice2` needs those to
classify the render node as render-capable; without them Mesa treats it as a
display-only device and asks for a separate compatible render node.  The gate
requires `drmGetDevice2=0` and one folded device with `nodes=0x5`.

This is not a complete virtgpu implementation: there are no blob resources,
host-visible resources, resource UUIDs/EDIDs, multiple contexts, context
destroyed per client, fence-fd or syncobj execbuffer, ring indices or a GPU
scheduler.  Mesa renders into a GBM window (or a pbuffer when the host offers
that config) and reads the result back for pixel checks.  A GBM window front
buffer can additionally be registered with `ADDFB2` and bound to scanout 0
directly, without a guest-memory copy; `make test-egl-gbm` does that.

Evidence from `make test-virgl` on QEMU 8.2.2 TCG with
`-display egl-headless -device virtio-gpu-gl-pci`:

```
VIRGL-DRM name=virtio_gpu major=0 minor=0 desc=FerrumOS virtio-gpu virgl/KMS
VIRGL-GETPARAM 3D_FEATURES=1
VIRGL-GETPARAM CAPSET_IDS=0x6
VIRGL-GETPARAM CONTEXT_INIT=1
VIRGL-SYSFS drmGetDevice2=0
VIRGL-SYSFS dev[0] bustype=0 nodes=0x5 card=/dev/dri/card0 render=/dev/dri/renderD128
VIRGL-RAW-RESOURCE handle=268435456 res=16385 size=64 stride=64
VIRGL-RAW-WAIT OK
VIRGL-EGL platform=gbm version=1.5 vendor=Mesa Project
VIRGL-CONFIG surface=window n=1
VIRGL-EGL-SURFACE gbm-window
VIRGL-EGL-GL vendor=Mesa renderer=virgl (LLVMPIPE (LLVM 20.1.2, 256 bits))
VIRGL-PIXEL ... five exact quadrant/centre pixels OK
VIRGL-GPU-INFO after flags=0x0007937f capsets=2 stage=5 fences=3
VIRGL-PROBE-PASS
```

The guest renderer is the host virglrenderer (Mesa llvmpipe on this machine),
not the guest softpipe driver.  The submit counter advanced from 0 to 3 and
the five readbacks came from the host-rendered GBM window surface.  The
independent `make test-egl` softpipe gate was re-run on the same kernel and
still passes its five offscreen, KMS and Wayland `wl_shm` pixels.  This is one
tested GLES2 draw/readback path, not a Firefox/WebGL or hardware claim.

The same gate now also runs an **unmodified host client**,
`mesa-utils-bin`'s `eglinfo` (staged with its .deb/package provenance in
`tests/gpu/stage_mesa_utils.py`), through the guest render node.  On the
2026-12-02 TCG host it reports EGL 1.5 on the surfaceless platform, Mesa
25.2.8, `OpenGL core profile version: 4.3`, `OpenGL ES profile version:
OpenGL ES 3.2`, and `virgl (LLVMPIPE ...)` for both core and ES renderers.
The gate requires the `virgl` prefix and fails on a guest
softpipe/llvmpipe renderer line.  That is a real Mesa client and a desktop
GL/GLES3 API level exposed by the host virglrenderer, but the renderer is
still the host's llvmpipe (vgem has no hardware GL), not a guest GPU or a
physical-GPU claim.

### Xwayland GLX, glxgears and toolkit GL

`make test-gl-clients` boots the native `wl_shm` compositor, an outer
Xwayland on `:9`, the X11 redirect WM and then runs unmodified Mesa clients.
On the 2026-12-02 QEMU 8.2.2 TCG host (vgem + virglrenderer llvmpipe) it
passes:

* **`glxinfo -B`**: `direct rendering: Yes`, `OpenGL renderer string:
  virgl (LLVMPIPE ...)`, GLX server 1.4, core profile 4.3 and GLES 3.2.
  Xwayland reports 260 X visuals and 500 server fbconfigs; the client
  chooses 260 RGB window fbconfigs.  `LD_DEBUG=libs` proves the glvnd vendor
  `/disk/lib/libGLX_mesa.so.0` is loaded (`calling init: .../libGLX_mesa`).
  `gpu-exec` sets `__GLX_VENDOR_LIBRARY_NAME=mesa` and the Mesa driver paths;
  without that, glxinfo's GLX_MESA_query_renderer fallback tries the guest
  llvmpipe DRI path and can stall on the symbol-only LLVM stub.  This is why
  the vendor DSO and the launcher environment are both required.
* **`glxgears -info`**: a real GLX client maps a 400x300 window and draws
  9,072 lit pixels in the QMP frame (`build/gnome-glxgears.png`); its first
  buffer is black, so the gate waits for the first non-black compositor
  `WAYLAND-DRAW` before capturing.
* **GTK3 and GTK4 `GtkGLArea`**: both report `renderer=virgl` and paint
  21,600/21,600 sampled green pixels in QMP frames on the 2026-12-03
  merged-main run (`build/gnome-gtk3-gl.png`, `build/gnome-gtk4-gl.png`).
  If a TCG startup exceeds the budget, the gate records an explicit
  `GTK-GL-SKIP tag=... reason=startup-timeout` rather than counting a blank
  window as a pass; the required GLX path (`glxinfo`, `glxgears`) stays green.

The earlier blocker was real and is fixed: the GNOME image staged
`libGLX.so.0` but not Mesa's glvnd vendor `libGLX_mesa.so.0`, so
`glxinfo` saw zero client configs while Xwayland logged
`GLX: Initialized glamor GL provider for screen 0`.  The image now stages
the vendor, and the gate treats a non-virgl renderer or a missing vendor
load as a failure.  This remains GPU render plus CPU `wl_shm` composition,
not dmabuf scanout; QEMU 8.2 still cannot QMP-capture a GL-texture scanout
(see below), and the host renderer is llvmpipe because there is no physical
GPU.

### Direct virgl scanout and the QMP limit

`tests/gpu/egl_gbm_kms.c` is the `make test-egl-gbm` client.  It is a normal
Linux-ABI dynamic glibc program that:

1. opens `renderD128` and creates a GBM device and a full-display
   `GBM_FORMAT_XRGB8888` window surface;
2. renders the same asymmetric GLES2 quad through Mesa's
   `virtio_gpu_dri.so` (virgl), verifies five GL readback pixels, swaps, and
   verifies that the locked GBM front-buffer CPU map matches the GL_RGBA
   readback byte-for-byte (virgl's staging map is bottom-up RGBA, not a
   DRM-fourcc scanout image);
3. queries `VIRTGPU_RESOURCE_INFO` for the host resource id, registers the
   front buffer with `drmModeAddFB2(DRM_FORMAT_XRGB8888)` on `card0`, calls
   `drmModeSetCrtc` and `drmModePageFlip`, and requires `GETFB` to report the
   handle/pitch/geometry and `GETCRTC`/`GETPLANE` to report the same ADDFB2
   id;
4. checks the GPU submit counter advanced (a real virgl execbuffer happened);
5. holds the direct scanout live while the harness attempts QMP and records
   the exact `no surface` error; there is no 2D copy pretending to be the
   direct path;
6. after the hold, the harness reads QEMU's
   `virtio_gpu_cmd_set_scanout`/`res_flush` trace and requires the direct
   virgl resource id from step 3 to appear in both events.

The gate therefore claims exactly what it proves: **the EGL/GLES2 pixels are
exact (GL readback and GBM front-buffer map), and QEMU bound that same host
resource id to scanout 0 and flushed it (live KMS ids plus QEMU trace)**.  It
does not claim QMP captured the direct host texture; QEMU 8.2 cannot do that.
The serial log is `build/virgl-test.log` and the trace is
`build/egl-gbm-trace.log`.

This is one full-display plane, one CRTC and one texture.  There is no atomic
flip, scaling or overlay/cursor plane.  This direct-KMS probe is separate
from the compositor's bounded linux-dmabuf import (`make test-dmabuf`, below):
the compositor's default path remains CPU `wl_shm` composition into a dumb
buffer, and the opt-in `--direct-scanout` path unredirects one fullscreen
linear XRGB8888 dma-buf with a hold-until-replaced release.  The host-side
direct scanout cannot be QMP-captured on QEMU 8.2; both gates record that
blocker instead of substituting a copy.

Evidence from a passing `make test-egl-gbm` on QEMU 8.2.2 TCG with
`-display egl-headless -device virtio-gpu-gl-pci`:

```
EGL-GBM-GPU-INFO display=1280x800 capsets=2 fences=0
EGL-GBM-GL vendor=Mesa renderer=virgl (LLVMPIPE (LLVM 20.1.2, 256 bits))
EGL-GBM-PIXEL-BL-RED rgba=255,0,0,255 ... OK
EGL-GBM-PIXEL-CENTRE rgba=255,0,255,255 ... OK
EGL-GBM-FRONT-MATCH layout=bgra-top-down bytes=4096000
EGL-GBM-RESOURCE handle=268435456 res=16385 size=4096000
EGL-GBM-ADDFB2 fb=1073741825 handle=268435456 pitch=5120
EGL-GBM-GETFB fb=1073741825 handle=268435456 1280x800 pitch=5120 bpp=32 depth=24
EGL-GBM-GETCRTC fb=1073741825 want=1073741825 mode=1280x800 enabled=1
EGL-GBM-GETPLANE plane=805306369 crtc=16 fb=1073741825 want=1073741825 formats=1
EGL-GBM-KMS-PRESENT w=1280 h=800 fb=1073741825 handle=268435456 crtc=16
EGL-GBM-DIRECT-SCANOUT fb=1073741825 res=16385
EGL-GBM-GPU-INFO after fences=3 stage=5
EGL-GBM-HOLD-DONE
EGL-GBM-PASS
```

and the matching QEMU trace (`build/egl-gbm-trace.log`, text simpletrace):

```
virtio_gpu_cmd_res_create_3d res 0x4001, fmt 0x2, w 1280, h 800, d 1
virtio_gpu_cmd_set_scanout id 0, res 0x4001, w 1280, h 800, x 0, y 0
virtio_gpu_cmd_res_flush res 0x4001, w 1280, h 800, x 0, y 0
```

`fmt 0x2` is `B8G8R8X8_UNORM`; `0x4001` is the host resource id the guest
reported (`res=16385`).  The QMP attempt records
`screendump: {'class': 'GenericError', 'desc': 'no surface'}` and the gate
still passes only because the direct binding and submit counter are proven.
The QMP pixel gate for EGL/GLES2 remains `make test-egl` (softpipe, 2D
`virtio-gpu-pci`), which verifies five exact pixels on the scanout and in the
Wayland compositor.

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
focus/raise/drag/configure-snap resize and maximise through QMP screenshots;
interactive edge-drag resize is not implemented.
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
* `make test-egl-gbm`: `build/egl-gbm-trace.log` (QEMU virgl
  `SET_SCANOUT`/`RES_FLUSH` resource ids) and the serial transcript in
  `build/virgl-test.log`.  It does not write a QMP frame: QEMU 8.2 reports
  `no surface` for the GL scanout and the gate records that error.
* `make test-desktop`/`test-wayland-native`: `build/desktop-*.ppm`/`.png` and
  `build/wayland-*.ppm`/`.png` frames.
* `make screenshot`: `build/screenshot.ppm`/`.png` after `uname`.

The GPU harness records the host backend matrix before booting guests.  On the
2026-11-29 test host `/dev/dri/renderD128` is present and
`-display egl-headless -device virtio-gpu-gl-pci` starts with software
virglrenderer, so `make test-virgl` and `make test-egl-gbm` execute the real
virgl path.  A host without an openable render node or with a QEMU that refuses
egl-headless gets the explicit `VIRGL-SKIP` result instead.  `make test-gpu`'s
older Xvfb/gtk leg records `build/gpu-bios-virgl.ppm.x11.png` because QMP
cannot capture a GL-texture scanout; that is the same QEMU limitation described
in the direct-scanout section.

Evidence: `tests/drm/drm_test.py`, `tests/gpu/gpu_test.py`,
`tests/desktop/desktop_test.py`, `Makefile`.

## Limits and non-goals

* **No hardware GPU claim.** No Intel/AMD/NVIDIA driver, no firmware GPU
  initialisation, no BAR resizing, no IOMMU, no power management, no physical
  GPU validation. QEMU TCG with software virglrenderer/Mesa llvmpipe is the
  only tested environment.
* **GL/GLES is Linux-ABI-only and host-rendered.** There is no native-ABI
  EGL, no LLVM/JIT in the guest and no physical GPU.  Two paths are tested:
  guest Mesa softpipe through the Linux ABI (`make test-egl`, no virgl
  traffic, no EGL GBM pbuffer and no GBM PRIME export), and host
  virglrenderer/Mesa llvmpipe through the Linux ABI (`make test-virgl`, real
  EGL GBM window, `VIRTGPU_EXECBUFFER` and `TRANSFER_FROM_HOST_3D`).  The
  virgl path exposes the host driver's desktop GL 4.3 and GLES 3.2 and runs
  the real `eglinfo` client and the Xwayland GLX/toolkit lane
  (`glxinfo`, `glxgears`, GTK3/GTK4 GtkGLArea), with `renderer=virgl`
  required; an EGL/X11 `es2_info` diagnostic run also passed but is not part
  of the default gate.  The desktop session still presents through software
  `wl_shm`.  This is not a native EGL/GL, WebGL, hardware or
  physical-GPU claim, and the host renderer itself is llvmpipe because the
  test host has no GPU.
* **Direct virgl scanout is one full-display XRGB8888 texture.** `ADDFB2` of
  a Mesa GBM front buffer binds the host texture to scanout 0 with no guest
  copy, but there is no atomic KMS, no scaling, no overlay/cursor plane, no
  flip event, no explicit fence and no compositor use of it.  QEMU 8.2 QMP
  cannot screendump that GL scanout; the gate proves the binding with live KMS
  ids plus QEMU trace and records the `no surface` blocker.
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
  it rejects master/auth/unique/KMS/planes/properties, and has no GPU
  scheduler, per-file DRM context, reset, hotplug, multiple CRTCs, hardware
  cursor planes, vblank/event delivery or atomic modesetting; the CPU
  compositor has a software cursor overlay.
* **Primary-node master/auth is ownership, not a security boundary.** One
  client can hold master; it is dropped on the last close or process death and
  blocks other clients' `SETCRTC`/`PAGE_FLIP`/`DIRTYFB`. There is no lease,
  seat/VT, euid/capability check, vblank event, atomic commit, property setter
  or authenticated-only ioctl family.
* **The kernel does not interpret virgl command streams.** Mesa submits
  shaders, draws, textures and render targets as opaque `SUBMIT_3D` payloads;
  the private `FERRUM_GPU_3D_CLEAR` remains one clear/readback path.  There is
  no kernel-side shader compiler, GPU scheduler, compute or resource sharing.
* **The allocator is contiguous and bounded.** Large BOs can fail with
  `ENOMEM`; there is no scatter-gather backing, page cache, swap or reclaim.
  Leaked handles and leaked ADDFB2 framebuffers consume bounded slots.
* **No display hotplug.** The connector mode is fixed at probe time; there is
  no EDID read, no output change event and no udev/netlink integration.
* **The console's virtio-gpu path is 2D only.** With a firmware framebuffer,
  the console keeps using it.  With `-vga none` and a usable virtio-gpu, the
  kernel attaches a 2D text resource to scanout 0 and flushes dirty rows.  It
  does not use GEM, PRIME or virgl.
* **No compositor GPU acceleration.** The in-tree compositor uses CPU XRGB
  composition and CPU-visible dumb buffers; it does not use GEM, PRIME,
  virgl or any GPU 3D path.

## Evidence

* `kernel/src/frame.rs` is the page/frame database, not a graphics module;
  the framebuffer code is `kernel/src/console.rs` and `kernel/src/font.rs`.
* `kernel/src/drm.rs` — virtio-gpu transport, KMS, dumb buffers, ADDFB/
  ADDFB2/RMFB/GETFB plus direct virgl scanout, GEM/PRIME/syncobj, render-node
  gate, capset probe, virgl clear.
* `kernel/src/devfs.rs` — `/dev/dri/card0`, `/dev/dri/renderD128`.
* `kernel/src/syscall.rs` — `SYS_FB_INFO`/`SYS_FB_MAP`.
* `boot/stage2.S`, `boot/uefi/loader.c` — VBE/GOP mode selection.
* `tests/drm/`, `tests/gpu/`, `tests/vulkan/`, `tests/desktop/`,
  `tests/wayland/`, `tests/browser/` (browser rendering is [BROWSER](BROWSER.md)).
* `Makefile` — `test-drm`, `test-gpu`, `test-vulkan`, `test-vulkan-compute`,
  `test-egl`, `test-virgl`, `test-egl-gbm`, `test-gui`, `test-gui-uefi`,
  `test-desktop`, `test-wayland-native`, `screenshot`.
