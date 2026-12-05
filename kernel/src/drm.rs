//! Bounded virtio-gpu 1.0 PCI driver, KMS front end and GPU M1 bring-up.
//!
//! This is DRM/KMS **M1**: one modern virtio-gpu control queue, one virtual
//! connector/CRTC/encoder, dumb buffers backed by contiguous PMM pages, and a
//! synchronous commit path (`DIRTYFB`, `SETCRTC`, flag-less `PAGE_FLIP`) that
//! transfers the buffer to the host, flushes it, and binds it to scanout 0.
//!
//! GPU M1 (`docs/GRAPHICS.md`) adds a raw feature/capset probe, a bounded
//! software GBM-like linear GEM allocator with CPU mapping/refcounts, and one
//! measured virgl path: 3D context, 3D render-target resource, a fenced
//! `SUBMIT_3D` color clear, `TRANSFER_FROM_HOST_3D` readback and pixel
//! verification.  It activates only when `VIRTIO_GPU_F_VIRGL` is offered and
//! negotiated; otherwise 3D calls return `EOPNOTSUPP`.
//!
//! The render-node M1 (`/dev/dri/renderD128`) exposes a bounded subset of the
//! Linux DRM UAPI: GEM handles (`GEM_CLOSE` plus the Ferrum GEM create/map/info
//! ioctls), PRIME handle<->fd export/import over refcounted GEM allocations,
//! and binary sync objects with real signaled/unsignaled state and a bounded
//! `SYNCOBJ_WAIT`.  A dma-buf fd is a first-class descriptor kind: it can be
//! mmap'ed, read/written, duplicated, forked and passed over `SCM_RIGHTS`, and
//! dropping the last descriptor releases its GEM reference.  There is still no
//! cross-device PRIME, no dma-fence attached to rendering, no syncobj fd or
//! timeline, and no kernel-side libgbm/EGL/GLES/Vulkan.  Mesa's virgl and
//! softpipe clients are Linux-ABI users of this UAPI, not kernel components.
//!
//! The primary node also carries bounded DRM master/auth client state:
//! `GET_UNIQUE`, `GET_MAGIC`, `AUTH_MAGIC`, `SET_MASTER` and `DROP_MASTER`
//! use Linux UAPI structs and errno.  State is attached to the open file
//! description, so it is shared by dup/fork and released when the last
//! descriptor closes or the process dies.  One client can be master at a
//! time; legacy modeset ioctls are allowed when no client holds master (the
//! in-tree compositor predates master acquisition) but are `EACCES` for
//! every other client once a master exists.  `SET_CLIENT_CAP` and `GET_CAP`
//! report a real bounded surface: universal planes and one immutable primary
//! plane property are exposed, while atomic, vblank timestamps, vblank CRTC
//! IDs, modifiers, async flips and stereo/aspect-ratio caps stay absent.
//!
//! `ADDFB`, `ADDFB2`, `RMFB`, `GETFB` and `GETFB2` add real framebuffer
//! objects over both dumb buffers and virgl GEM resources.  An XRGB8888 virgl
//! texture registered with `ADDFB2` is bound to scanout 0 directly: the guest
//! does not copy the host-rendered texture back into a dumb buffer.  This is
//! the zero-copy path Mesa's EGL/GBM window surface uses.
//!
//! Deliberate limits: no kernel-implemented libgbm/EGL/GLES/Vulkan/wgpu, no
//! cross-device dmabuf, no dma-fence or syncobj timeline/fd, no GPU compute,
//! no atomic commit, no lease, no hotplug, no hardware cursor plane, no
//! multiple CRTCs, no vblank/event delivery, no demand paging, no GPU
//! compositor integration and no hardware GPU driver.  Direct 3D scanout is
//! one full-display texture on one CRTC: no scaling, plane composition or
//! flip events.  A dumb-buffer handle still works as a legacy framebuffer id
//! for the in-tree compositor, while ADDFB(2) ids use their own band.  The
//! driver is polled (no MSI/MSI-X) and uses the kernel identity map only for
//! DMA memory.
//!
//! Safety rules:
//! * all user pointers go through the checked Linux copy helpers;
//! * dumb dimensions are capped at 4096x4096 and 16 MiB; GEM objects at
//!   64 MiB each and 128 MiB total;
//! * the mmap offset is a synthetic per-object token, never a physical
//!   address, and a mapping must match a live object owned by the caller;
//! * dumb destroy unmaps only mappings in the caller's own PML4 and refuses
//!   (`EBUSY`) when another address space still maps the buffer, or when an
//!   ADDFB framebuffer still references it; a GEM mapping holds a lifetime
//!   reference so its pages outlive a destroyed handle;
//! * leaked dumb handles/pages are never freed implicitly on process exit, so
//!   a leaked handle consumes a bounded slot rather than becoming a dangling
//!   page table entry; GEM pages are freed when the last handle, dmabuf fd,
//!   mapping, imported alias or ADDFB2 framebuffer reference is dropped;
//! * one physical GEM allocation may back several per-process handles (PRIME
//!   import); the allocation is freed only when its last object goes away, and
//!   per-object references still gate handle/mapping/fd lifetime;
//! * the render node rejects KMS mode/plane/property and master/auth ioctls
//!   with `EACCES` (matching the Linux render-node rule) but allows dumb
//!   create/map/destroy, which GBM's software backend needs;
//! * syncobj waits are bounded at five seconds even for an infinite timeout so
//!   a missed signal cannot wedge the BSP, and they re-check real state after
//!   every sleep rather than returning a canned success.

use crate::pci::{self, PciDevice};
use alloc::vec::Vec;
use crate::pmm;
use crate::sync::IrqSpinLock;
use crate::vmm;
use core::ptr;
use core::sync::atomic::{fence, AtomicBool, AtomicU32, Ordering};

const VIRTIO_VENDOR: u16 = 0x1AF4;
const VIRTIO_GPU_MODERN: u16 = 0x1050;
const VIRTIO_GPU_LEGACY: u16 = 0x1010;

const VIRTQ_DESC_F_NEXT: u16 = 1;
const VIRTQ_DESC_F_WRITE: u16 = 2;

const DEVICE_WINDOW: u64 = 0xFFFF_C400_0000_0000;
const BAR_STRIDE: u64 = 0x0000_0010_0000; // 1 MiB per BAR window
const MAX_BAR_BYTES: u64 = 16 * 1024 * 1024;

const MAX_Q: usize = 8;
const MAX_BUFFERS: usize = 8;
// The CPU compositor keeps one live record per imported wl_drm buffer (and
// per dumb/GEM mapping).  A single Xwayland root not only has a front/back
// pair: each client window buffer is exported separately, and a 16-slot
// table was exhausted by the first 800x600 GNOME frame.  The records are
// small and their GEM references are the point, so size this for a real
// multi-window desktop rather than the first probe.
const MAX_MAPPINGS: usize = 128;
const MAX_DUMB_BYTES: u64 = 16 * 1024 * 1024;
const MAX_DUMB_DIM: u32 = 4096;

const DUMB_OFFSET_BASE: u64 = 0x0000_0001_0000_0000;
const DUMB_OFFSET_STRIDE: u64 = 0x0000_0010_0000_0000;

const VIRTIO_GPU_CMD_GET_DISPLAY_INFO: u32 = 0x0100;
const VIRTIO_GPU_CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
const VIRTIO_GPU_CMD_RESOURCE_UNREF: u32 = 0x0102;
const VIRTIO_GPU_CMD_SET_SCANOUT: u32 = 0x0103;
const VIRTIO_GPU_CMD_RESOURCE_FLUSH: u32 = 0x0104;
const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
const VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
const VIRTIO_GPU_CMD_GET_CAPSET_INFO: u32 = 0x0108;
const VIRTIO_GPU_CMD_GET_CAPSET: u32 = 0x0109;

const VIRTIO_GPU_CMD_CTX_CREATE: u32 = 0x0200;
const VIRTIO_GPU_CMD_CTX_DESTROY: u32 = 0x0201;
const VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE: u32 = 0x0202;
const VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE: u32 = 0x0203;
const VIRTIO_GPU_CMD_RESOURCE_CREATE_3D: u32 = 0x0204;
const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D: u32 = 0x0205;
const VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D: u32 = 0x0206;
const VIRTIO_GPU_CMD_SUBMIT_3D: u32 = 0x0207;

const VIRTIO_GPU_RESP_OK_NODATA: u32 = 0x1100;
const VIRTIO_GPU_RESP_OK_DISPLAY_INFO: u32 = 0x1101;
const VIRTIO_GPU_RESP_OK_CAPSET_INFO: u32 = 0x1102;
const VIRTIO_GPU_RESP_OK_CAPSET: u32 = 0x1103;
const VIRTIO_GPU_RESP_ERR_UNSPEC: u32 = 0x1200;
const VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY: u32 = 0x1201;
const VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
const VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
const VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID: u32 = 0x1204;
const VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

// Device feature bits (word 0).  VIRTIO_F_VERSION_1 is bit 32.
const VIRTIO_GPU_F_VIRGL: u32 = 1 << 0;
const VIRTIO_GPU_F_EDID: u32 = 1 << 1;
const VIRTIO_GPU_F_RESOURCE_UUID: u32 = 1 << 2;
const VIRTIO_GPU_F_RESOURCE_BLOB: u32 = 1 << 3;
const VIRTIO_GPU_F_CONTEXT_INIT: u32 = 1 << 4;

const VIRTIO_GPU_FLAG_FENCE: u32 = 1 << 0;
const VIRTIO_GPU_CAPSET_VIRGL: u32 = 1;
const VIRTIO_GPU_CAPSET_VIRGL2: u32 = 2;

// virgl gallium targets/formats/binds used by the minimal 3D bring-up path.
const PIPE_BUFFER: u32 = 0;
const PIPE_TEXTURE_2D: u32 = 2;
const VIRGL_FORMAT_B8G8R8A8_UNORM: u32 = 1;
const VIRGL_FORMAT_B8G8R8X8_UNORM: u32 = 2;
const VIRGL_BIND_RENDER_TARGET: u32 = 1 << 1;
const VIRGL_BIND_SAMPLER_VIEW: u32 = 1 << 3;

const VIRGL_OBJECT_SURFACE: u32 = 8;
const VIRGL_CCMD_CREATE_OBJECT: u32 = 1;
const VIRGL_CCMD_SET_FRAMEBUFFER_STATE: u32 = 5;
const VIRGL_CCMD_CLEAR: u32 = 7;
const PIPE_CLEAR_COLOR: u32 = 1 << 2;
const VIRGL_OBJ_SURFACE_SIZE: u32 = 5;
const VIRGL_OBJ_CLEAR_SIZE: u32 = 8;
const VIRGL_SET_FRAMEBUFFER_STATE_SIZE: u32 = 3;
const VIRGL_3D_SURFACE_HANDLE: u32 = 1;

const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;
const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;
const DRM_FORMAT_MOD_LINEAR: u64 = 0;

const MAX_GEMS: usize = 1024;
const MAX_GEM_BYTES: u64 = 64 * 1024 * 1024;
const MAX_GEM_TOTAL_BYTES: u64 = 512 * 1024 * 1024;
const GEM_STRIDE_ALIGN: u32 = 64;
const GEM_HANDLE_BASE: u32 = 0x1000_0000;
/// KMS framebuffer objects created by ADDFB/ADDFB2.  The id band is disjoint
/// from dumb handles (1..), GEM handles (0x1000_0000), sync objects
/// (0x2000_0000) and plane/property objects (0x3000_0001/2).
const MAX_FBS: usize = 8;
const FB_ID_BASE: u32 = 0x4000_0000;
const FB_KIND_DUMB: u8 = 0;
const FB_KIND_GEM: u8 = 1;
const GEM_OFFSET_BASE: u64 = 0x0000_0200_0000_0000;
const GEM_OFFSET_STRIDE: u64 = 0x0000_0010_0000_0000;
const GEM_ALLOC_NONE: u16 = 0xffff;
const MAP_KIND_DUMB: u8 = 0;
const MAP_KIND_GEM: u8 = 1;
const MAX_CAPSET_BYTES: u32 = 4000;
const GPU_3D_TIMEOUT_HZ: u64 = 10; // seconds of TSC budget for one 3D command
/// Mesa's virgl command buffer is `64 KiB + 4 KiB` dwords; the control
/// command carries a `CmdSubmit` header before that stream and QEMU needs one
/// descriptor of the whole command.  One contiguous 72 KiB page run is
/// reserved at probe time (18 pages).  `EXECBUFFER` rejects anything larger.
const MAX_VIRTGPU_CMD_BYTES: usize = 72 * 1024;
const VIRTGPU_CMD_PAGES: usize = MAX_VIRTGPU_CMD_BYTES.div_ceil(4096);

const MAX_SYNCOBJS: usize = 16;
const SYNCOBJ_HANDLE_BASE: u32 = 0x2000_0000;
const SYNCOBJ_CREATE_SIGNALED: u32 = 1 << 0;
const SYNCOBJ_WAIT_ALL: u32 = 1 << 0;
const SYNCOBJ_WAIT_MAX_NS: u64 = 5_000_000_000; // bounded blocking wait
const DRM_CLOEXEC: u32 = 0o2000000;

// Virtio-gpu 2D formats are byte-order names, not DRM fourcc values.
// DRM_FORMAT_XRGB8888 (little-endian bytes B,G,R,X) is
// VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM = 2.
const VIRTIO_GPU_FORMAT_XRGB8888: u32 = 2;

pub const DRM_IOCTL_BASE: u8 = b'd';
pub const DRM_IOCTL_VERSION: u8 = 0x00;
const DRM_IOCTL_GET_UNIQUE: u8 = 0x01;
pub const DRM_IOCTL_GET_MAGIC: u8 = 0x02;
const DRM_IOCTL_GEM_CLOSE: u8 = 0x09;
pub const DRM_IOCTL_GET_CAP: u8 = 0x0c;
const DRM_IOCTL_SET_CLIENT_CAP: u8 = 0x0d;
pub const DRM_IOCTL_AUTH_MAGIC: u8 = 0x11;
pub const DRM_IOCTL_SET_MASTER: u8 = 0x1e;
pub const DRM_IOCTL_DROP_MASTER: u8 = 0x1f;
const DRM_IOCTL_WAIT_VBLANK: u8 = 0x3a;
const DRM_IOCTL_PRIME_HANDLE_TO_FD: u8 = 0x2d;
const DRM_IOCTL_PRIME_FD_TO_HANDLE: u8 = 0x2e;
pub const DRM_IOCTL_MODE_GETRESOURCES: u8 = 0xa0;
pub const DRM_IOCTL_MODE_GETCRTC: u8 = 0xa1;
pub const DRM_IOCTL_MODE_GETFB: u8 = 0xad;
pub const DRM_IOCTL_MODE_ADDFB: u8 = 0xae;
pub const DRM_IOCTL_MODE_RMFB: u8 = 0xaf;
pub const DRM_IOCTL_MODE_SETCRTC: u8 = 0xa2;
const DRM_IOCTL_MODE_GETGAMMA: u8 = 0xa4;
const DRM_IOCTL_MODE_SETGAMMA: u8 = 0xa5;
pub const DRM_IOCTL_MODE_GETENCODER: u8 = 0xa6;
pub const DRM_IOCTL_MODE_GETCONNECTOR: u8 = 0xa7;
const DRM_IOCTL_MODE_GETPROPERTY: u8 = 0xaa;
const DRM_IOCTL_MODE_GETPROPBLOB: u8 = 0xac;
pub const DRM_IOCTL_MODE_PAGE_FLIP: u8 = 0xb0;
pub const DRM_IOCTL_MODE_DIRTYFB: u8 = 0xb1;
pub const DRM_IOCTL_MODE_CREATE_DUMB: u8 = 0xb2;
pub const DRM_IOCTL_MODE_MAP_DUMB: u8 = 0xb3;
const DRM_IOCTL_MODE_DESTROY_DUMB: u8 = 0xb4;
const DRM_IOCTL_MODE_GETPLANERESOURCES: u8 = 0xb5;
const DRM_IOCTL_MODE_GETPLANE: u8 = 0xb6;
pub const DRM_IOCTL_MODE_ADDFB2: u8 = 0xb8;
const DRM_IOCTL_MODE_OBJ_GETPROPERTIES: u8 = 0xb9;
const DRM_IOCTL_MODE_GETFB2: u8 = 0xce;
const DRM_IOCTL_SYNCOBJ_CREATE: u8 = 0xbf;
const DRM_IOCTL_SYNCOBJ_DESTROY: u8 = 0xc0;
const DRM_IOCTL_SYNCOBJ_WAIT: u8 = 0xc3;
const DRM_IOCTL_SYNCOBJ_RESET: u8 = 0xc4;
const DRM_IOCTL_SYNCOBJ_SIGNAL: u8 = 0xc5;
// Linux virtio-gpu UAPI (DRM_COMMAND_BASE 0x40 + command).  These are the
// render-node ioctls Mesa's virgl winsys and libgbm probe; the implemented
// subset is documented in docs/GRAPHICS.md.
const DRM_IOCTL_VIRTGPU_MAP: u8 = 0x41;
const DRM_IOCTL_VIRTGPU_EXECBUFFER: u8 = 0x42;
const DRM_IOCTL_VIRTGPU_GETPARAM: u8 = 0x43;
const DRM_IOCTL_VIRTGPU_RESOURCE_CREATE: u8 = 0x44;
const DRM_IOCTL_VIRTGPU_RESOURCE_INFO: u8 = 0x45;
const DRM_IOCTL_VIRTGPU_TRANSFER_FROM_HOST: u8 = 0x46;
const DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST: u8 = 0x47;
const DRM_IOCTL_VIRTGPU_WAIT: u8 = 0x48;
const DRM_IOCTL_VIRTGPU_GET_CAPS: u8 = 0x49;
const DRM_IOCTL_VIRTGPU_CONTEXT_INIT: u8 = 0x4b;

const VIRTGPU_PARAM_3D_FEATURES: u64 = 1;
const VIRTGPU_PARAM_CAPSET_QUERY_FIX: u64 = 2;
const VIRTGPU_PARAM_RESOURCE_BLOB: u64 = 3;
const VIRTGPU_PARAM_HOST_VISIBLE: u64 = 4;
const VIRTGPU_PARAM_CROSS_DEVICE: u64 = 5;
const VIRTGPU_PARAM_CONTEXT_INIT: u64 = 6;
const VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS: u64 = 7;
const VIRTGPU_PARAM_EXPLICIT_DEBUG_NAME: u64 = 8;

const VIRTGPU_CONTEXT_PARAM_CAPSET_ID: u64 = 1;
const VIRTGPU_CONTEXT_PARAM_NUM_RINGS: u64 = 2;
const VIRTGPU_CONTEXT_PARAM_POLL_RINGS_MASK: u64 = 3;
const VIRTGPU_CONTEXT_PARAM_DEBUG_NAME: u64 = 4;

const VIRTGPU_WAIT_NOWAIT: u32 = 1;
const VIRTGPU_EXECBUF_FENCE_FD_IN: u32 = 1 << 0;
const VIRTGPU_EXECBUF_FENCE_FD_OUT: u32 = 1 << 1;
const VIRTGPU_EXECBUF_RING_IDX: u32 = 1 << 2;
const VIRTGPU_EXECBUF_FLAGS: u32 =
    VIRTGPU_EXECBUF_FENCE_FD_IN | VIRTGPU_EXECBUF_FENCE_FD_OUT | VIRTGPU_EXECBUF_RING_IDX;
const MAX_VIRTGPU_CONTEXT_PARAMS: u32 = 4;
// Mesa's command buffer emits one handle per referenced resource.  A real
// GNOME frame's Cogl blur/effect batch referenced 104 BOs in one
// `EXECBUFFER`; rejecting it with EINVAL made Mutter drop the whole render
// and left Xwayland compositing black.  Linux does not impose a 64-handle
// limit, so bound the array only by the kernel's stack/command budget.
const MAX_VIRTGPU_BO_HANDLES: u32 = 512;

// Ferrum private GPU ioctls, accepted on card0 and renderD128.
const DRM_IOCTL_FERRUM_GPU_INFO: u8 = 0xe0;
const DRM_IOCTL_FERRUM_GEM_CREATE: u8 = 0xe1;
const DRM_IOCTL_FERRUM_GEM_INFO: u8 = 0xe2;
const DRM_IOCTL_FERRUM_GEM_MAP: u8 = 0xe3;
const DRM_IOCTL_FERRUM_GEM_DESTROY: u8 = 0xe4;
const DRM_IOCTL_FERRUM_GPU_3D_CLEAR: u8 = 0xe5;

const FERRUM_GPU_ABI: u32 = 1;

const FERRUM_GPU_CAP_KMS: u32 = 1 << 0;
const FERRUM_GPU_CAP_VIRGL_FEATURE: u32 = 1 << 1;
const FERRUM_GPU_CAP_VIRGL_NEGOTIATED: u32 = 1 << 2;
const FERRUM_GPU_CAP_CAPSET: u32 = 1 << 3;
const FERRUM_GPU_CAP_3D_CONTEXT: u32 = 1 << 4;
const FERRUM_GPU_CAP_3D_RESOURCE: u32 = 1 << 5;
const FERRUM_GPU_CAP_3D_SUBMIT: u32 = 1 << 6;
const FERRUM_GPU_CAP_3D_TRANSFER: u32 = 1 << 7;
const FERRUM_GPU_CAP_FENCE: u32 = 1 << 8;
const FERRUM_GPU_CAP_GEM: u32 = 1 << 9;
const FERRUM_GPU_CAP_RESOURCE_BLOB: u32 = 1 << 10;
const FERRUM_GPU_CAP_CONTEXT_INIT: u32 = 1 << 11;
const FERRUM_GPU_CAP_EDID: u32 = 1 << 12;
const FERRUM_GPU_CAP_RESOURCE_UUID: u32 = 1 << 13;
const FERRUM_GPU_CAP_VERIFIED_PIXELS: u32 = 1 << 14;
const FERRUM_GPU_CAP_RENDER_NODE: u32 = 1 << 15;
const FERRUM_GPU_CAP_PRIME: u32 = 1 << 16;
const FERRUM_GPU_CAP_SYNCOBJ: u32 = 1 << 17;
const FERRUM_GPU_CAP_DMABUF: u32 = 1 << 18;

const FERRUM_GPU_STAGE_NONE: u32 = 0;
const FERRUM_GPU_STAGE_FEATURE: u32 = 1;
const FERRUM_GPU_STAGE_CAPSET: u32 = 2;
const FERRUM_GPU_STAGE_CONTEXT: u32 = 3;
const FERRUM_GPU_STAGE_RESOURCE: u32 = 4;
const FERRUM_GPU_STAGE_SUBMIT: u32 = 5;
const FERRUM_GPU_STAGE_TRANSFER: u32 = 6;
const FERRUM_GPU_STAGE_PIXELS: u32 = 7;
const FERRUM_GPU_STAGE_FAILED: u32 = 8;

const FERRUM_GEM_FLAG_SCANOUT: u32 = 1 << 0;
const FERRUM_GEM_FLAG_RENDER: u32 = 1 << 1;
const FERRUM_GEM_FLAG_TEXTURE: u32 = 1 << 2;
const FERRUM_GEM_FLAG_CPU: u32 = 1 << 3;
const FERRUM_GEM_FLAGS_ALL: u32 = FERRUM_GEM_FLAG_SCANOUT
    | FERRUM_GEM_FLAG_RENDER
    | FERRUM_GEM_FLAG_TEXTURE
    | FERRUM_GEM_FLAG_CPU;

const DRM_CAP_DUMB_BUFFER: u64 = 0x1;
const DRM_CAP_VBLANK_HIGH_CRTC: u64 = 0x2;
const DRM_CAP_DUMB_PREFERRED_DEPTH: u64 = 0x3;
const DRM_CAP_DUMB_PREFER_SHADOW: u64 = 0x4;
const DRM_CAP_PRIME: u64 = 0x5;
const DRM_CAP_TIMESTAMP_MONOTONIC: u64 = 0x6;
const DRM_CAP_ASYNC_PAGE_FLIP: u64 = 0x7;
const DRM_CAP_CURSOR_WIDTH: u64 = 0x8;
const DRM_CAP_CURSOR_HEIGHT: u64 = 0x9;
const DRM_CAP_ADDFB2_MODIFIERS: u64 = 0x10;
const DRM_CAP_PAGE_FLIP_TARGET: u64 = 0x11;
const DRM_CAP_CRTC_IN_VBLANK_EVENT: u64 = 0x12;
const DRM_CAP_SYNCOBJ: u64 = 0x13;
const DRM_CAP_SYNCOBJ_TIMELINE: u64 = 0x14;
const DRM_CAP_ATOMIC_ASYNC_PAGE_FLIP: u64 = 0x15;

const DRM_CLIENT_CAP_STEREO_3D: u64 = 1;
const DRM_CLIENT_CAP_UNIVERSAL_PLANES: u64 = 2;
const DRM_CLIENT_CAP_ATOMIC: u64 = 3;
const DRM_CLIENT_CAP_ASPECT_RATIO: u64 = 4;
const DRM_CLIENT_CAP_WRITEBACK_CONNECTORS: u64 = 5;
const DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT: u64 = 6;

const CLIENT_CAP_F_UNIVERSAL_PLANES: u32 = 1 << 0;

const DRM_MODE_CONNECTOR_VIRTUAL: u32 = 15;
const DRM_MODE_ENCODER_VIRTUAL: u32 = 5;
const DRM_MODE_CONNECTED: u32 = 1;
const DRM_MODE_TYPE_PREFERRED: u32 = 1 << 3;

const DRM_MODE_PAGE_FLIP_EVENT: u32 = 0x01;
const DRM_MODE_PAGE_FLIP_ASYNC: u32 = 0x02;
const DRM_MODE_FB_MODIFIERS: u32 = 1 << 1;

const DRM_MODE_PROP_IMMUTABLE: u32 = 1 << 2;
const DRM_MODE_PROP_ENUM: u32 = 1 << 3;
const DRM_MODE_OBJECT_PLANE: u32 = 0xeeee_eeee;

const DRM_PLANE_TYPE_PRIMARY: u64 = 1;

const CRTC_ID: u32 = 0x10;
const ENCODER_ID: u32 = 0x20;
const CONNECTOR_ID: u32 = 0x30;
// Synthetic object bands above the per-process dumb/FB handle counter and
// distinct from the GEM (0x1000_0000) and syncobj (0x2000_0000) bands.
const PLANE_ID: u32 = 0x3000_0001;
const PROP_PLANE_TYPE_ID: u32 = 0x3000_0002;

const MAX_DRM_CLIENTS: usize = 64;
const NO_MASTER: u32 = 0;
/// Internal context for `FERRUM_GPU_3D_CLEAR`.  Client contexts occupy ids
/// 1..=MAX_DRM_CLIENTS; this one never collides with Mesa's.
const PRIVATE_CTX_ID: u32 = 0xffff_fff0;

const ENOENT: i32 = -2;
const EEXIST: i32 = -17;
const EIO: i32 = -5;
const EBADF: i32 = -9;
const ENOMEM: i32 = -12;
const EACCES: i32 = -13;
const EFAULT: i32 = -14;
const EBUSY: i32 = -16;
const EINTR: i32 = -4;
const ENODEV: i32 = -19;
const EINVAL: i32 = -22;
const ENOTTY: i32 = -25;
const EOPNOTSUPP: i32 = -95;
const ENOSYS: i32 = -38;
const ETIMEDOUT: i32 = -110;

const DRM_NODE_CARD: u8 = 0;
const DRM_NODE_RENDER: u8 = 1;

const DMABUF_ACC_RDWR: u32 = 2;
const MAX_DMABUF_IO_BYTES: usize = 1024 * 1024;

#[repr(C)]
#[derive(Clone, Copy)]
struct Desc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

#[repr(C)]
struct Avail {
    flags: u16,
    idx: u16,
    ring: [u16; MAX_Q],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UsedElem {
    id: u32,
    len: u32,
}

#[repr(C)]
struct Used {
    flags: u16,
    idx: u16,
    ring: [UsedElem; MAX_Q],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CtrlHdr {
    type_: u32,
    flags: u32,
    fence_id: u64,
    ctx_id: u32,
    padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DisplayOne {
    r: Rect,
    enabled: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RespDisplayInfo {
    hdr: CtrlHdr,
    pmodes: [DisplayOne; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Create2D {
    hdr: CtrlHdr,
    resource_id: u32,
    format: u32,
    width: u32,
    height: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BackingEntry {
    addr: u64,
    length: u32,
    padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AttachBacking {
    hdr: CtrlHdr,
    resource_id: u32,
    nr_entries: u32,
    entry: BackingEntry,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SetScanout {
    hdr: CtrlHdr,
    r: Rect,
    scanout_id: u32,
    resource_id: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ResourceFlush {
    hdr: CtrlHdr,
    r: Rect,
    resource_id: u32,
    padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TransferToHost2D {
    hdr: CtrlHdr,
    r: Rect,
    offset: u64,
    resource_id: u32,
    padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ResourceUnref {
    hdr: CtrlHdr,
    resource_id: u32,
    padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct GetCapsetInfo {
    hdr: CtrlHdr,
    capset_index: u32,
    padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RespCapsetInfo {
    hdr: CtrlHdr,
    capset_id: u32,
    capset_max_version: u32,
    capset_max_size: u32,
    padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct GetCapset {
    hdr: CtrlHdr,
    capset_id: u32,
    capset_version: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CtxCreate {
    hdr: CtrlHdr,
    nlen: u32,
    context_init: u32,
    debug_name: [u8; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CtxResource {
    hdr: CtrlHdr,
    resource_id: u32,
    padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Create3D {
    hdr: CtrlHdr,
    resource_id: u32,
    target: u32,
    format: u32,
    bind: u32,
    width: u32,
    height: u32,
    depth: u32,
    array_size: u32,
    last_level: u32,
    nr_samples: u32,
    flags: u32,
    padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct GpuBox {
    x: u32,
    y: u32,
    z: u32,
    w: u32,
    h: u32,
    d: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TransferHost3D {
    hdr: CtrlHdr,
    box_: GpuBox,
    offset: u64,
    resource_id: u32,
    level: u32,
    stride: u32,
    layer_stride: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CmdSubmit {
    hdr: CtrlHdr,
    size: u32,
    padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapsetRecord {
    id: u32,
    version: u32,
    size: u32,
    hash: u32,
}

#[derive(Clone, Copy, Default)]
struct Cap {
    bar: u8,
    offset: u32,
    length: u32,
}

struct GpuState {
    present: bool,
    broken: bool,
    common: u64,
    notify: u64,
    notify_off: u16,
    qsize: u16,
    desc_pa: u64,
    avail_pa: u64,
    used_pa: u64,
    cmd_pa: u64,
    resp_pa: u64,
    last_used: u16,
    avail_idx: u16,
    display_w: u32,
    display_h: u32,
    display_enabled: bool,
    bus: u8,
    dev: u8,
    func: u8,
    /// KMS framebuffer id currently bound to scanout 0, as reported by
    /// GETCRTC/GETPLANE.  An ADDFB2 id is `0x4000_0000 + n`; a legacy client
    /// that passes a dumb-buffer handle directly gets that handle back.
    active_fb: u32,
    /// Host resource id currently on scanout 0 (text console, dumb buffer or
    /// virgl texture).  Used to avoid redundant SET_SCANOUT commands when the
    /// same backing is flipped under a different framebuffer id.
    active_res: u32,
    next_handle: u32,
    device_features: u64,
    negotiated_features: u64,
    has_virgl: bool,
    virgl_negotiated: bool,
    cap_count: u32,
    capsets: [CapsetRecord; 4],
    gpu3d_flags: u32,
    gpu3d_stage: u32,
    gpu3d_error: i32,
    last_fence: u64,
    fences_waited: u32,
    verified_handle: u32,
    next_3d_resource: u32,
    /// True while the single virgl 3D context (id 1) is live.  The private
    /// clear path and the virtgpu execbuffer UAPI share it.
    ctx_live: bool,
    /// Capset id negotiated by `VIRTGPU_CONTEXT_INIT` (1 = virgl, 2 = virgl2).
    ctx_capset: u32,
    /// Debug name copied from `VIRTGPU_CONTEXT_PARAM_DEBUG_NAME`, bounded.
    ctx_debug: [u8; 64],
    ctx_debug_len: u32,
    /// Capacity of the contiguous control-command run at `cmd_pa`.
    cmd_bytes: usize,
    next_gem_handle: u32,
    next_syncobj_handle: u32,
    next_fb_id: u32,
    gem_total_bytes: u64,
    /// Page-flip completion sequence.  Every committed scanout buffer bumps
    /// it; a blocking `PAGE_FLIP` reports the sequence it completed and a
    /// `read(2)` on the card node drains the flip events requested with
    /// `DRM_MODE_PAGE_FLIP_EVENT`.
    flip_seq: u64,
    /// `drm_event_vblank` bytes for events requested but not yet read.  The
    /// queue is a fixed ring: a client that requests a flip event and never
    /// reads it can never grow kernel memory, and an overrun is simply
    /// coalesced (the protocol allows dropping intermediate events).
    flip_events: [[u8; DRM_EVENT_BYTES]; MAX_FLIP_EVENTS],
    flip_ev_head: u8,
    flip_ev_tail: u8,
    flip_ev_count: u8,
    /// True while the firmware framebuffer, not scanout 0, carries pixels.
    /// A flip event for a device with no KMS pipeline is never synthesized.
    gamma_size: u32,
    /// Skinny LUT last installed by `SETGAMMA` (identity = empty).  gamma is
    /// accepted only at the connector's real size; this driver reports a
    /// size of 0 so a gamma client can see it is unsupported instead of
    /// silently writing a LUT the display engine ignores.
    gamma_installed: bool,
    /// One-shot request for a flip-complete event, set by `PAGE_FLIP` with
    /// `DRM_MODE_PAGE_FLIP_EVENT` and consumed by the next commit.
    flip_want_event: bool,
    /// Flips whose event has been requested but not yet reported.
    flip_pending: u32,
}

/// `struct drm_event_vblank` is 32 bytes: `struct drm_event` (type u32,
/// length u32) plus sequence u32, tv_sec u32, tv_usec u32, crtc_id u32.  The
/// 64-bit user API pads user_data in, which is part of the 32 bytes.
pub const DRM_EVENT_BYTES: usize = 32;
const DRM_EVENT_FLIP_COMPLETE: u32 = 2;
const MAX_FLIP_EVENTS: usize = 16;

impl GpuState {
    const fn empty() -> Self {
        GpuState {
            present: false,
            broken: false,
            common: 0,
            notify: 0,
            notify_off: 0,
            qsize: 0,
            desc_pa: 0,
            avail_pa: 0,
            used_pa: 0,
            cmd_pa: 0,
            resp_pa: 0,
            last_used: 0,
            avail_idx: 0,
            display_w: 0,
            display_h: 0,
            display_enabled: false,
            bus: 0,
            dev: 0,
            func: 0,
            active_fb: 0,
            active_res: 0,
            next_handle: 1,
            device_features: 0,
            negotiated_features: 0,
            has_virgl: false,
            virgl_negotiated: false,
            cap_count: 0,
            capsets: [CapsetRecord::empty(); 4],
            gpu3d_flags: 0,
            gpu3d_stage: FERRUM_GPU_STAGE_NONE,
            gpu3d_error: 0,
            last_fence: 0,
            fences_waited: 0,
            verified_handle: 0,
            next_3d_resource: 1,
            ctx_live: false,
            ctx_capset: 0,
            ctx_debug: [0; 64],
            ctx_debug_len: 0,
            cmd_bytes: 0,
            next_gem_handle: GEM_HANDLE_BASE,
            next_syncobj_handle: SYNCOBJ_HANDLE_BASE,
            next_fb_id: 1,
            gem_total_bytes: 0,
            flip_seq: 0,
            flip_events: [[0u8; DRM_EVENT_BYTES]; MAX_FLIP_EVENTS],
            flip_ev_head: 0,
            flip_ev_tail: 0,
            flip_ev_count: 0,
            gamma_size: 0,
            gamma_installed: false,
            flip_want_event: false,
            flip_pending: 0,
        }
    }
}

impl CapsetRecord {
    const fn empty() -> Self {
        CapsetRecord {
            id: 0,
            version: 0,
            size: 0,
            hash: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct Buffer {
    used: bool,
    handle: u32,
    owner: u32,
    resource_id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    size: u64,
    pa: u64,
    pages: usize,
    attached: bool,
}

impl Buffer {
    const fn empty() -> Self {
        Buffer {
            used: false,
            handle: 0,
            owner: 0,
            resource_id: 0,
            width: 0,
            height: 0,
            pitch: 0,
            size: 0,
            pa: 0,
            pages: 0,
            attached: false,
        }
    }
}

/// One KMS framebuffer registered with `ADDFB`/`ADDFB2`.  `slot` indexes
/// either `BUFFERS` (dumb) or `GEMS` (virgl resource) and `handle` is the
/// original GEM/dumb handle.  A GEM framebuffer holds one `Gem::refs`
/// reference so closing the handle before `RMFB` cannot free the resource
/// underneath an active scanout.
#[derive(Clone, Copy)]
struct Fb {
    used: bool,
    id: u32,
    owner: u32,
    kind: u8,
    slot: u8,
    handle: u32,
    width: u32,
    height: u32,
    format: u32,
    pitch: u32,
}

impl Fb {
    const fn empty() -> Self {
        Fb {
            used: false,
            id: 0,
            owner: 0,
            kind: FB_KIND_DUMB,
            slot: 0,
            handle: 0,
            width: 0,
            height: 0,
            format: 0,
            pitch: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct Gem {
    used: bool,
    handle: u32,
    handle_live: bool,
    owner: u32,
    width: u32,
    height: u32,
    format: u32,
    flags: u32,
    stride: u32,
    size: u64,
    modifier: u64,
    pa: u64,
    pages: usize,
    refs: u32,
    /// Shared physical-allocation slot (`GEM_ALLOC_NONE` when unused).
    alloc: u16,
    /// Virgl pipe resource type (0 buffer, 2 texture 2D, ...) and format
    /// token.  `format` above stays the Ferrum DRM fourcc used by the private
    /// dumb/GEM path; `virgl_format` is the opaque pipe format requested by
    /// Mesa.  `bind`/`vflags` are likewise host pipe binding flags.
    target: u32,
    virgl_format: u32,
    bind: u32,
    depth: u32,
    array_size: u32,
    last_level: u32,
    nr_samples: u32,
    vflags: u32,
}

impl Gem {
    const fn empty() -> Self {
        Gem {
            used: false,
            handle: 0,
            handle_live: false,
            owner: 0,
            width: 0,
            height: 0,
            format: 0,
            flags: 0,
            stride: 0,
            size: 0,
            modifier: 0,
            pa: 0,
            pages: 0,
            refs: 0,
            alloc: GEM_ALLOC_NONE,
            target: 0,
            virgl_format: 0,
            bind: 0,
            depth: 1,
            array_size: 1,
            last_level: 0,
            nr_samples: 0,
            vflags: 0,
        }
    }
}

/// One physical GEM allocation.  Several per-process `Gem` objects (the
/// exporter's handle and each PRIME import) share an allocation, so pages are
/// freed only after the last object releases it.  `refs` counts objects, not
/// handles/mappings; those are counted by `Gem::refs`.
///
/// The host virgl resource belongs to the allocation, not to one handle:
/// closing the exporter's handle after importing the dma-buf must not destroy
/// the resource the importer is still sampling.  `ctx_mask` records which
/// per-open client contexts have a host `CTX_ATTACH_RESOURCE` reference, so
/// the last object can detach exactly those contexts before the host resource
/// is unref'd.
#[derive(Clone, Copy)]
struct GemAlloc {
    used: bool,
    pa: u64,
    pages: usize,
    size: u64,
    refs: u32,
    res_id: u32,
    res_created: bool,
    ctx_mask: u64,
    /// Attached to the internal `PRIVATE_CTX_ID` for the legacy direct
    /// scanout/clear path (no per-open client token).
    private_ctx: bool,
}

impl GemAlloc {
    const fn empty() -> Self {
        GemAlloc {
            used: false,
            pa: 0,
            pages: 0,
            size: 0,
            refs: 0,
            res_id: 0,
            res_created: false,
            ctx_mask: 0,
            private_ctx: false,
        }
    }
}

/// Binary DRM sync object.  State is real (not a wait that always succeeds):
/// create leaves it unsignaled unless `DRM_SYNCOBJ_CREATE_SIGNALED` is set,
/// `SIGNAL`/`RESET` flip it, and `WAIT` observes that state.
#[derive(Clone, Copy)]
struct SyncObj {
    used: bool,
    handle: u32,
    owner: u32,
    signaled: bool,
}

impl SyncObj {
    const fn empty() -> Self {
        SyncObj {
            used: false,
            handle: 0,
            owner: 0,
            signaled: false,
        }
    }
}

#[derive(Clone, Copy)]
struct Mapping {
    used: bool,
    pml4: u64,
    va: u64,
    len: u64,
    slot: u16,
    kind: u8,
}

impl Mapping {
    const fn empty() -> Self {
        Mapping {
            used: false,
            pml4: 0,
            va: 0,
            len: 0,
            slot: 0,
            kind: MAP_KIND_DUMB,
        }
    }
}

/// Per-open-file-description DRM client state.  The token lives in
/// `OpenFile::offset`, so `dup`/`fork` share one client and the last close
/// releases it.  A client owns at most one magic; master is a device-global
/// slot with at most one owner.
#[derive(Clone, Copy)]
struct DrmClient {
    used: bool,
    gen: u32,
    magic: u32,
    authenticated: bool,
    caps: u32,
    tgid: u32,
    /// One virgl context per open file description.  Xwayland and Mutter are
    /// separate DRM clients and must not share one host context: the old
    /// global id 1 made the second `VIRTGPU_CONTEXT_INIT` report `EEXIST` and
    /// forced Xwayland's glamor onto softpipe.  `ctx_id` is the client slot
    /// plus one, so it is unique among live clients and can be reused only
    /// after `ctx_destroy` in `client_release`.
    ctx_live: bool,
    ctx_id: u32,
    ctx_capset: u32,
    ctx_debug: [u8; 64],
    ctx_debug_len: u32,
}

impl DrmClient {
    const fn empty() -> Self {
        DrmClient {
            used: false,
            gen: 0,
            magic: 0,
            authenticated: false,
            caps: 0,
            tgid: 0,
            ctx_live: false,
            ctx_id: 0,
            ctx_capset: 0,
            ctx_debug: [0; 64],
            ctx_debug_len: 0,
        }
    }
}

// ---- Linux DRM UAPI structures (x86_64) -----------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DrmVersion {
    major: i32,
    minor: i32,
    patchlevel: i32,
    name_len: usize,
    name: *mut u8,
    date_len: usize,
    date: *mut u8,
    desc_len: usize,
    desc: *mut u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmGetCap {
    capability: u64,
    value: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmUnique {
    unique_len: u64,
    unique: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmAuth {
    magic: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmSetClientCap {
    capability: u64,
    value: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeGetPlaneRes {
    plane_id_ptr: u64,
    count_planes: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeGetPlane {
    plane_id: u32,
    crtc_id: u32,
    fb_id: u32,
    possible_crtcs: u32,
    gamma_size: u32,
    count_format_types: u32,
    format_type_ptr: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeGetProperty {
    values_ptr: u64,
    enum_blob_ptr: u64,
    prop_id: u32,
    flags: u32,
    name: [u8; 32],
    count_values: u32,
    count_enum_blobs: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModePropertyEnum {
    value: u64,
    name: [u8; 32],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeObjGetProperties {
    props_ptr: u64,
    prop_values_ptr: u64,
    count_props: u32,
    obj_id: u32,
    obj_type: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeGetBlob {
    blob_id: u32,
    length: u32,
    data: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeModeinfo {
    clock: u32,
    hdisplay: u16,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    vdisplay: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    type_: u32,
    name: [u8; 32],
}

impl DrmModeModeinfo {
    const fn empty() -> Self {
        DrmModeModeinfo {
            clock: 0,
            hdisplay: 0,
            hsync_start: 0,
            hsync_end: 0,
            htotal: 0,
            hskew: 0,
            vdisplay: 0,
            vsync_start: 0,
            vsync_end: 0,
            vtotal: 0,
            vscan: 0,
            vrefresh: 0,
            flags: 0,
            type_: 0,
            name: [0; 32],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeCardRes {
    fb_id_ptr: u64,
    crtc_id_ptr: u64,
    connector_id_ptr: u64,
    encoder_id_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeGetCrtc {
    set_connectors_ptr: u64,
    count_connectors: u32,
    crtc_id: u32,
    fb_id: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    mode_valid: u32,
    mode: DrmModeModeinfo,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeGetEncoder {
    encoder_id: u32,
    encoder_type: u32,
    crtc_id: u32,
    possible_crtcs: u32,
    possible_clones: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeGetConnector {
    encoders_ptr: u64,
    modes_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    count_modes: u32,
    count_props: u32,
    count_encoders: u32,
    encoder_id: u32,
    connector_id: u32,
    connector_type: u32,
    connector_type_id: u32,
    connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeCreateDumb {
    height: u32,
    width: u32,
    bpp: u32,
    flags: u32,
    handle: u32,
    pitch: u32,
    size: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeMapDumb {
    handle: u32,
    pad: u32,
    offset: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeDestroyDumb {
    handle: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeFbDirtyCmd {
    fb_id: u32,
    flags: u32,
    color: u32,
    num_clips: u32,
    clips_ptr: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeCrtcPageFlip {
    crtc_id: u32,
    fb_id: u32,
    flags: u32,
    reserved: u32,
    user_data: u64,
}

/// Legacy `drm_mode_fb_cmd` (ADDFB/GETFB).
#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeFbCmd {
    fb_id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    bpp: u32,
    depth: u32,
    handle: u32,
}

/// Multi-plane `drm_mode_fb_cmd2` (ADDFB2/GETFB2).  This driver accepts one
/// XRGB8888 plane, no modifiers, and an offset of zero.
#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeFbCmd2 {
    fb_id: u32,
    width: u32,
    height: u32,
    pixel_format: u32,
    flags: u32,
    handles: [u32; 4],
    pitches: [u32; 4],
    offsets: [u32; 4],
    modifier: [u64; 4],
}

// ---- Ferrum GPU UAPI (private ioctls on /dev/dri/card0) -------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct FerrumGpuInfo {
    abi: u32,
    flags: u32,
    device_features_lo: u32,
    device_features_hi: u32,
    negotiated_lo: u32,
    negotiated_hi: u32,
    capset_count: u32,
    capset_id: [u32; 4],
    capset_version: [u32; 4],
    capset_size: [u32; 4],
    capset_hash: [u32; 4],
    display_width: u32,
    display_height: u32,
    max_bo_bytes: u32,
    live_bos: u32,
    max_bos: u32,
    fences_waited: u32,
    stage: u32,
    last_error: i32,
    last_fence: u64,
    verified_handle: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FerrumGemCreate {
    width: u32,
    height: u32,
    format: u32,
    flags: u32,
    modifier: u64,
    handle: u32,
    stride: u32,
    size: u64,
    usage: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FerrumGemInfo {
    handle: u32,
    width: u32,
    height: u32,
    format: u32,
    flags: u32,
    pad0: u32,
    size: u64,
    modifier: u64,
    stride: u32,
    refs: u32,
    pad1: u32,
    pad2: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FerrumGemMap {
    handle: u32,
    pad: u32,
    offset: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FerrumGemDestroy {
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FerrumGpuClear {
    handle: u32,
    flags: u32,
    rgba: u32,
    pad: u32,
    fence: u64,
    pixel_ok: u32,
    stage: u32,
    sample: u32,
    error: u32,
}

// ---- Standard DRM UAPI structures (x86_64) --------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmGemClose {
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmPrimeHandle {
    handle: u32,
    flags: u32,
    fd: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmVirtgpuMap {
    offset: u64,
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmVirtgpuGetparam {
    param: u64,
    value: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmVirtgpuGetCaps {
    cap_set_id: u32,
    cap_set_ver: u32,
    addr: u64,
    size: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmVirtgpuResourceCreate {
    target: u32,
    format: u32,
    bind: u32,
    width: u32,
    height: u32,
    depth: u32,
    array_size: u32,
    last_level: u32,
    nr_samples: u32,
    flags: u32,
    bo_handle: u32,
    res_handle: u32,
    size: u32,
    stride: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmVirtgpuResourceInfo {
    bo_handle: u32,
    res_handle: u32,
    size: u32,
    blob_mem: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmVirtgpu3dBox {
    x: u32,
    y: u32,
    z: u32,
    w: u32,
    h: u32,
    d: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmVirtgpuTransfer {
    bo_handle: u32,
    box_: DrmVirtgpu3dBox,
    level: u32,
    offset: u32,
    stride: u32,
    layer_stride: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmVirtgpu3dWait {
    handle: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmVirtgpuExecbuffer {
    flags: u32,
    size: u32,
    command: u64,
    bo_handles: u64,
    num_bo_handles: u32,
    fence_fd: i32,
    ring_idx: u32,
    syncobj_stride: u32,
    num_in_syncobjs: u32,
    num_out_syncobjs: u32,
    in_syncobjs: u64,
    out_syncobjs: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmVirtgpuContextSetParam {
    param: u64,
    value: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmVirtgpuContextInit {
    num_params: u32,
    pad: u32,
    ctx_set_params: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmSyncObjCreate {
    handle: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmSyncObjDestroy {
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmSyncObjWait {
    handles: u64,
    timeout_nsec: i64,
    count_handles: u32,
    flags: u32,
    first_signaled: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmSyncObjArray {
    handles: u64,
    count_handles: u32,
    pad: u32,
}

const _: () = assert!(core::mem::size_of::<FerrumGpuInfo>() == 144);
const _: () = assert!(core::mem::size_of::<FerrumGemCreate>() == 48);
const _: () = assert!(core::mem::size_of::<FerrumGemInfo>() == 56);
const _: () = assert!(core::mem::size_of::<FerrumGemMap>() == 16);
const _: () = assert!(core::mem::size_of::<FerrumGpuClear>() == 40);
const _: () = assert!(core::mem::size_of::<DrmGemClose>() == 8);
const _: () = assert!(core::mem::size_of::<DrmPrimeHandle>() == 12);
const _: () = assert!(core::mem::size_of::<DrmSyncObjCreate>() == 8);
const _: () = assert!(core::mem::size_of::<DrmSyncObjDestroy>() == 8);
const _: () = assert!(core::mem::size_of::<DrmSyncObjWait>() == 32);
const _: () = assert!(core::mem::size_of::<DrmSyncObjArray>() == 16);

const _: () = assert!(core::mem::size_of::<DrmVersion>() == 64);
const _: () = assert!(core::mem::size_of::<DrmGetCap>() == 16);
const _: () = assert!(core::mem::size_of::<DrmUnique>() == 16);
const _: () = assert!(core::mem::size_of::<DrmAuth>() == 4);
const _: () = assert!(core::mem::size_of::<DrmSetClientCap>() == 16);
const _: () = assert!(core::mem::size_of::<DrmModeGetPlaneRes>() == 16);
const _: () = assert!(core::mem::size_of::<DrmModeGetPlane>() == 32);
const _: () = assert!(core::mem::size_of::<DrmModeGetProperty>() == 64);
const _: () = assert!(core::mem::size_of::<DrmModePropertyEnum>() == 40);
const _: () = assert!(core::mem::size_of::<DrmModeObjGetProperties>() == 32);
const _: () = assert!(core::mem::size_of::<DrmModeGetBlob>() == 16);
const _: () = assert!(core::mem::size_of::<DrmModeModeinfo>() == 68);
const _: () = assert!(core::mem::size_of::<DrmModeCardRes>() == 64);
const _: () = assert!(core::mem::size_of::<DrmModeGetCrtc>() == 104);
const _: () = assert!(core::mem::size_of::<DrmModeGetConnector>() == 80);
const _: () = assert!(core::mem::size_of::<DrmModeCreateDumb>() == 32);
const _: () = assert!(core::mem::size_of::<DrmModeFbCmd>() == 28);
const _: () = assert!(core::mem::size_of::<DrmModeFbCmd2>() == 104);
const _: () = assert!(core::mem::size_of::<DrmModeFbDirtyCmd>() == 24);
const _: () = assert!(core::mem::size_of::<CtrlHdr>() == 24);
const _: () = assert!(core::mem::size_of::<Create2D>() == 40);
const _: () = assert!(core::mem::size_of::<AttachBacking>() == 48);
const _: () = assert!(core::mem::size_of::<SetScanout>() == 48);
const _: () = assert!(core::mem::size_of::<TransferToHost2D>() == 56);
const _: () = assert!(core::mem::size_of::<GetCapsetInfo>() == 32);
const _: () = assert!(core::mem::size_of::<RespCapsetInfo>() == 40);
const _: () = assert!(core::mem::size_of::<CtxCreate>() == 96);
const _: () = assert!(core::mem::size_of::<CtxResource>() == 32);
const _: () = assert!(core::mem::size_of::<Create3D>() == 72);
const _: () = assert!(core::mem::size_of::<TransferHost3D>() == 72);
const _: () = assert!(core::mem::size_of::<CmdSubmit>() == 32);

static PRESENT: AtomicBool = AtomicBool::new(false);
static DRM_LOCK: IrqSpinLock = IrqSpinLock::new();
static NEXT_CLIENT_GEN: AtomicU32 = AtomicU32::new(1);
static NEXT_MAGIC: AtomicU32 = AtomicU32::new(0x4d52_0001);
static mut GPU: GpuState = GpuState::empty();
static mut CLIENTS: [DrmClient; MAX_DRM_CLIENTS] = [DrmClient::empty(); MAX_DRM_CLIENTS];
/// Encoded `index + 1` of the current master, or `NO_MASTER`.
static mut MASTER_SLOT: u32 = NO_MASTER;
static mut BUFFERS: [Buffer; MAX_BUFFERS] = [Buffer::empty(); MAX_BUFFERS];
static mut FBS: [Fb; MAX_FBS] = [Fb::empty(); MAX_FBS];
static mut GEMS: [Gem; MAX_GEMS] = [Gem::empty(); MAX_GEMS];
static mut GEM_ALLOCS: [GemAlloc; MAX_GEMS] = [GemAlloc::empty(); MAX_GEMS];
static mut SYNCOBJS: [SyncObj; MAX_SYNCOBJS] = [SyncObj::empty(); MAX_SYNCOBJS];
static mut MAPPINGS: [Mapping; MAX_MAPPINGS] = [Mapping::empty(); MAX_MAPPINGS];

// ---- MMIO helpers ---------------------------------------------------------

#[inline]
unsafe fn rd8(a: u64) -> u8 {
    ptr::read_volatile(a as *const u8)
}
#[inline]
unsafe fn rd16(a: u64) -> u16 {
    ptr::read_volatile(a as *const u16)
}
#[inline]
unsafe fn rd32(a: u64) -> u32 {
    ptr::read_volatile(a as *const u32)
}
#[inline]
unsafe fn wr8(a: u64, v: u8) {
    ptr::write_volatile(a as *mut u8, v);
}
#[inline]
unsafe fn wr16(a: u64, v: u16) {
    ptr::write_volatile(a as *mut u16, v);
}
#[inline]
unsafe fn wr32(a: u64, v: u32) {
    ptr::write_volatile(a as *mut u32, v);
}
#[inline]
unsafe fn wr64(a: u64, v: u64) {
    ptr::write_volatile(a as *mut u64, v);
}

pub fn present() -> bool {
    PRESENT.load(Ordering::Acquire)
}

/// PCI location of the virtio-gpu function (`bus`, `device`, `function`).
/// Used by `/sys/class/drm/card0/device` and `/sys/dev/char/226:*` to point
/// at the device that really owns the DRM nodes.
pub fn pci_address() -> Option<(u8, u8, u8)> {
    if !present() {
        return None;
    }
    let g = unsafe { &*ptr::addr_of!(GPU) };
    if g.bus == 0 && g.dev == 0 && g.func == 0 {
        return None;
    }
    Some((g.bus, g.dev, g.func))
}

/// Live KMS mode geometry.  `None` when the device has no display mode
/// (render-only or a failed modeset); sysfs must not invent a mode then.
pub fn display_geometry() -> Option<(u32, u32)> {
    if !present() {
        return None;
    }
    let g = unsafe { &*ptr::addr_of!(GPU) };
    if g.display_w == 0 || g.display_h == 0 {
        None
    } else {
        Some((g.display_w, g.display_h))
    }
}

/// Name of the single built-in connector (virtio-gpu `Virtual-1`).
pub fn connector_name() -> &'static str {
    "Virtual-1"
}

// ---- Primary-node client/master state -------------------------------------
//
// The token is stored in the open description's `offset`, so a dup or fork
// shares one client and the last close (or process teardown through the fd
// table) releases it.  Every accessor below runs with `DRM_LOCK` held.

fn client_index_locked(token: u64) -> Option<usize> {
    let index = (token as u32).checked_sub(1)? as usize;
    let gen = (token >> 32) as u32;
    if index >= MAX_DRM_CLIENTS || gen == 0 {
        return None;
    }
    let client = unsafe { (*ptr::addr_of!(CLIENTS))[index] };
    if client.used && client.gen == gen {
        Some(index)
    } else {
        None
    }
}

/// Allocate a client for a new DRM open description.  `None` means the
/// bounded client table is full; the open fails instead of silently sharing
/// another client's master/auth state.
pub fn client_open() -> Option<u64> {
    if !present() {
        return None;
    }
    let _g = DRM_LOCK.lock();
    unsafe {
        let clients = &mut *ptr::addr_of_mut!(CLIENTS);
        let index = clients.iter().position(|c| !c.used)?;
        let gen = loop {
            let g = NEXT_CLIENT_GEN.fetch_add(1, Ordering::Relaxed);
            if g != 0 {
                break g;
            }
        };
        clients[index] = DrmClient {
            used: true,
            gen,
            magic: 0,
            authenticated: false,
            caps: 0,
            tgid: crate::sched::current_tgid(),
            ctx_live: false,
            ctx_id: index as u32 + 1,
            ctx_capset: 0,
            ctx_debug: [0; 64],
            ctx_debug_len: 0,
        };
        Some(((gen as u64) << 32) | (index as u64 + 1))
    }
}

/// Clear this client's attachment bit from every allocation and drop its
/// context.  The host resource stays alive while any imported handle exists;
/// another client re-attaches it to its own context on first use.
unsafe fn client_ctx_release(index: usize) {
    let ctx_id = {
        let client = &(*ptr::addr_of!(CLIENTS))[index];
        if !client.ctx_live {
            0
        } else {
            client.ctx_id
        }
    };
    let bit = 1u64 << index;
    let allocs = &mut *ptr::addr_of_mut!(GEM_ALLOCS);
    for alloc in allocs.iter_mut() {
        if alloc.used {
            alloc.ctx_mask &= !bit;
        }
    }
    if ctx_id != 0 {
        ctx_destroy(ctx_id);
    }
    let client = &mut (*ptr::addr_of_mut!(CLIENTS))[index];
    client.ctx_live = false;
    client.ctx_capset = 0;
    client.ctx_debug_len = 0;
}

/// Release a DRM open description.  Dropping the current master immediately
/// clears the global master slot so another compositor can acquire it; a
/// dead master is never leaked.
pub fn client_release(token: u64) {
    if token == 0 {
        return;
    }
    let _g = DRM_LOCK.lock();
    let Some(index) = client_index_locked(token) else {
        return;
    };
    unsafe {
        if MASTER_SLOT == index as u32 + 1 {
            MASTER_SLOT = NO_MASTER;
        }
        client_ctx_release(index);
        (*ptr::addr_of_mut!(CLIENTS))[index] = DrmClient::empty();
    }
}

fn ensure_client_magic(index: usize) -> u32 {
    unsafe {
        let client = &mut (*ptr::addr_of_mut!(CLIENTS))[index];
        if client.magic == 0 {
            let mut magic = NEXT_MAGIC.fetch_add(1, Ordering::Relaxed);
            if magic == 0 {
                magic = NEXT_MAGIC.fetch_add(1, Ordering::Relaxed);
            }
            client.magic = magic;
        }
        client.magic
    }
}

/// True when this client may perform a legacy modeset ioctl.  While no client
/// is master the historical single-client behavior is preserved; once a
/// master exists, every other primary-node client gets `EACCES`.
fn kms_allowed(token: u64) -> bool {
    let Some(index) = client_index_locked(token) else {
        return false;
    };
    unsafe { MASTER_SLOT == NO_MASTER || MASTER_SLOT == index as u32 + 1 }
}

fn is_master(token: u64) -> bool {
    let Some(index) = client_index_locked(token) else {
        return false;
    };
    unsafe { MASTER_SLOT == index as u32 + 1 }
}

// ---- PCI capability parsing and BAR mapping ------------------------------

unsafe fn parse_caps(dev: &PciDevice) -> Option<(Cap, Cap)> {
    let status = dev.read32(0x04) >> 16;
    if status & 0x10 == 0 {
        return None;
    }
    let mut ptr = pci::read8(dev.bus, dev.dev, dev.func, 0x34) & !3;
    let mut common = Cap::default();
    let mut notify = Cap::default();
    for _ in 0..48 {
        if ptr == 0 {
            break;
        }
        let id = pci::read8(dev.bus, dev.dev, dev.func, ptr);
        let next = pci::read8(dev.bus, dev.dev, dev.func, ptr + 1);
        let len = pci::read8(dev.bus, dev.dev, dev.func, ptr + 2);
        if id == 0x09 && len >= 16 {
            let cfg_type = pci::read8(dev.bus, dev.dev, dev.func, ptr + 3);
            let bar = pci::read8(dev.bus, dev.dev, dev.func, ptr + 4);
            let offset = pci::read32(dev.bus, dev.dev, dev.func, ptr + 8);
            let length = pci::read32(dev.bus, dev.dev, dev.func, ptr + 12);
            let cap = Cap {
                bar,
                offset,
                length,
            };
            match cfg_type {
                1 => common = cap,
                2 => notify = cap,
                _ => {}
            }
        }
        ptr = next & !3;
    }
    if common.length < 0x34 || notify.length < 4 || common.bar as usize >= 6 {
        return None;
    }
    Some((common, notify))
}

unsafe fn map_cap_bar(
    dev: &PciDevice,
    cap: Cap,
    windows: &mut [u64; 6],
) -> Option<u64> {
    let index = cap.bar as usize;
    if index >= 6 || cap.length == 0 {
        return None;
    }
    let size = dev.bar_size[index] as u64;
    let bar = dev.bar[index];
    if bar == 0 || size == 0 || size > MAX_BAR_BYTES {
        return None;
    }
    let end = (cap.offset as u64).checked_add(cap.length as u64)?;
    if end > size {
        return None;
    }
    if bar.checked_add(size).map_or(true, |e| e > (1u64 << 52)) {
        return None;
    }
    if windows[index] == 0 {
        let va = DEVICE_WINDOW.checked_add(index as u64 * BAR_STRIDE)?;
        let pages = size.div_ceil(4096);
        for p in 0..pages {
            let pa = bar.checked_add(p * 4096)?;
            if !vmm::map_page(
                vmm::kernel_pml4_phys(),
                va + p * 4096,
                pa,
                vmm::PRESENT | vmm::WRITE | vmm::PCD | vmm::NX,
                || pmm::alloc_zeroed_page(),
            ) {
                return None;
            }
        }
        vmm::flush_tlb();
        windows[index] = va;
    }
    Some(windows[index] + cap.offset as u64)
}

// ---- Control queue --------------------------------------------------------

unsafe fn submit_timeout(cmd_len: usize, expected: u32, timeout_hz: u64) -> Result<(), i32> {
    let g = &mut *ptr::addr_of_mut!(GPU);
    if !g.present || g.broken || g.cmd_bytes == 0 || cmd_len > g.cmd_bytes {
        return Err(EIO);
    }
    let desc = g.desc_pa as *mut Desc;
    ptr::write_volatile(ptr::addr_of_mut!((*desc).len), cmd_len as u32);
    fence(Ordering::SeqCst);

    let avail = g.avail_pa as *mut Avail;
    let ai = ptr::read_volatile(ptr::addr_of!((*avail).idx));
    let slot = (ai as usize) % (g.qsize as usize);
    ptr::write_volatile(ptr::addr_of_mut!((*avail).ring[slot]), 0);
    fence(Ordering::SeqCst);
    ptr::write_volatile(ptr::addr_of_mut!((*avail).idx), ai.wrapping_add(1));
    g.avail_idx = ai.wrapping_add(1);
    fence(Ordering::SeqCst);
    wr16(g.notify + g.notify_off as u64 * 4, 0);
    fence(Ordering::SeqCst);

    let used = g.used_pa as *const Used;
    let hz = crate::pit::tsc_hz().max(1);
    let start = crate::pit::tsc();
    let budget = hz.saturating_mul(timeout_hz);
    loop {
        let used_idx = ptr::read_volatile(ptr::addr_of!((*used).idx));
        if used_idx != g.last_used {
            let slot = (g.last_used as usize) % (g.qsize as usize);
            let elem = ptr::read_volatile(ptr::addr_of!((*used).ring[slot]));
            g.last_used = g.last_used.wrapping_add(1);
            if elem.id != 0 {
                g.broken = true;
                return Err(EIO);
            }
            fence(Ordering::SeqCst);
            let resp_type = ptr::read_volatile(g.resp_pa as *const u32);
            if resp_type >= VIRTIO_GPU_RESP_ERR_UNSPEC && resp_type < 0x1300 {
                return Err(match resp_type {
                    VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY => ENOMEM,
                    VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID
                    | VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID => ENOENT,
                    VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER
                    | VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID => EINVAL,
                    _ => EIO,
                });
            }
            if resp_type != expected {
                return Err(EIO);
            }
            return Ok(());
        }
        if crate::pit::tsc().wrapping_sub(start) > budget {
            g.broken = true;
            return Err(ETIMEDOUT);
        }
        core::hint::spin_loop();
    }
}

unsafe fn submit(cmd_len: usize, expected: u32) -> Result<(), i32> {
    submit_timeout(cmd_len, expected, 1) // 500 ms, bounded 2D/KMS path
}

/// Fence id copied into the response header by the device.
unsafe fn response_fence_value() -> u64 {
    let g = &*ptr::addr_of!(GPU);
    ptr::read_volatile((g.resp_pa + 8) as *const u64)
}

unsafe fn send<T>(value: &T, expected: u32) -> Result<(), i32> {
    let g = &*ptr::addr_of!(GPU);
    if core::mem::size_of::<T>() > g.cmd_bytes {
        return Err(EINVAL);
    }
    ptr::copy_nonoverlapping(
        value as *const T as *const u8,
        g.cmd_pa as *mut u8,
        core::mem::size_of::<T>(),
    );
    submit(core::mem::size_of::<T>(), expected)
}

unsafe fn get_display_info() -> Result<(u32, u32, bool), i32> {
    let mut hdr = CtrlHdr::default();
    hdr.type_ = VIRTIO_GPU_CMD_GET_DISPLAY_INFO;
    send(&hdr, VIRTIO_GPU_RESP_OK_DISPLAY_INFO)?;
    let resp = (*ptr::addr_of!(GPU)).resp_pa as *const RespDisplayInfo;
    let mut fallback = (0u32, 0u32);
    for m in (*resp).pmodes.iter() {
        if m.r.width == 0 || m.r.height == 0 {
            continue;
        }
        if fallback.0 == 0 {
            fallback = (m.r.width, m.r.height);
        }
        if m.enabled != 0 {
            return Ok((m.r.width, m.r.height, true));
        }
    }
    if fallback.0 != 0 {
        return Ok((fallback.0, fallback.1, false));
    }
    Ok((1024, 768, false))
}

unsafe fn resource_create_2d(id: u32, width: u32, height: u32) -> Result<(), i32> {
    let mut cmd = Create2D {
        hdr: CtrlHdr::default(),
        resource_id: id,
        format: VIRTIO_GPU_FORMAT_XRGB8888,
        width,
        height,
    };
    cmd.hdr.type_ = VIRTIO_GPU_CMD_RESOURCE_CREATE_2D;
    send(&cmd, VIRTIO_GPU_RESP_OK_NODATA)
}

unsafe fn resource_attach(id: u32, pa: u64, length: u64) -> Result<(), i32> {
    if length == 0 || length > u32::MAX as u64 {
        return Err(EINVAL);
    }
    let mut cmd = AttachBacking {
        hdr: CtrlHdr::default(),
        resource_id: id,
        nr_entries: 1,
        entry: BackingEntry {
            addr: pa,
            length: length as u32,
            padding: 0,
        },
    };
    cmd.hdr.type_ = VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING;
    send(&cmd, VIRTIO_GPU_RESP_OK_NODATA)
}

unsafe fn resource_unref(id: u32) -> Result<(), i32> {
    let mut cmd = ResourceUnref {
        hdr: CtrlHdr::default(),
        resource_id: id,
        padding: 0,
    };
    cmd.hdr.type_ = VIRTIO_GPU_CMD_RESOURCE_UNREF;
    send(&cmd, VIRTIO_GPU_RESP_OK_NODATA)
}

unsafe fn transfer_to_host(buf: &Buffer) -> Result<(), i32> {
    let mut cmd = TransferToHost2D {
        hdr: CtrlHdr::default(),
        r: Rect {
            x: 0,
            y: 0,
            width: buf.width,
            height: buf.height,
        },
        offset: 0,
        resource_id: buf.resource_id,
        padding: 0,
    };
    cmd.hdr.type_ = VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D;
    send(&cmd, VIRTIO_GPU_RESP_OK_NODATA)
}

unsafe fn resource_flush_id(resource_id: u32, width: u32, height: u32) -> Result<(), i32> {
    let mut cmd = ResourceFlush {
        hdr: CtrlHdr::default(),
        r: Rect {
            x: 0,
            y: 0,
            width,
            height,
        },
        resource_id,
        padding: 0,
    };
    cmd.hdr.type_ = VIRTIO_GPU_CMD_RESOURCE_FLUSH;
    send(&cmd, VIRTIO_GPU_RESP_OK_NODATA)
}

unsafe fn resource_flush(buf: &Buffer) -> Result<(), i32> {
    resource_flush_id(buf.resource_id, buf.width, buf.height)
}

unsafe fn set_scanout(resource_id: u32, width: u32, height: u32) -> Result<(), i32> {
    let mut cmd = SetScanout {
        hdr: CtrlHdr::default(),
        r: Rect {
            x: 0,
            y: 0,
            width,
            height,
        },
        scanout_id: 0,
        resource_id,
    };
    cmd.hdr.type_ = VIRTIO_GPU_CMD_SET_SCANOUT;
    send(&cmd, VIRTIO_GPU_RESP_OK_NODATA)
}

// ---- Capability/capset probe ---------------------------------------------

unsafe fn get_capset_info(index: u32) -> Result<(u32, u32, u32), i32> {
    let mut cmd = GetCapsetInfo::default();
    cmd.hdr.type_ = VIRTIO_GPU_CMD_GET_CAPSET_INFO;
    cmd.capset_index = index;
    send(&cmd, VIRTIO_GPU_RESP_OK_CAPSET_INFO)?;
    let g = &*ptr::addr_of!(GPU);
    let resp = &*(g.resp_pa as *const RespCapsetInfo);
    Ok((resp.capset_id, resp.capset_max_version, resp.capset_max_size))
}

fn fnv1a32(data: &[u8]) -> u32 {
    let mut h = 0x811c_9dc5u32;
    for b in data {
        h ^= *b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// Downloaded capset payloads.  The device returns them through the control
/// queue response page; keeping a copy lets `VIRTGPU_GET_CAPS` serve Mesa
/// without re-issuing a device command (and without holding `DRM_LOCK` across
/// an unbounded host round trip).
static mut CAPSET_DATA: [[u8; MAX_CAPSET_BYTES as usize]; 4] =
    [[0; MAX_CAPSET_BYTES as usize]; 4];

unsafe fn get_capset_data(index: u32, id: u32, version: u32, size: u32) -> Result<u32, i32> {
    if size == 0 || size > MAX_CAPSET_BYTES || index >= 4 {
        return Err(EINVAL);
    }
    let mut cmd = GetCapset::default();
    cmd.hdr.type_ = VIRTIO_GPU_CMD_GET_CAPSET;
    cmd.capset_id = id;
    cmd.capset_version = version;
    send(&cmd, VIRTIO_GPU_RESP_OK_CAPSET)?;
    let g = &*ptr::addr_of!(GPU);
    let data = core::slice::from_raw_parts((g.resp_pa + 24) as *const u8, size as usize);
    let dst = &mut (*ptr::addr_of_mut!(CAPSET_DATA))[index as usize];
    ptr::copy_nonoverlapping(data.as_ptr(), dst.as_mut_ptr(), size as usize);
    Ok(fnv1a32(data))
}

static mut CAPSET_NAMES: [[u8; 8]; 4] = [[0; 8]; 4];

unsafe fn probe_capsets() {
    let mut records = [CapsetRecord::empty(); 4];
    let mut count = 0u32;
    for index in 0u32..4 {
        let Ok((id, version, size)) = get_capset_info(index) else {
            break;
        };
        if id == 0 || size == 0 {
            break;
        }
        let hash = get_capset_data(index, id, version, size).unwrap_or(0);
        records[index as usize] = CapsetRecord {
            id,
            version,
            size,
            hash,
        };
        count = index + 1;
    }
    let g = &mut *ptr::addr_of_mut!(GPU);
    g.capsets = records;
    g.cap_count = count;
    if count > 0 {
        g.gpu3d_flags |= FERRUM_GPU_CAP_CAPSET;
        g.gpu3d_stage = FERRUM_GPU_STAGE_CAPSET;
    }
}

fn capset_name(id: u32) -> &'static str {
    match id {
        VIRTIO_GPU_CAPSET_VIRGL => "virgl",
        VIRTIO_GPU_CAPSET_VIRGL2 => "virgl2",
        _ => "other",
    }
}

// ---- Initialisation -------------------------------------------------------

unsafe fn setup(dev: &PciDevice) -> Result<(), i32> {
    let Some((cc, nc)) = parse_caps(dev) else {
        return Err(ENODEV);
    };
    let mut windows = [0u64; 6];
    let Some(common) = map_cap_bar(dev, cc, &mut windows) else {
        return Err(EINVAL);
    };
    let Some(notify) = map_cap_bar(dev, nc, &mut windows) else {
        return Err(EINVAL);
    };

    pci::enable_device(dev);

    wr8(common + 0x14, 0);
    for _ in 0..1000 {
        if rd8(common + 0x14) == 0 {
            break;
        }
    }
    if rd8(common + 0x14) != 0 {
        return Err(EIO);
    }
    wr8(common + 0x14, 1); // ACKNOWLEDGE
    wr8(common + 0x14, 3); // ACKNOWLEDGE | DRIVER

    // Read both feature words, require VIRTIO_F_VERSION_1 (bit 32) and
    // negotiate VIRTIO_GPU_F_VIRGL only when the device offers it.
    wr32(common + 0x00, 0);
    let flo = rd32(common + 0x04);
    wr32(common + 0x00, 1);
    let fhi = rd32(common + 0x04);
    if fhi & 1 == 0 {
        return Err(EOPNOTSUPP);
    }
    let device_features = ((fhi as u64) << 32) | flo as u64;
    let has_virgl = flo & VIRTIO_GPU_F_VIRGL != 0;
    let mut nego_lo = 0u32;
    if has_virgl {
        nego_lo |= VIRTIO_GPU_F_VIRGL;
    }
    wr32(common + 0x08, nego_lo);
    wr32(common + 0x0c, 1);
    wr8(common + 0x14, 3 | 8);
    if rd8(common + 0x14) & 8 == 0 {
        return Err(EIO);
    }

    wr16(common + 0x16, 0); // queue 0: control queue
    let max = rd16(common + 0x18);
    if max < 2 {
        return Err(EIO);
    }
    let qsize = max.min(MAX_Q as u16);
    let allocs = [
        pmm::alloc_zeroed_page(),
        pmm::alloc_zeroed_page(),
        pmm::alloc_zeroed_page(),
        pmm::alloc_zeroed_page(),
    ];
    let mut pages = [0u64; 4];
    for (i, a) in allocs.iter().enumerate() {
        match a {
            Some(p) => pages[i] = *p,
            None => {
                for p in pages.iter().take(i) {
                    pmm::free_page(*p);
                }
                return Err(ENOMEM);
            }
        }
    }
    // One contiguous run holds the largest Mesa virgl submit (64 KiB of
    // commands plus the 4 KiB temporary-buffer area) and the control header.
    let Some(cmd_pa) = pmm::alloc_contig(VIRTGPU_CMD_PAGES) else {
        for p in pages {
            pmm::free_page(p);
        }
        return Err(ENOMEM);
    };
    ptr::write_bytes(cmd_pa as *mut u8, 0, VIRTGPU_CMD_PAGES * 4096);
    let desc_pa = pages[0];
    let avail_pa = pages[1];
    let used_pa = pages[2];
    let resp_pa = pages[3];

    let desc = desc_pa as *mut Desc;
    ptr::write(
        desc.add(0),
        Desc {
            addr: cmd_pa,
            len: MAX_VIRTGPU_CMD_BYTES as u32,
            flags: VIRTQ_DESC_F_NEXT,
            next: 1,
        },
    );
    ptr::write(
        desc.add(1),
        Desc {
            addr: resp_pa,
            len: 4096,
            flags: VIRTQ_DESC_F_WRITE,
            next: 0,
        },
    );
    let avail = avail_pa as *mut Avail;
    (*avail).flags = 0;
    (*avail).idx = 0;
    let used = used_pa as *mut Used;
    (*used).flags = 0;
    (*used).idx = 0;

    wr16(common + 0x1a, 0xffff); // no MSI-X vector
    wr64(common + 0x20, desc_pa);
    wr64(common + 0x28, avail_pa);
    wr64(common + 0x30, used_pa);
    wr16(common + 0x1c, 1); // queue_enable

    let noff = rd16(common + 0x1e) as u64;
    if noff
        .checked_mul(4)
        .and_then(|o| o.checked_add(2))
        .map_or(true, |end| end > nc.length as u64)
    {
        for p in pages {
            pmm::free_page(p);
        }
        pmm::free_pages(cmd_pa, VIRTGPU_CMD_PAGES);
        return Err(EINVAL);
    }
    wr8(common + 0x14, 3 | 8 | 4); // DRIVER_OK
    fence(Ordering::SeqCst);
    wr16(notify + noff * 4, 0);

    let g = &mut *ptr::addr_of_mut!(GPU);
    *g = GpuState::empty();
    g.bus = dev.bus;
    g.dev = dev.dev;
    g.func = dev.func;
    g.common = common;
    g.notify = notify;
    g.notify_off = noff as u16;
    g.qsize = qsize;
    g.desc_pa = desc_pa;
    g.avail_pa = avail_pa;
    g.used_pa = used_pa;
    g.cmd_pa = cmd_pa;
    g.resp_pa = resp_pa;
    g.cmd_bytes = MAX_VIRTGPU_CMD_BYTES;
    g.device_features = device_features;
    g.negotiated_features = ((1u64) << 32) | nego_lo as u64;
    g.has_virgl = has_virgl;
    g.virgl_negotiated = has_virgl;
    g.gpu3d_flags = FERRUM_GPU_CAP_KMS | FERRUM_GPU_CAP_GEM;
    if has_virgl {
        g.gpu3d_flags |= FERRUM_GPU_CAP_VIRGL_FEATURE | FERRUM_GPU_CAP_VIRGL_NEGOTIATED;
        g.gpu3d_stage = FERRUM_GPU_STAGE_FEATURE;
    }
    if flo & VIRTIO_GPU_F_EDID != 0 {
        g.gpu3d_flags |= FERRUM_GPU_CAP_EDID;
    }
    if flo & VIRTIO_GPU_F_RESOURCE_UUID != 0 {
        g.gpu3d_flags |= FERRUM_GPU_CAP_RESOURCE_UUID;
    }
    if flo & VIRTIO_GPU_F_RESOURCE_BLOB != 0 {
        g.gpu3d_flags |= FERRUM_GPU_CAP_RESOURCE_BLOB;
    }
    if flo & VIRTIO_GPU_F_CONTEXT_INIT != 0 {
        g.gpu3d_flags |= FERRUM_GPU_CAP_CONTEXT_INIT;
    }
    g.present = true;

    let (w, h, enabled) = match get_display_info() {
        Ok(v) => v,
        Err(_) => {
            g.broken = false;
            (1024, 768, false)
        }
    };
    g.display_w = w;
    g.display_h = h;
    g.display_enabled = enabled;

    if has_virgl {
        probe_capsets();
        let g = &*ptr::addr_of!(GPU);
        for i in 0..g.cap_count as usize {
            let c = g.capsets[i];
            crate::kprintln!(
                "  virtio-gpu: capset[{}] {} ({}) v{} {} bytes fnv={:#010x}",
                i,
                capset_name(c.id),
                c.id,
                c.version,
                c.size,
                c.hash
            );
        }
        if g.cap_count == 0 {
            let gm = &mut *ptr::addr_of_mut!(GPU);
            gm.gpu3d_error = EOPNOTSUPP;
            gm.gpu3d_stage = FERRUM_GPU_STAGE_FAILED;
        }
    }
    Ok(())
}

/// Probe every PCI bus for QEMU's virtio-gpu device.  A missing device is not
/// an error; `/dev/dri/card0` is simply not created and the VBE console path
/// is untouched.
pub fn init() {
    let mut out = [PciDevice::empty(); pci::MAX_DEVICES];
    let n = pci::list(&mut out);
    for dev in out[..n].iter() {
        if dev.vendor != VIRTIO_VENDOR {
            continue;
        }
        if dev.device != VIRTIO_GPU_MODERN && dev.device != VIRTIO_GPU_LEGACY {
            continue;
        }
        // Display controller (PCI class 0x03), not an audio/input virtio
        // function that happens to share the vendor ID.
        if dev.class != 0x03 {
            continue;
        }
        let outcome = {
            let _g = DRM_LOCK.lock();
            unsafe { setup(dev) }
        };
        match outcome {
            Ok(()) => {
                let g = unsafe { &*ptr::addr_of!(GPU) };
                PRESENT.store(true, Ordering::Release);
                crate::kprintln!(
                    "  virtio-gpu: KMS card0 {}x{} scanout={} ({}:{}:{}) features={:#018x} virgl={} capset={}",
                    g.display_w,
                    g.display_h,
                    if g.display_enabled { "on" } else { "default" },
                    dev.bus,
                    dev.dev,
                    dev.func,
                    g.device_features,
                    if g.virgl_negotiated { "on" } else { "off" },
                    g.cap_count
                );
                crate::kprintln!(
                    "  virtio-gpu: renderD128 GEM/PRIME/syncobj ({}x{})",
                    g.display_w,
                    g.display_h
                );
                // Console -> DRM handoff.  When firmware gave us no linear
                // framebuffer (no VGA device, or a GOP-less UEFI boot), the
                // kernel text console renders straight into a DRM dumb
                // buffer and scans it out.  The boot log is replayed so the
                // screen the user is looking at is not blank.
                let (_, _, _, _, _, _, _, _, fb_present) = crate::console::fb_geometry();
                if fb_present == 0 {
                    if let Some((pa, w, h, pitch)) = text_console_attach() {
                        crate::console::adopt_drm_text(pa, w, h, pitch);
                        crate::kprintln!(
                            "  console: text on virtio-gpu scanout {}x{} (no linear framebuffer)",
                            w,
                            h
                        );
                    } else {
                        crate::kprintln!(
                            "  console: no linear framebuffer and no DRM text buffer; text stays on COM1"
                        );
                    }
                }
                return;
            }
            Err(e) => {
                crate::kprintln!(
                    "  virtio-gpu: device {:04x} at {}:{}:{} unusable (errno {})",
                    dev.device,
                    dev.bus,
                    dev.dev,
                    dev.func,
                    -e
                );
            }
        }
    }
}

// ---- Kernel text console on the DRM scanout -------------------------------
//
// The kernel console normally draws into the firmware's linear framebuffer.
// With `-vga none -device virtio-gpu-pci` there is no such surface, so the
// console would be invisible until `gui` started a compositor.  Instead the
// console adopts a DRM 2D resource as its drawing surface: glyph stores land
// in the attached backing pages, and each dirty run of pixel rows is pushed
// with TRANSFER_TO_HOST_2D + RESOURCE_FLUSH.  The compositor's first
// SETCRTC/PAGE_FLIP replaces the scanout, which is the handoff; the kernel
// keeps the buffer and can re-take the scanout when the desktop exits.

/// Resource id reserved for the kernel text console.  Client dumb buffers use
/// `0x100 + slot` and GEM uses `0x4000 + n`, so this cannot collide.
const TEXT_CONSOLE_RESOURCE: u32 = 0x00c0_ffee;

struct TextConsole {
    attached: bool,
    /// True while this resource is the active scanout.  A userland modeset
    /// clears it; `text_console_resume` sets it again.
    on_screen: bool,
    pa: u64,
    width: u32,
    height: u32,
    pitch: u32,
    pages: usize,
}

impl TextConsole {
    const fn empty() -> Self {
        TextConsole {
            attached: false,
            on_screen: false,
            pa: 0,
            width: 0,
            height: 0,
            pitch: 0,
            pages: 0,
        }
    }
}

static mut TEXT_CONSOLE: TextConsole = TextConsole::empty();

unsafe fn text_console_release(resource_live: bool, pa: u64, pages: usize) {
    if resource_live {
        let _ = resource_unref(TEXT_CONSOLE_RESOURCE);
    }
    if pa != 0 && pages != 0 {
        pmm::free_pages(pa, pages);
    }
}

/// Allocate the console's 2D resource and scan it out.  Returns the backing
/// physical address and geometry, or `None` when the device has no usable
/// mode or the allocation failed.
///
/// The surface is the full display mode when a contiguous allocation
/// succeeds.  Backing must be one physically contiguous run because
/// `RESOURCE_ATTACH_BACKING` is issued with a single entry, so a fragmented
/// PMM falls back to 1024x768 and then 800x600 rather than failing outright;
/// a smaller scanout still shows every glyph, just not edge to edge.
pub fn text_console_attach() -> Option<(u64, u32, u32, u32)> {
    if !present() {
        return None;
    }
    let (dw, dh) = {
        let g = unsafe { &*ptr::addr_of!(GPU) };
        (g.display_w, g.display_h)
    };
    // Candidate surfaces: the real mode first, then two classic text sizes.
    let mut candidates = [(0u32, 0u32); 3];
    let mut n = 0usize;
    candidates[n] = (dw, dh);
    n += 1;
    for (w, h) in [(1024u32, 768u32), (800u32, 600u32)] {
        if text_console_mode_fits_grid(w, h) {
            candidates[n] = (w, h);
            n += 1;
        }
    }
    for &(w, h) in candidates[..n].iter() {
        if let Some(v) = text_console_attach_mode(w, h) {
            return Some(v);
        }
    }
    None
}

/// A DRM text surface must fit the console's dirty-row shadow grid (256x96
/// cells, i.e. 2048x1536 pixels).  Larger modes are not supported: the
/// console would have no cell shadow and would never flush a transfer.
fn text_console_mode_fits_grid(w: u32, h: u32) -> bool {
    let cols = (w as usize) / crate::font::FONT_WIDTH;
    let rows = (h as usize) / crate::font::FONT_HEIGHT;
    cols > 0 && rows > 0 && cols <= 256 && rows <= 96
}

fn text_console_attach_mode(w: u32, h: u32) -> Option<(u64, u32, u32, u32)> {
    if w < 16 || h < 16 || w > MAX_DUMB_DIM || h > MAX_DUMB_DIM {
        return None;
    }
    if !text_console_mode_fits_grid(w, h) {
        return None;
    }
    let _g = DRM_LOCK.lock();
    unsafe {
        let tc = &mut *ptr::addr_of_mut!(TEXT_CONSOLE);
        if tc.attached {
            return None;
        }
        let pitch = w.checked_mul(4)?;
        let size = (pitch as u64).checked_mul(h as u64)?;
        if size == 0 || size > MAX_DUMB_BYTES {
            return None;
        }
        let pages = size.div_ceil(4096) as usize;
        // ATTACH_BACKING takes one entry and the device DMAs it, so the
        // backing must be one physically contiguous run.
        let pa = pmm::alloc_contig(pages)?;
        ptr::write_bytes(pa as *mut u8, 0, pages * 4096);
        if resource_create_2d(TEXT_CONSOLE_RESOURCE, w, h).is_err() {
            pmm::free_pages(pa, pages);
            return None;
        }
        if resource_attach(TEXT_CONSOLE_RESOURCE, pa, size).is_err() {
            text_console_release(true, pa, pages);
            return None;
        }
        if set_scanout(TEXT_CONSOLE_RESOURCE, w, h).is_err() {
            text_console_release(true, pa, pages);
            return None;
        }
        let g = &mut *ptr::addr_of_mut!(GPU);
        g.active_fb = 0;
        g.active_res = TEXT_CONSOLE_RESOURCE;
        *tc = TextConsole {
            attached: true,
            on_screen: true,
            pa,
            width: w,
            height: h,
            pitch,
            pages,
        };
        Some((pa, w, h, pitch))
    }
}

/// Push pixel rows `[y, y + rows)` of the console surface to the device.
/// Returns false when the update was skipped (DRM lock busy or device error);
/// the console keeps the range pending and retries on the next print.
pub fn text_console_flush(y: u32, rows: u32) -> bool {
    let Some(_g) = DRM_LOCK.try_lock() else {
        return false;
    };
    unsafe {
        let tc = &*ptr::addr_of!(TEXT_CONSOLE);
        if !tc.attached || !tc.on_screen {
            return true;
        }
        if y >= tc.height || rows == 0 {
            return true;
        }
        let h = rows.min(tc.height - y);
        let r = Rect {
            x: 0,
            y,
            width: tc.width,
            height: h,
        };
        let mut cmd = TransferToHost2D {
            hdr: CtrlHdr::default(),
            r,
            offset: y as u64 * tc.pitch as u64,
            resource_id: TEXT_CONSOLE_RESOURCE,
            padding: 0,
        };
        cmd.hdr.type_ = VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D;
        if send(&cmd, VIRTIO_GPU_RESP_OK_NODATA).is_err() {
            return false;
        }
        let mut fl = ResourceFlush {
            hdr: CtrlHdr::default(),
            r,
            resource_id: TEXT_CONSOLE_RESOURCE,
            padding: 0,
        };
        fl.hdr.type_ = VIRTIO_GPU_CMD_RESOURCE_FLUSH;
        send(&fl, VIRTIO_GPU_RESP_OK_NODATA).is_ok()
    }
}

/// Give the scanout back to the kernel text console.  Called when the desktop
/// exits so the shell prompt returns to the same physical display.
pub fn text_console_resume() -> bool {
    if !present() {
        return false;
    }
    let _g = DRM_LOCK.lock();
    unsafe {
        let tc = &mut *ptr::addr_of_mut!(TEXT_CONSOLE);
        if !tc.attached {
            return false;
        }
        if set_scanout(TEXT_CONSOLE_RESOURCE, tc.width, tc.height).is_err() {
            return false;
        }
        let g = &mut *ptr::addr_of_mut!(GPU);
        g.active_fb = 0;
        g.active_res = TEXT_CONSOLE_RESOURCE;
        tc.on_screen = true;
        true
    }
}

/// True when the kernel text console owns a DRM scanout surface.
pub fn text_console_is_on_screen() -> bool {
    unsafe {
        let tc = &*ptr::addr_of!(TEXT_CONSOLE);
        tc.attached && tc.on_screen
    }
}

/// Called from the KMS commit paths: a userland buffer became the scanout, so
/// the console is no longer visible and must not transfer frames.
unsafe fn text_console_scanout_taken() {
    let tc = &mut *ptr::addr_of_mut!(TEXT_CONSOLE);
    if tc.attached {
        tc.on_screen = false;
    }
}

// ---- KMS object model -----------------------------------------------------

fn display_mode(g: &GpuState) -> DrmModeModeinfo {
    let w = g.display_w.max(1);
    let h = g.display_h.max(1);
    let mut m = DrmModeModeinfo::empty();
    m.clock = (w as u32 + 160)
        .saturating_mul(h as u32 + 45)
        .saturating_mul(60)
        / 1000;
    m.hdisplay = w as u16;
    m.hsync_start = (w + 16) as u16;
    m.hsync_end = (w + 64) as u16;
    m.htotal = (w + 160) as u16;
    m.vdisplay = h as u16;
    m.vsync_start = (h + 10) as u16;
    m.vsync_end = (h + 12) as u16;
    m.vtotal = (h + 45) as u16;
    m.vrefresh = 60;
    m.flags = 0;
    m.type_ = DRM_MODE_TYPE_PREFERRED;
    write_mode_name(&mut m, w, h);
    m
}

fn write_u32_digits(out: &mut [u8], mut n: usize, mut v: u32) -> usize {
    let mut tmp = [0u8; 10];
    let mut k = 0usize;
    if v == 0 {
        tmp[0] = b'0';
        k = 1;
    }
    while v != 0 {
        tmp[k] = b'0' + (v % 10) as u8;
        v /= 10;
        k += 1;
    }
    while k > 0 && n < out.len() {
        k -= 1;
        out[n] = tmp[k];
        n += 1;
    }
    n
}

fn write_mode_name(m: &mut DrmModeModeinfo, w: u32, h: u32) {
    let mut tmp = [0u8; 20];
    let mut n = write_u32_digits(&mut tmp, 0, w);
    if n < tmp.len() {
        tmp[n] = b'x';
        n += 1;
    }
    n = write_u32_digits(&mut tmp, n, h);
    let copy = n.min(31);
    m.name[..copy].copy_from_slice(&tmp[..copy]);
    m.name[copy] = 0;
}

/// Public wrappers so the native GPU card shares the checked user-copy
/// helpers instead of reimplementing them.
pub unsafe fn read_struct_user<T: Copy>(pml4: u64, ptr: u64) -> Result<T, i32> {
    read_struct(pml4, ptr)
}

pub unsafe fn write_struct_user<T: Copy>(pml4: u64, ptr: u64, value: &T) -> Result<(), i32> {
    write_struct(pml4, ptr, value)
}

unsafe fn read_struct<T: Copy>(pml4: u64, ptr: u64) -> Result<T, i32> {
    if ptr == 0 {
        return Err(EFAULT);
    }
    let mut value: T = core::mem::zeroed();
    let bytes = core::slice::from_raw_parts_mut(
        &mut value as *mut T as *mut u8,
        core::mem::size_of::<T>(),
    );
    crate::linux::copy_from_user(pml4, ptr, bytes)?;
    Ok(value)
}

unsafe fn write_struct<T: Copy>(pml4: u64, ptr: u64, value: &T) -> Result<(), i32> {
    if ptr == 0 {
        return Err(EFAULT);
    }
    let bytes = core::slice::from_raw_parts(
        value as *const T as *const u8,
        core::mem::size_of::<T>(),
    );
    crate::linux::write_user(pml4, ptr, bytes)
}

unsafe fn write_u32(pml4: u64, ptr: u64, value: u32) -> Result<(), i32> {
    crate::linux::write_user(pml4, ptr, &value.to_le_bytes())
}

unsafe fn write_u64(pml4: u64, ptr: u64, value: u64) -> Result<(), i32> {
    crate::linux::write_user(pml4, ptr, &value.to_le_bytes())
}

fn owner() -> u32 {
    crate::sched::current_tgid()
}

unsafe fn find_buffer(handle: u32) -> Option<usize> {
    let bufs = &*ptr::addr_of!(BUFFERS);
    for (i, b) in bufs.iter().enumerate() {
        if b.used && b.handle == handle && b.owner == owner() {
            return Some(i);
        }
    }
    None
}

unsafe fn find_fb(id: u32) -> Option<usize> {
    let fbs = &*ptr::addr_of!(FBS);
    fbs.iter()
        .position(|f| f.used && f.id == id && f.owner == owner())
}

unsafe fn live_fbs() -> usize {
    let fbs = &*ptr::addr_of!(FBS);
    fbs.iter().filter(|f| f.used && f.owner == owner()).count()
}

/// A framebuffer id whose backing object is still alive.  Used to refuse
/// destroying a dumb buffer that a registered framebuffer still scans out.
unsafe fn fb_holds(kind: u8, slot: u8) -> bool {
    let fbs = &*ptr::addr_of!(FBS);
    fbs.iter()
        .any(|f| f.used && f.owner == owner() && f.kind == kind && f.slot == slot)
}

/// Resolve `SETCRTC`/`PAGE_FLIP`/`DIRTYFB` ids.  `ADDFB(2)` ids are the
/// standard path; the pre-existing dumb-handle-as-fb form is kept for the
/// in-tree compositor and for clients that predate framebuffer objects.
/// A raw GEM handle is not a framebuffer id: a virgl resource must be
/// registered through ADDFB2 so the framebuffer owns a reference while it is
/// on screen.
enum FbTarget {
    Dumb(usize),
    Gem(usize),
}

unsafe fn resolve_fb(id: u32) -> Option<(FbTarget, u32)> {
    if let Some(index) = find_fb(id) {
        let fb = (*ptr::addr_of!(FBS))[index];
        let target = match fb.kind {
            FB_KIND_GEM => FbTarget::Gem(fb.slot as usize),
            _ => FbTarget::Dumb(fb.slot as usize),
        };
        return Some((target, id));
    }
    if let Some(index) = find_buffer(id) {
        return Some((FbTarget::Dumb(index), id));
    }
    None
}

/// Present a virgl 3D resource without copying it to guest memory.  QEMU's
/// virgl `SET_SCANOUT` imports the host GL texture and `RESOURCE_FLUSH` asks
/// egl-headless to read it back for the 2D console/QMP surface.  This is the
/// zero-copy path a GBM/EGL front buffer uses.
unsafe fn commit_gem(index: usize, fb_id: u32) -> Result<(), i32> {
    let gem = {
        let gems = &*ptr::addr_of!(GEMS);
        gems.get(index).copied().filter(|g| g.used && g.refs != 0)
    };
    let Some(gem) = gem else {
        return Err(ENOENT);
    };
    let g = &mut *ptr::addr_of_mut!(GPU);
    if gem.width != g.display_w || gem.height != g.display_h {
        return Err(EINVAL);
    }
    if gem.target != PIPE_TEXTURE_2D {
        return Err(EINVAL);
    }
    let resource_id = gem_ensure_3d(index, 0)?;
    if g.active_res != resource_id {
        set_scanout(resource_id, gem.width, gem.height)?;
        g.active_res = resource_id;
        g.active_fb = fb_id;
        text_console_scanout_taken();
    } else {
        g.active_fb = fb_id;
    }
    resource_flush_id(resource_id, gem.width, gem.height)
}

unsafe fn commit_target(target: FbTarget, fb_id: u32) -> Result<(), i32> {
    match target {
        FbTarget::Dumb(index) => commit_buffer(index, fb_id),
        FbTarget::Gem(index) => commit_gem(index, fb_id),
    }
}

unsafe fn commit_buffer(index: usize, fb_id: u32) -> Result<(), i32> {
    let g = &mut *ptr::addr_of_mut!(GPU);
    let buf = (*ptr::addr_of!(BUFFERS))[index];
    if !buf.used {
        return Err(ENOENT);
    }
    if buf.width != g.display_w || buf.height != g.display_h {
        return Err(EINVAL);
    }
    transfer_to_host(&buf)?;
    resource_flush(&buf)?;
    if g.active_res != buf.resource_id {
        set_scanout(buf.resource_id, buf.width, buf.height)?;
        g.active_res = buf.resource_id;
        g.active_fb = fb_id;
        // The scanout now shows a userland buffer: the kernel text console
        // must stop transferring frames until it is resumed.
        text_console_scanout_taken();
    } else {
        g.active_fb = fb_id;
    }
    // The transfer/flush returned, so the pixels this flip names are
    // complete.  Record the completion sequence and, when a client asked
    // for an event, queue one `drm_event_vblank`.  See `queue_flip_event`.
    if g.flip_pending > 0 {
        g.flip_pending -= 1;
    }
    g.flip_seq = g.flip_seq.wrapping_add(1);
    let usec = (crate::pit::uptime_ms() % 1000) as u32 * 1000;
    if g.flip_want_event {
        g.flip_want_event = false;
        queue_flip_event(g.flip_seq, usec);
    }
    Ok(())
}

unsafe fn unmap_records_for_slot(index: usize, pml4: u64) -> Result<bool, i32> {
    let maps = &mut *ptr::addr_of_mut!(MAPPINGS);
    let mut other = false;
    for m in maps.iter_mut() {
        if m.used && m.kind == MAP_KIND_DUMB && m.slot as usize == index {
            if m.pml4 != pml4 {
                other = true;
                continue;
            }
            let mut off = 0u64;
            while off < m.len {
                if let Some(pa) = vmm::unmap_page(pml4, m.va + off) {
                    pmm::free_page(pa);
                    vmm::flush_page(m.va + off);
                }
                off += 4096;
            }
            m.used = false;
        }
    }
    Ok(other)
}

// ---- Software GBM-like buffer allocator ----------------------------------

fn gem_align_up(v: u32, align: u32) -> Option<u32> {
    v.checked_add(align - 1).map(|x| x & !(align - 1))
}

unsafe fn find_gem(handle: u32) -> Option<usize> {
    let gems = &*ptr::addr_of!(GEMS);
    for (i, gem) in gems.iter().enumerate() {
        if gem.used && gem.handle_live && gem.handle == handle && gem.owner == owner() {
            return Some(i);
        }
    }
    None
}

unsafe fn live_gems() -> usize {
    let gems = &*ptr::addr_of!(GEMS);
    gems.iter()
        .filter(|g| g.used && g.handle_live && g.owner == owner())
        .count()
}

unsafe fn gem_add_ref(index: usize) -> bool {
    let gems = &mut *ptr::addr_of_mut!(GEMS);
    let Some(gem) = gems.get_mut(index) else {
        return false;
    };
    if !gem.used || gem.refs == 0 {
        return false;
    }
    gem.refs += 1;
    true
}

/// Drop one reference on one GEM object.  When the object's last handle,
/// mapping or dmabuf-fd reference goes away the object slot is released; the
/// shared physical allocation is freed only when no other PRIME alias object
/// still references it.
unsafe fn gem_release_ref(index: usize) -> bool {
    let gems = &mut *ptr::addr_of_mut!(GEMS);
    let Some(gem) = gems.get_mut(index) else {
        return false;
    };
    if !gem.used || gem.refs == 0 {
        return false;
    }
    gem.refs -= 1;
    if gem.refs != 0 {
        return false;
    }
    // Last reference to this handle.  The physical allocation may still be
    // aliased by another PRIME import; only the last object releases the host
    // resource and the pages.  Detaching from every context that attached the
    // shared resource is what makes close-on-exit safe now that Xwayland and
    // Mutter own separate contexts.
    let alloc = gem.alloc;
    *gem = Gem::empty();
    let allocs = &mut *ptr::addr_of_mut!(GEM_ALLOCS);
    if let Some(a) = allocs.get_mut(alloc as usize) {
        if a.used {
            a.refs = a.refs.saturating_sub(1);
            if a.refs == 0 {
                let pa = a.pa;
                let pages = a.pages;
                let size = a.size;
                let res_created = a.res_created;
                let res_id = a.res_id;
                let ctx_mask = a.ctx_mask;
                let private_ctx = a.private_ctx;
                let gpu = &*ptr::addr_of!(GPU);
                let gpu_live = gpu.present && !gpu.broken;
                if res_created && gpu_live {
                    let clients = &*ptr::addr_of!(CLIENTS);
                    for (ci, client) in clients.iter().enumerate() {
                        if ctx_mask & (1u64 << ci) != 0 && client.used && client.ctx_live {
                            let _ = ctx_resource(
                                client.ctx_id,
                                VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE,
                                res_id,
                            );
                        }
                    }
                    if private_ctx && gpu.ctx_live {
                        let _ = ctx_resource(
                            PRIVATE_CTX_ID,
                            VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE,
                            res_id,
                        );
                    }
                    let _ = resource_unref(res_id);
                }
                *a = GemAlloc::empty();
                pmm::free_pages(pa, pages);
                let gpu = &mut *ptr::addr_of_mut!(GPU);
                gpu.gem_total_bytes = gpu.gem_total_bytes.saturating_sub(size);
            }
        }
    }
    true
}

/// Create a new per-process handle for an existing GEM object.  Used by
/// `PRIME_FD_TO_HANDLE`: the physical allocation and its geometry are shared,
/// while handle lifetime, owner and refcount are per object.
unsafe fn gem_import_locked(src_index: usize) -> Result<usize, i32> {
    let gems = &*ptr::addr_of!(GEMS);
    let Some(src) = gems.get(src_index).copied().filter(|g| g.used && g.refs != 0) else {
        return Err(ENOENT);
    };
    let Some(index) = gems.iter().position(|g| !g.used) else {
        return Err(ENOMEM);
    };
    let alloc = src.alloc;
    let allocs = &*ptr::addr_of!(GEM_ALLOCS);
    let Some(a) = allocs.get(alloc as usize).copied().filter(|a| a.used) else {
        return Err(ENOENT);
    };
    let gpu = &mut *ptr::addr_of_mut!(GPU);
    if gpu.next_gem_handle < GEM_HANDLE_BASE {
        gpu.next_gem_handle = GEM_HANDLE_BASE;
    }
    let handle = gpu.next_gem_handle;
    gpu.next_gem_handle = gpu.next_gem_handle.wrapping_add(1);
    let allocs = &mut *ptr::addr_of_mut!(GEM_ALLOCS);
    allocs[alloc as usize].refs = allocs[alloc as usize].refs.saturating_add(1);
    let gems = &mut *ptr::addr_of_mut!(GEMS);
    gems[index] = Gem {
        used: true,
        handle,
        handle_live: true,
        owner: owner(),
        width: src.width,
        height: src.height,
        format: src.format,
        flags: src.flags,
        stride: src.stride,
        size: src.size,
        modifier: src.modifier,
        pa: a.pa,
        pages: a.pages,
        refs: 1,
        alloc,
        target: src.target,
        virgl_format: src.virgl_format,
        bind: src.bind,
        depth: src.depth,
        array_size: src.array_size,
        last_level: src.last_level,
        nr_samples: src.nr_samples,
        vflags: src.vflags,
    };
    Ok(index)
}

unsafe fn gem_create_locked(
    width: u32,
    height: u32,
    format: u32,
    flags: u32,
    modifier: u64,
) -> Result<usize, i32> {
    if width == 0
        || height == 0
        || width > MAX_DUMB_DIM
        || height > MAX_DUMB_DIM
        || (format != DRM_FORMAT_XRGB8888 && format != DRM_FORMAT_ARGB8888)
        || flags & !FERRUM_GEM_FLAGS_ALL != 0
        || modifier != DRM_FORMAT_MOD_LINEAR
    {
        return Err(EINVAL);
    }
    let row = width.checked_mul(4).ok_or(EINVAL)?;
    let stride = gem_align_up(row, GEM_STRIDE_ALIGN).ok_or(EINVAL)?;
    let size = (stride as u64)
        .checked_mul(height as u64)
        .filter(|s| *s != 0 && *s <= MAX_GEM_BYTES)
        .ok_or(ENOMEM)?;
    let pages = size.div_ceil(4096) as usize;
    let gems = &*ptr::addr_of!(GEMS);
    let Some(index) = gems.iter().position(|g| !g.used) else {
        return Err(ENOMEM);
    };
    let allocs = &*ptr::addr_of!(GEM_ALLOCS);
    let Some(alloc) = allocs.iter().position(|a| !a.used) else {
        return Err(ENOMEM);
    };
    let gpu = &mut *ptr::addr_of_mut!(GPU);
    if gpu.gem_total_bytes.saturating_add(size) > MAX_GEM_TOTAL_BYTES {
        return Err(ENOMEM);
    }
    let Some(pa) = pmm::alloc_contig(pages) else {
        return Err(ENOMEM);
    };
    ptr::write_bytes(pa as *mut u8, 0, pages * 4096);
    if gpu.next_gem_handle < GEM_HANDLE_BASE {
        gpu.next_gem_handle = GEM_HANDLE_BASE;
    }
    let handle = gpu.next_gem_handle;
    gpu.next_gem_handle = gpu.next_gem_handle.wrapping_add(1);
    gpu.gem_total_bytes += size;
    let allocs = &mut *ptr::addr_of_mut!(GEM_ALLOCS);
    allocs[alloc] = GemAlloc {
        used: true,
        pa,
        pages,
        size,
        refs: 1,
        res_id: 0,
        res_created: false,
        ctx_mask: 0,
        private_ctx: false,
    };
    let gems = &mut *ptr::addr_of_mut!(GEMS);
    gems[index] = Gem {
        used: true,
        handle,
        handle_live: true,
        owner: owner(),
        width,
        height,
        format,
        flags,
        stride,
        size,
        modifier,
        pa,
        pages,
        refs: 1,
        alloc: alloc as u16,
        target: PIPE_TEXTURE_2D,
        virgl_format: match format {
            DRM_FORMAT_XRGB8888 => VIRGL_FORMAT_B8G8R8X8_UNORM,
            _ => VIRGL_FORMAT_B8G8R8A8_UNORM,
        },
        bind: VIRGL_BIND_RENDER_TARGET | VIRGL_BIND_SAMPLER_VIEW,
        depth: 1,
        array_size: 1,
        last_level: 0,
        nr_samples: 0,
        vflags: 0,
    };
    Ok(index)
}

/// Allocate a generic virgl resource backing of `size` bytes (page
/// rounded internally) with host pipe geometry.  This is the allocation
/// Linux's virtio-gpu `VIRTGPU_RESOURCE_CREATE` performs: it accepts a byte
/// size from Mesa, not a fourcc/width/height tuple, and supports buffer,
/// texture and render-target resources with arbitrary pipe formats.
unsafe fn gem_create_virgl(
    size: u64,
    width: u32,
    height: u32,
    stride: u32,
    target: u32,
    virgl_format: u32,
    bind: u32,
    depth: u32,
    array_size: u32,
    last_level: u32,
    nr_samples: u32,
    vflags: u32,
) -> Result<usize, i32> {
    let size = if size == 0 { 4096 } else { size };
    if size > MAX_GEM_BYTES {
        return Err(ENOMEM);
    }
    let pages = size.div_ceil(4096) as usize;
    let rounded = (pages as u64) * 4096;
    let gems = &*ptr::addr_of!(GEMS);
    let Some(index) = gems.iter().position(|g| !g.used) else {
        return Err(ENOMEM);
    };
    let allocs = &*ptr::addr_of!(GEM_ALLOCS);
    let Some(alloc) = allocs.iter().position(|a| !a.used) else {
        return Err(ENOMEM);
    };
    let gpu = &mut *ptr::addr_of_mut!(GPU);
    if gpu.gem_total_bytes.saturating_add(rounded) > MAX_GEM_TOTAL_BYTES {
        return Err(ENOMEM);
    }
    let Some(pa) = pmm::alloc_contig(pages) else {
        return Err(ENOMEM);
    };
    ptr::write_bytes(pa as *mut u8, 0, pages * 4096);
    if gpu.next_gem_handle < GEM_HANDLE_BASE {
        gpu.next_gem_handle = GEM_HANDLE_BASE;
    }
    let handle = gpu.next_gem_handle;
    gpu.next_gem_handle = gpu.next_gem_handle.wrapping_add(1);
    gpu.gem_total_bytes += rounded;
    let allocs = &mut *ptr::addr_of_mut!(GEM_ALLOCS);
    allocs[alloc] = GemAlloc {
        used: true,
        pa,
        pages,
        size: rounded,
        refs: 1,
        res_id: 0,
        res_created: false,
        ctx_mask: 0,
        private_ctx: false,
    };
    let gems = &mut *ptr::addr_of_mut!(GEMS);
    gems[index] = Gem {
        used: true,
        handle,
        handle_live: true,
        owner: owner(),
        width,
        height,
        format: 0,
        flags: 0,
        stride,
        size,
        modifier: DRM_FORMAT_MOD_LINEAR,
        pa,
        pages,
        refs: 1,
        alloc: alloc as u16,
        target,
        virgl_format,
        bind,
        depth,
        array_size,
        last_level,
        nr_samples,
        vflags,
    };
    Ok(index)
}


/// Install one GEM reference as a `FD_DMABUF` descriptor.  Consumes the
/// reference on both success and failure.  Must be called without `DRM_LOCK`:
/// the failure path drops the description, whose release callback takes the
/// lock.
unsafe fn install_dmabuf_fd(slot: usize, cloexec: bool) -> i64 {
    let table = crate::sched::task_fdtable(crate::sched::current());
    if table.is_null() {
        gem_release_ref(slot);
        return ENOMEM as i64;
    }
    let open = crate::sched::fdtable::open_new(
        crate::pipe::FD_DMABUF,
        slot as u16,
        0,
        DMABUF_ACC_RDWR,
    );
    if open.is_null() {
        gem_release_ref(slot);
        return ENOMEM as i64;
    }
    let flags = if cloexec {
        crate::sched::fdtable::FD_CLOEXEC
    } else {
        0
    };
    match crate::sched::fdtable::alloc(table, open, flags, crate::sched::fdtable::FD_MIN_ALLOC) {
        Ok(fd) => fd as i64,
        Err(_) => {
            // `open_put` runs the FD_DMABUF release hook.
            crate::sched::fdtable::open_put(open);
            ENOMEM as i64
        }
    }
}

/// Drop the GEM reference owned by a closing dma-buf descriptor.
pub unsafe fn dmabuf_release(id: u16) -> bool {
    if id & crate::drm_hw::DMABUF_NATIVE != 0 {
        return crate::drm_hw::dmabuf_release(id);
    }

    if !present() {
        return false;
    }
    let _g = DRM_LOCK.lock();
    gem_release_ref(id as usize)
}

unsafe fn dmabuf_object(id: u16) -> Option<Gem> {
    let gems = &*ptr::addr_of!(GEMS);
    gems
        .get(id as usize)
        .copied()
        .filter(|g| g.used && g.refs != 0)
}

pub unsafe fn dmabuf_size(id: u16) -> u64 {
    if id & crate::drm_hw::DMABUF_NATIVE != 0 {
        return crate::drm_hw::dmabuf_size(id);
    }

    let _g = DRM_LOCK.lock();
    dmabuf_object(id).map(|g| g.size).unwrap_or(0)
}

/// Pull the host rendering of a virgl-backed dma-buf into its guest pages.
/// The native compositor is a CPU blitter: it maps the imported pages once and
/// then composites many frames, so a transfer only at export time would show
/// the first frame forever.  `FERRUM_DMABUF_SYNC` on the fd is called before
/// every composite that reads such a buffer.
unsafe fn dmabuf_sync_obj(gem: &Gem) -> i64 {
    let Some(alloc) = alloc_of_gem(gem) else {
        return EINVAL as i64;
    };
    let Some(ctx_id) = attached_ctx_id(&alloc) else {
        return 0;
    };
    match transfer_from_host_3d(ctx_id, alloc.res_id, gem) {
        Ok(()) => 0,
        Err(e) => {
            crate::sprintln!(
                "drm: dmabuf sync fail alloc={} res={} ctx={} {}x{} err={}",
                gem.alloc,
                alloc.res_id,
                ctx_id,
                gem.width,
                gem.height,
                e
            );
            e as i64
        }
    }
}

pub unsafe fn dmabuf_sync(id: u16) -> i64 {
    if id & crate::drm_hw::DMABUF_NATIVE != 0 {
        // Native surfaces are coherent system memory; a sync is a no-op that
        // reports success only for a live object.
        return if crate::drm_hw::dmabuf_size(id) != 0 { 0 } else { -2 };
    }
    if !present() {
        return ENODEV as i64;
    }
    let _g = DRM_LOCK.lock();
    let Some(gem) = dmabuf_object(id) else {
        return EBADF as i64;
    };
    dmabuf_sync_obj(&gem)
}

/// `read(2)` on a PRIME/dma-buf descriptor.  Copies from the shared GEM
/// allocation at the description's offset; the bound keeps one syscall small.
pub unsafe fn dmabuf_read(
    id: u16,
    offset: &mut u64,
    pml4: u64,
    ptr: u64,
    len: usize,
) -> i64 {
    if len == 0 {
        return 0;
    }
    if id & crate::drm_hw::DMABUF_NATIVE != 0 {
        let mut buf = [0u8; MAX_DMABUF_IO_BYTES];
        let want = len.min(buf.len());
        let n = crate::drm_hw::dmabuf_read(id, *offset, &mut buf[..want]);
        if n < 0 {
            return n;
        }
        let n = n as usize;
        if crate::linux::write_user(pml4, ptr, &buf[..n]).is_err() {
            return EFAULT as i64;
        }
        *offset = offset.saturating_add(n as u64);
        return n as i64;
    }
    let _g = DRM_LOCK.lock();
    let Some(gem) = dmabuf_object(id) else {
        return EBADF as i64;
    };
    if *offset >= gem.size {
        return 0;
    }
    if dmabuf_sync_obj(&gem) < 0 {
        return EIO as i64;
    }
    let want = (gem.size - *offset)
        .min(len as u64)
        .min(MAX_DMABUF_IO_BYTES as u64) as usize;
    let src = core::slice::from_raw_parts(
        (vmm::phys_to_virt(gem.pa) + *offset) as *const u8,
        want,
    );
    if crate::linux::write_user(pml4, ptr, src).is_err() {
        return EFAULT as i64;
    }
    *offset = offset.saturating_add(want as u64);
    want as i64
}

/// `write(2)` on a PRIME/dma-buf descriptor.
pub unsafe fn dmabuf_write(
    id: u16,
    offset: &mut u64,
    pml4: u64,
    ptr: u64,
    len: usize,
) -> i64 {
    if len == 0 {
        return 0;
    }
    if id & crate::drm_hw::DMABUF_NATIVE != 0 {
        let mut buf = [0u8; MAX_DMABUF_IO_BYTES];
        let want = len.min(buf.len());
        if crate::linux::copy_from_user(pml4, ptr, &mut buf[..want]).is_err() {
            return EFAULT as i64;
        }
        let n = crate::drm_hw::dmabuf_write(id, *offset, &buf[..want]);
        if n < 0 {
            return n;
        }
        *offset = offset.saturating_add(n as u64);
        return n;
    }
    let _g = DRM_LOCK.lock();
    let Some(gem) = dmabuf_object(id) else {
        return EBADF as i64;
    };
    if *offset >= gem.size {
        return 0;
    }
    let want = (gem.size - *offset)
        .min(len as u64)
        .min(MAX_DMABUF_IO_BYTES as u64) as usize;
    let dst = core::slice::from_raw_parts_mut(
        (vmm::phys_to_virt(gem.pa) + *offset) as *mut u8,
        want,
    );
    if crate::linux::copy_from_user(pml4, ptr, dst).is_err() {
        return EFAULT as i64;
    }
    *offset = offset.saturating_add(want as u64);
    want as i64
}

/// Map a dma-buf descriptor's GEM pages into `pml4`.  This is the same
/// lifetime model as a token-based GEM mapping: the mapping record takes an
/// object reference, so closing the descriptor does not invalidate the map.
pub unsafe fn mmap_dmabuf(
    pml4: u64,
    id: u16,
    va: u64,
    len: u64,
    off: u64,
    writable: bool,
) -> i64 {
    if id & crate::drm_hw::DMABUF_NATIVE != 0 {
        return crate::drm_hw::mmap_dmabuf(pml4, id, va, len, off, writable);
    }
    if !present() {
        return ENODEV as i64;
    }
    if len == 0 || len & 0xfff != 0 || va & 0xfff != 0 || off & 0xfff != 0 {
        crate::sprintln!(
            "drm: dmabuf mmap align fail id={} va={:#x} len={:#x} off={:#x}",
            id, va, len, off
        );
        return EINVAL as i64;
    }
    let _g = DRM_LOCK.lock();
    let Some(gem) = dmabuf_object(id) else {
        crate::sprintln!("drm: dmabuf mmap no object id={}", id);
        return EBADF as i64;
    };
    if off >= gem.size {
        crate::sprintln!(
            "drm: dmabuf mmap off past end id={} off={:#x} size={:#x}",
            id, off, gem.size
        );
        return EINVAL as i64;
    }
    let map_bytes = (gem.pages as u64) * 4096;
    if off.checked_add(len).map_or(true, |e| e > map_bytes) {
        crate::sprintln!(
            "drm: dmabuf mmap range fail id={} len={:#x} off={:#x} size={:#x} pages={}",
            id, len, off, gem.size, gem.pages
        );
        return EINVAL as i64;
    }
    // A CPU importer must see the exporter's latest host rendering, not the
    // pages as they were when the dma-buf was created.
    if dmabuf_sync_obj(&gem) < 0 {
        return EIO as i64;
    }
    let maps = &mut *ptr::addr_of_mut!(MAPPINGS);
    let Some(mslot) = maps.iter().position(|m| !m.used) else {
        return ENOMEM as i64;
    };
    if !gem_add_ref(id as usize) {
        return EINVAL as i64;
    }
    let flags = vmm::PRESENT
        | vmm::USER
        | vmm::NX
        | vmm::SHARED
        | if writable { vmm::WRITE } else { 0 };
    let pages = (len / 4096) as usize;
    let mut mapped = 0usize;
    while mapped < pages {
        let dest = va + mapped as u64 * 4096;
        let pa = gem.pa + off + mapped as u64 * 4096;
        if !vmm::map_page(pml4, dest, pa, flags, || pmm::alloc_zeroed_page()) {
            let mut undo = 0usize;
            while undo < mapped {
                vmm::unmap_page(pml4, va + undo as u64 * 4096);
                undo += 1;
            }
            gem_release_ref(id as usize);
            return ENOMEM as i64;
        }
        mapped += 1;
    }
    maps[mslot] = Mapping {
        used: true,
        pml4,
        va,
        len,
        slot: id,
        kind: MAP_KIND_GEM,
    };
    va as i64
}

// ---- Binary sync objects --------------------------------------------------

unsafe fn find_syncobj(handle: u32) -> Option<usize> {
    let objs = &*ptr::addr_of!(SYNCOBJS);
    objs.iter()
        .position(|s| s.used && s.handle == handle && s.owner == owner())
}

unsafe fn syncobj_create(flags: u32) -> Result<u32, i32> {
    if flags & !SYNCOBJ_CREATE_SIGNALED != 0 {
        return Err(EINVAL);
    }
    let objs = &mut *ptr::addr_of_mut!(SYNCOBJS);
    let Some(index) = objs.iter().position(|s| !s.used) else {
        return Err(ENOMEM);
    };
    let gpu = &mut *ptr::addr_of_mut!(GPU);
    if gpu.next_syncobj_handle < SYNCOBJ_HANDLE_BASE {
        gpu.next_syncobj_handle = SYNCOBJ_HANDLE_BASE;
    }
    let handle = gpu.next_syncobj_handle;
    gpu.next_syncobj_handle = gpu.next_syncobj_handle.wrapping_add(1);
    objs[index] = SyncObj {
        used: true,
        handle,
        owner: owner(),
        signaled: flags & SYNCOBJ_CREATE_SIGNALED != 0,
    };
    Ok(handle)
}

unsafe fn syncobj_set(handle: u32, signaled: bool) -> Result<(), i32> {
    let Some(index) = find_syncobj(handle) else {
        return Err(ENOENT);
    };
    let objs = &mut *ptr::addr_of_mut!(SYNCOBJS);
    objs[index].signaled = signaled;
    Ok(())
}

// ---- Page-flip completion events -----------------------------------------
//
// Legacy `DRM_IOCTL_MODE_PAGE_FLIP` with `DRM_MODE_PAGE_FLIP_EVENT` (and
// `DRM_IOCTL_WAIT_VBLANK` with `_DRM_VBLANK_EVENT`) queue a
// `struct drm_event_vblank` on the open description.  A compositor's frame
// clock drains it with `read(2)`, which is what turns commit -> present into
// a real per-frame signal instead of a sleep.  The queue is a fixed 16-entry
// ring: memory is bounded, an unread client coalesces (drops the oldest),
// and events are only produced for the KMS scanout (the firmware
// framebuffer does not flip).
//
// The virtio-gpu model has no host vblank interrupt of its own, so a
// committed buffer is complete when its TRANSFER_TO_HOST_2D / RESOURCE_FLUSH
// pair has returned: the event is queued at that point, ordered after the
// pixels, with the monotonic time of the commit.  This is a real
// completion signal for the transfer, not a fabricated refresh-rate timer.
/// Queue one flip-complete event for the calling client.
fn queue_flip_event(sequence: u64, tv_usec: u32) {
    unsafe {
        let g = &mut *ptr::addr_of_mut!(GPU);
        if g.flip_ev_count as usize >= MAX_FLIP_EVENTS {
            // Coalesce: drop the oldest event so the newest frame is the one
            // a slow reader sees.  The ring never grows.
            g.flip_ev_head = (g.flip_ev_head + 1) % MAX_FLIP_EVENTS as u8;
            g.flip_ev_count -= 1;
        }
        // struct drm_event_vblank (32 bytes):
        //   type u32 @0, length u32 @4, user_data u64 @8, sequence u32 @16,
        //   tv_sec u32 @20, tv_usec u32 @24, crtc_id u32 @28.
        let tail = g.flip_ev_tail as usize;
        let ev = &mut g.flip_events[tail];
        ev[0..4].copy_from_slice(&DRM_EVENT_FLIP_COMPLETE.to_le_bytes());
        ev[4..8].copy_from_slice(&(DRM_EVENT_BYTES as u32).to_le_bytes());
        ev[8..16].copy_from_slice(&(sequence as u64).to_le_bytes()); // user_data
        ev[16..20].copy_from_slice(&(sequence as u32).to_le_bytes());
        let sec = (crate::pit::uptime_ms() / 1000) as u32;
        ev[20..24].copy_from_slice(&sec.to_le_bytes());
        ev[24..28].copy_from_slice(&tv_usec.to_le_bytes());
        ev[28..32].copy_from_slice(&CRTC_ID.to_le_bytes());
        g.flip_ev_tail = ((tail + 1) % MAX_FLIP_EVENTS) as u8;
        g.flip_ev_count += 1;
    }
}

/// How many whole flip events are pending.
pub fn flip_events_pending() -> usize {
    unsafe { (*ptr::addr_of!(GPU)).flip_ev_count as usize }
}

/// Pop up to `max` complete flip events into `out`, newest-preserving FIFO.
/// Returns the number of bytes copied (a multiple of `DRM_EVENT_BYTES`).
pub fn pop_flip_events(out: &mut [u8], max: usize) -> usize {
    let mut n = 0usize;
    unsafe {
        let g = &mut *ptr::addr_of_mut!(GPU);
        while n + DRM_EVENT_BYTES <= out.len() && (n / DRM_EVENT_BYTES) < max && g.flip_ev_count > 0 {
            let head = g.flip_ev_head as usize;
            out[n..n + DRM_EVENT_BYTES].copy_from_slice(&g.flip_events[head]);
            g.flip_ev_head = ((head + 1) % MAX_FLIP_EVENTS) as u8;
            g.flip_ev_count -= 1;
            n += DRM_EVENT_BYTES;
        }
    }
    n
}

fn syncobj_signal_handle(handle: u32) -> Result<(), i32> {
    unsafe { syncobj_set(handle, true) }
}

// ---- Minimal virgl 3D clear/readback --------------------------------------

fn virgl_cmd(cmd: u32, obj: u32, len: u32) -> u32 {
    cmd | (obj << 8) | (len << 16)
}

unsafe fn send_submit_3d(ctx_id: u32, fence_id: u64, stream: &[u32]) -> Result<(), i32> {
    let g = &*ptr::addr_of!(GPU);
    let bytes = stream.len() * 4;
    if bytes == 0
        || bytes + core::mem::size_of::<CmdSubmit>() > g.cmd_bytes
        || bytes > MAX_VIRTGPU_CMD_BYTES
    {
        return Err(EINVAL);
    }
    let mut cmd = CmdSubmit {
        hdr: CtrlHdr::default(),
        size: bytes as u32,
        padding: 0,
    };
    cmd.hdr.type_ = VIRTIO_GPU_CMD_SUBMIT_3D;
    cmd.hdr.flags = VIRTIO_GPU_FLAG_FENCE;
    cmd.hdr.fence_id = fence_id;
    cmd.hdr.ctx_id = ctx_id;
    let dst = g.cmd_pa as *mut u8;
    ptr::copy_nonoverlapping(
        &cmd as *const CmdSubmit as *const u8,
        dst,
        core::mem::size_of::<CmdSubmit>(),
    );
    ptr::copy_nonoverlapping(
        stream.as_ptr() as *const u8,
        dst.add(core::mem::size_of::<CmdSubmit>()),
        bytes,
    );
    submit_timeout(
        core::mem::size_of::<CmdSubmit>() + bytes,
        VIRTIO_GPU_RESP_OK_NODATA,
        GPU_3D_TIMEOUT_HZ,
    )
}

/// Choose the best capset the device actually advertised: virgl2 (id 2) when
/// available, otherwise virgl (id 1).  Returns 0 when neither exists.
unsafe fn default_capset() -> u32 {
    let g = &*ptr::addr_of!(GPU);
    for rec in g.capsets.iter().take(g.cap_count as usize) {
        if rec.id == VIRTIO_GPU_CAPSET_VIRGL2 {
            return rec.id;
        }
    }
    for rec in g.capsets.iter().take(g.cap_count as usize) {
        if rec.id == VIRTIO_GPU_CAPSET_VIRGL {
            return rec.id;
        }
    }
    0
}

/// Send CTX_CREATE with the Linux `context_init` capset bitmask.  The value
/// is the capset id itself (`1 << (id - 1)` for the only two capset ids the
/// virtio-gpu spec defines), exactly what the Linux kernel forwards for
/// `VIRTGPU_CONTEXT_PARAM_CAPSET_ID`.
unsafe fn ctx_create_with(ctx_id: u32, capset: u32, debug: &[u8]) -> Result<(), i32> {
    let mut cmd = CtxCreate {
        hdr: CtrlHdr::default(),
        nlen: 0,
        context_init: capset,
        debug_name: [0; 64],
    };
    cmd.hdr.type_ = VIRTIO_GPU_CMD_CTX_CREATE;
    cmd.hdr.ctx_id = ctx_id;
    let n = debug.len().min(cmd.debug_name.len());
    cmd.debug_name[..n].copy_from_slice(&debug[..n]);
    cmd.nlen = n as u32;
    send(&cmd, VIRTIO_GPU_RESP_OK_NODATA)?;
    Ok(())
}

unsafe fn ctx_create() -> Result<(), i32> {
    let capset = {
        let g = &*ptr::addr_of!(GPU);
        if g.ctx_capset != 0 {
            g.ctx_capset
        } else {
            default_capset()
        }
    };
    let capset = if capset == 0 { VIRTIO_GPU_CAPSET_VIRGL } else { capset };
    ctx_create_with(PRIVATE_CTX_ID, capset, b"ferrum")?;
    let g = &mut *ptr::addr_of_mut!(GPU);
    g.ctx_live = true;
    g.ctx_capset = capset;
    let m = b"ferrum".len().min(g.ctx_debug.len());
    g.ctx_debug[..m].copy_from_slice(b"ferrum");
    g.ctx_debug_len = m as u32;
    Ok(())
}

unsafe fn ctx_destroy(ctx_id: u32) {
    let mut cmd = CtrlHdr::default();
    cmd.type_ = VIRTIO_GPU_CMD_CTX_DESTROY;
    cmd.ctx_id = ctx_id;
    let _ = send(&cmd, VIRTIO_GPU_RESP_OK_NODATA);
    if ctx_id == PRIVATE_CTX_ID {
        let g = &mut *ptr::addr_of_mut!(GPU);
        g.ctx_live = false;
    }
}

unsafe fn ctx_resource(ctx_id: u32, type_: u32, resource_id: u32) -> Result<(), i32> {
    let cmd = CtxResource {
        hdr: CtrlHdr {
            type_,
            flags: 0,
            fence_id: 0,
            ctx_id,
            padding: 0,
        },
        resource_id,
        padding: 0,
    };
    match send(&cmd, VIRTIO_GPU_RESP_OK_NODATA) {
        Ok(()) => Ok(()),
        Err(e) => {
            crate::sprintln!(
                "drm: ctx_resource fail ctx={} type={:#x} res={} err={}",
                ctx_id,
                type_,
                resource_id,
                e
            );
            Err(e)
        }
    }
}

/// Ensure the per-open client context exists and return its host id.  Mesa
/// calls `VIRTGPU_CONTEXT_INIT` when it creates the winsys, but the legacy
/// path and the private GEM ioctls can reach 3D submission without one; all
/// callers therefore converge here instead of assuming a global context.
unsafe fn client_ctx_ensure(index: usize) -> Result<u32, i32> {
    let client = &mut (*ptr::addr_of_mut!(CLIENTS))[index];
    if client.ctx_live {
        return Ok(client.ctx_id);
    }
    let capset = if client.ctx_capset != 0 {
        client.ctx_capset
    } else {
        let c = default_capset();
        if c == 0 { VIRTIO_GPU_CAPSET_VIRGL } else { c }
    };
    let ctx_id = client.ctx_id;
    ctx_create_with(ctx_id, capset, b"mesa-virgl")?;
    let client = &mut (*ptr::addr_of_mut!(CLIENTS))[index];
    client.ctx_live = true;
    client.ctx_capset = capset;
    let m = b"mesa-virgl".len().min(client.ctx_debug.len());
    client.ctx_debug[..m].copy_from_slice(b"mesa-virgl");
    client.ctx_debug_len = m as u32;
    Ok(ctx_id)
}

fn client_ctx_id(token: u64) -> Result<u32, i32> {
    let Some(index) = client_index_locked(token) else {
        return Err(EINVAL);
    };
    unsafe { client_ctx_ensure(index) }
}

/// Return a live context that has this allocation attached.  Used by the
/// CPU-import sync path, where the mapper (the native compositor) owns no
/// virgl context of its own but must transfer the exporter's host rendering
/// back into the shared guest pages before reading them.
unsafe fn attached_ctx_id(alloc: &GemAlloc) -> Option<u32> {
    if !alloc.res_created {
        return None;
    }
    let clients = &*ptr::addr_of!(CLIENTS);
    for (ci, client) in clients.iter().enumerate() {
        if alloc.ctx_mask & (1u64 << ci) != 0 && client.used && client.ctx_live {
            return Some(client.ctx_id);
        }
    }
    None
}

fn alloc_of_gem(gem: &Gem) -> Option<GemAlloc> {
    unsafe {
        (*ptr::addr_of!(GEM_ALLOCS))
            .get(gem.alloc as usize)
            .copied()
            .filter(|a| a.used)
    }
}

/// Create one host 3D resource from explicit pipe parameters.  The guest
/// backing is one contiguous run; the attach length is page rounded because
/// the host validates the whole run, not the requested logical byte count
/// (Mesa asks for a one-byte texture backing when it uses staging transfers).
unsafe fn resource_create_3d(
    resource_id: u32,
    target: u32,
    format: u32,
    bind: u32,
    width: u32,
    height: u32,
    depth: u32,
    array_size: u32,
    last_level: u32,
    nr_samples: u32,
    flags: u32,
    gem: &Gem,
) -> Result<(), i32> {
    let cmd = Create3D {
        hdr: CtrlHdr {
            type_: VIRTIO_GPU_CMD_RESOURCE_CREATE_3D,
            flags: 0,
            fence_id: 0,
            ctx_id: 0,
            padding: 0,
        },
        resource_id,
        target,
        format,
        bind,
        width,
        height,
        depth,
        array_size,
        last_level,
        nr_samples,
        flags,
        padding: 0,
    };
    send(&cmd, VIRTIO_GPU_RESP_OK_NODATA)?;
    let attach_bytes = (gem.pages as u64) * 4096;
    resource_attach(resource_id, gem.pa, attach_bytes)
}

/// Private GEM objects carry their host resource geometry in the object
/// itself.  The Mesa UAPI path supplies the same fields explicitly.
unsafe fn resource_create_3d_gem(resource_id: u32, gem: &Gem, virgl_format: u32) -> Result<(), i32> {
    resource_create_3d(
        resource_id,
        PIPE_TEXTURE_2D,
        virgl_format,
        VIRGL_BIND_RENDER_TARGET | VIRGL_BIND_SAMPLER_VIEW,
        gem.width,
        gem.height,
        1,
        1,
        0,
        0,
        0,
        gem,
    )
}

unsafe fn transfer_from_host_3d(ctx_id: u32, resource_id: u32, gem: &Gem) -> Result<(), i32> {
    // A zero-size 3D box would make the host reject the whole sync and hide
    // the real window-buffer transfer behind it.  Do not filter on
    // `PIPE_BUFFER`: Xwayland's exported root-window buffer carries the
    // texture geometry even when Mesa reports the buffer target, and the
    // first nested GNOME run depended on that transfer.
    if gem.width == 0 || gem.height == 0 {
        return Ok(());
    }
    let cmd = TransferHost3D {
        hdr: CtrlHdr {
            type_: VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D,
            flags: 0,
            fence_id: 0,
            ctx_id,
            padding: 0,
        },
        box_: GpuBox {
            x: 0,
            y: 0,
            z: 0,
            w: gem.width,
            h: gem.height,
            d: 1,
        },
        offset: 0,
        resource_id,
        level: 0,
        stride: gem.stride,
        layer_stride: gem.stride.saturating_mul(gem.height),
    };
    send(&cmd, VIRTIO_GPU_RESP_OK_NODATA)
}

/// Allocate a host resource id that is not live.  The 0x4000 band is the
/// documented GEM/virgl band; the text console's 0x00c0ffee and dumb handles
/// below 0x1000 stay disjoint.
unsafe fn alloc_resource_id() -> Result<u32, i32> {
    let g = &mut *ptr::addr_of_mut!(GPU);
    let allocs = &*ptr::addr_of!(GEM_ALLOCS);
    for _ in 0..4096u32 {
        let id = 0x4000u32.wrapping_add(g.next_3d_resource & 0x0fff);
        g.next_3d_resource = g.next_3d_resource.wrapping_add(1);
        if !allocs
            .iter()
            .any(|a| a.used && a.res_created && a.res_id == id)
        {
            return Ok(id);
        }
    }
    Err(ENOMEM)
}

/// Make one GEM object a host 3D resource using explicit pipe parameters.
/// `VIRTGPU_RESOURCE_CREATE` is the Linux UAPI entry point and must forward
/// the user's target/format/bind/dimensions verbatim: Mesa creates buffers,
/// textures, render targets and depth resources through the same ioctl.
unsafe fn gem_host_create(
    index: usize,
    token: u64,
    target: u32,
    virgl_format: u32,
    bind: u32,
    width: u32,
    height: u32,
    depth: u32,
    array_size: u32,
    last_level: u32,
    nr_samples: u32,
    vflags: u32,
) -> Result<u32, i32> {
    let gem = {
        let gems = &*ptr::addr_of!(GEMS);
        gems.get(index).copied().filter(|g| g.used && g.refs != 0)
    };
    let Some(gem) = gem else {
        return Err(ENOENT);
    };
    let alloc = alloc_of_gem(&gem).ok_or(ENOENT)?;
    if alloc.res_created {
        return Err(EEXIST);
    }
    let g = &*ptr::addr_of!(GPU);
    if !g.virgl_negotiated {
        return Err(EOPNOTSUPP);
    }
    let resource_id = alloc_resource_id()?;
    if let Err(e) = resource_create_3d(
        resource_id,
        target,
        virgl_format,
        bind,
        width,
        height,
        depth,
        array_size,
        last_level,
        nr_samples,
        vflags,
        &gem,
    ) {
        crate::sprintln!(
            "drm: resource_create fail pid={} res={} target={} fmt={} bind={:#x} {}x{} stride={} size={} err={}",
            crate::sched::current_pid(),
            resource_id,
            target,
            virgl_format,
            bind,
            width,
            height,
            gem.stride,
            gem.size,
            e
        );
        return Err(e);
    }
    {
        let allocs = &mut *ptr::addr_of_mut!(GEM_ALLOCS);
        allocs[gem.alloc as usize].res_id = resource_id;
        allocs[gem.alloc as usize].res_created = true;
    }
    {
        let gems = &mut *ptr::addr_of_mut!(GEMS);
        gems[index].target = target;
        gems[index].virgl_format = virgl_format;
        gems[index].bind = bind;
        gems[index].depth = depth;
        gems[index].array_size = array_size;
        gems[index].last_level = last_level;
        gems[index].nr_samples = nr_samples;
        gems[index].vflags = vflags;
    }
    if let Err(e) = gem_attach_3d(index, token) {
        let allocs = &mut *ptr::addr_of_mut!(GEM_ALLOCS);
        allocs[gem.alloc as usize].res_created = false;
        allocs[gem.alloc as usize].res_id = 0;
        let _ = resource_unref(resource_id);
        return Err(e);
    }
    mark_3d(FERRUM_GPU_CAP_3D_RESOURCE, FERRUM_GPU_STAGE_RESOURCE);
    Ok(resource_id)
}

/// Ensure this resource is attached to the caller's virgl context.  Two
/// clients can import one dma-buf and each needs its own host context
/// attachment; the allocation-level mask makes the attach idempotent without
/// pretending the old global context still exists.
unsafe fn gem_attach_3d(index: usize, token: u64) -> Result<u32, i32> {
    let gem = {
        let gems = &*ptr::addr_of!(GEMS);
        gems.get(index).copied().filter(|g| g.used && g.refs != 0).ok_or(ENOENT)?
    };
    let alloc = alloc_of_gem(&gem).ok_or(ENOENT)?;
    if !alloc.res_created {
        return Err(EINVAL);
    }
    let (ctx_id, ci) = if token == 0 {
        let g = &mut *ptr::addr_of_mut!(GPU);
        if !g.ctx_live {
            ctx_create()?;
            mark_3d(FERRUM_GPU_CAP_3D_CONTEXT, FERRUM_GPU_STAGE_CONTEXT);
        }
        (PRIVATE_CTX_ID, None)
    } else {
        let Some(ci) = client_index_locked(token) else {
            return Err(EINVAL);
        };
        let id = client_ctx_ensure(ci)?;
        mark_3d(FERRUM_GPU_CAP_3D_CONTEXT, FERRUM_GPU_STAGE_CONTEXT);
        (id, Some(ci))
    };
    if let Some(ci) = ci {
        let bit = 1u64 << ci;
        if alloc.ctx_mask & bit == 0 {
            ctx_resource(ctx_id, VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE, alloc.res_id)?;
            let allocs = &mut *ptr::addr_of_mut!(GEM_ALLOCS);
            allocs[gem.alloc as usize].ctx_mask |= bit;
        }
    } else if !alloc.private_ctx {
        ctx_resource(ctx_id, VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE, alloc.res_id)?;
        let allocs = &mut *ptr::addr_of_mut!(GEM_ALLOCS);
        allocs[gem.alloc as usize].private_ctx = true;
    }
    Ok(alloc.res_id)
}

/// Make one GEM object a host 3D resource using its stored pipe geometry.
/// Kept for the private clear path; the Mesa UAPI path passes explicit args.
unsafe fn gem_ensure_3d(index: usize, token: u64) -> Result<u32, i32> {
    let gem = {
        let gems = &*ptr::addr_of!(GEMS);
        gems.get(index).copied().filter(|g| g.used && g.refs != 0)
    };
    let Some(gem) = gem else {
        return Err(ENOENT);
    };
    let alloc = alloc_of_gem(&gem).ok_or(ENOENT)?;
    if alloc.res_created {
        return Ok(alloc.res_id);
    }
    let virgl_format = match gem.format {
        DRM_FORMAT_XRGB8888 => VIRGL_FORMAT_B8G8R8X8_UNORM,
        DRM_FORMAT_ARGB8888 => VIRGL_FORMAT_B8G8R8A8_UNORM,
        _ => gem.virgl_format,
    };
    gem_host_create(
        index,
        token,
        gem.target,
        virgl_format,
        gem.bind,
        gem.width,
        gem.height,
        gem.depth,
        gem.array_size,
        gem.last_level,
        gem.nr_samples,
        gem.vflags,
    )
}

/// A bounded 3D transfer with the caller's box/level/stride.  This is the
/// Linux `VIRTGPU_TRANSFER_{TO,FROM}_HOST` contract, not a full
/// resource/blob transfer layer.
unsafe fn transfer_3d(
    ctx_id: u32,
    resource_id: u32,
    box_: GpuBox,
    level: u32,
    offset: u64,
    stride: u32,
    layer_stride: u32,
    from_host: bool,
) -> Result<(), i32> {
    let cmd = TransferHost3D {
        hdr: CtrlHdr {
            type_: if from_host {
                VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D
            } else {
                VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D
            },
            flags: 0,
            fence_id: 0,
            ctx_id,
            padding: 0,
        },
        box_,
        offset,
        resource_id,
        level,
        stride,
        layer_stride,
    };
    send(&cmd, VIRTIO_GPU_RESP_OK_NODATA)
}

unsafe fn mark_3d(flag: u32, stage: u32) {
    let g = &mut *ptr::addr_of_mut!(GPU);
    g.gpu3d_flags |= flag;
    g.gpu3d_stage = stage;
}

unsafe fn fail_3d(e: i32) -> i32 {
    let g = &mut *ptr::addr_of_mut!(GPU);
    g.gpu3d_error = -e;
    g.gpu3d_stage = FERRUM_GPU_STAGE_FAILED;
    e
}

unsafe fn gpu_3d_clear(handle: u32, rgba: u32) -> Result<FerrumGpuClear, i32> {
    let index = match find_gem(handle) {
        Some(i) => i,
        None => return Err(ENOENT),
    };
    let gem = (*ptr::addr_of!(GEMS))[index];
    if !gem.used {
        return Err(ENOENT);
    }
    let (virgl_format, has_alpha) = match gem.format {
        DRM_FORMAT_XRGB8888 => (VIRGL_FORMAT_B8G8R8X8_UNORM, false),
        DRM_FORMAT_ARGB8888 => (VIRGL_FORMAT_B8G8R8A8_UNORM, true),
        _ => return Err(EINVAL),
    };
    {
        let g = &*ptr::addr_of!(GPU);
        if !g.has_virgl || !g.virgl_negotiated {
            return Err(fail_3d(EOPNOTSUPP));
        }
    }
    let fence_id = {
        let g = &mut *ptr::addr_of_mut!(GPU);
        g.last_fence = g.last_fence.wrapping_add(1).max(1);
        g.last_fence
    };
    let resource_id = {
        let g = &mut *ptr::addr_of_mut!(GPU);
        let id = 0x4000u32.wrapping_add(g.next_3d_resource & 0x0fff);
        g.next_3d_resource = g.next_3d_resource.wrapping_add(1);
        id
    };

    let owned_ctx = {
        let g = &*ptr::addr_of!(GPU);
        !g.ctx_live
    };
    if owned_ctx {
        if let Err(e) = ctx_create() {
            return Err(fail_3d(e));
        }
    }
    mark_3d(FERRUM_GPU_CAP_3D_CONTEXT, FERRUM_GPU_STAGE_CONTEXT);

    if let Err(e) = resource_create_3d_gem(resource_id, &gem, virgl_format) {
        if owned_ctx { ctx_destroy(PRIVATE_CTX_ID); }
        return Err(fail_3d(e));
    }
    mark_3d(FERRUM_GPU_CAP_3D_RESOURCE, FERRUM_GPU_STAGE_RESOURCE);

    if let Err(e) = ctx_resource(PRIVATE_CTX_ID, VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE, resource_id) {
        let _ = resource_unref(resource_id);
        if owned_ctx { ctx_destroy(PRIVATE_CTX_ID); }
        return Err(fail_3d(e));
    }

    let r = ((rgba >> 16) & 0xff) as f32 / 255.0;
    let gg = ((rgba >> 8) & 0xff) as f32 / 255.0;
    let b = (rgba & 0xff) as f32 / 255.0;
    let a = if has_alpha {
        ((rgba >> 24) & 0xff) as f32 / 255.0
    } else {
        1.0
    };
    let mut stream = [0u32; 24];
    let mut n = 0usize;
    stream[n] = virgl_cmd(
        VIRGL_CCMD_CREATE_OBJECT,
        VIRGL_OBJECT_SURFACE,
        VIRGL_OBJ_SURFACE_SIZE,
    );
    n += 1;
    stream[n] = VIRGL_3D_SURFACE_HANDLE;
    n += 1;
    stream[n] = resource_id;
    n += 1;
    stream[n] = virgl_format;
    n += 1;
    stream[n] = 0; // level
    n += 1;
    stream[n] = 0; // first/last layer
    n += 1;
    stream[n] = virgl_cmd(
        VIRGL_CCMD_SET_FRAMEBUFFER_STATE,
        0,
        VIRGL_SET_FRAMEBUFFER_STATE_SIZE,
    );
    n += 1;
    stream[n] = 1; // nr_cbufs
    n += 1;
    stream[n] = 0; // zsurf
    n += 1;
    stream[n] = VIRGL_3D_SURFACE_HANDLE;
    n += 1;
    stream[n] = virgl_cmd(VIRGL_CCMD_CLEAR, 0, VIRGL_OBJ_CLEAR_SIZE);
    n += 1;
    stream[n] = PIPE_CLEAR_COLOR;
    n += 1;
    stream[n] = r.to_bits();
    n += 1;
    stream[n] = gg.to_bits();
    n += 1;
    stream[n] = b.to_bits();
    n += 1;
    stream[n] = a.to_bits();
    n += 1;
    stream[n] = 0; // depth low
    n += 1;
    stream[n] = 0; // depth high
    n += 1;
    stream[n] = 0; // stencil
    n += 1;

    if let Err(e) = send_submit_3d(PRIVATE_CTX_ID, fence_id, &stream[..n]) {
        let _ = ctx_resource(PRIVATE_CTX_ID, VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE, resource_id);
        let _ = resource_unref(resource_id);
        if owned_ctx { ctx_destroy(PRIVATE_CTX_ID); }
        return Err(fail_3d(e));
    }
    let got_fence = response_fence_value();
    if got_fence != fence_id {
        let _ = ctx_resource(PRIVATE_CTX_ID, VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE, resource_id);
        let _ = resource_unref(resource_id);
        if owned_ctx { ctx_destroy(PRIVATE_CTX_ID); }
        return Err(fail_3d(EIO));
    }
    {
        let g = &mut *ptr::addr_of_mut!(GPU);
        g.fences_waited = g.fences_waited.saturating_add(1);
    }
    mark_3d(
        FERRUM_GPU_CAP_3D_SUBMIT | FERRUM_GPU_CAP_FENCE,
        FERRUM_GPU_STAGE_SUBMIT,
    );

    if let Err(e) = transfer_from_host_3d(PRIVATE_CTX_ID, resource_id, &gem) {
        let _ = ctx_resource(PRIVATE_CTX_ID, VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE, resource_id);
        let _ = resource_unref(resource_id);
        if owned_ctx { ctx_destroy(PRIVATE_CTX_ID); }
        return Err(fail_3d(e));
    }
    mark_3d(FERRUM_GPU_CAP_3D_TRANSFER, FERRUM_GPU_STAGE_TRANSFER);

    let _ = ctx_resource(PRIVATE_CTX_ID, VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE, resource_id);
    let _ = resource_unref(resource_id);
    if owned_ctx { ctx_destroy(PRIVATE_CTX_ID); }

    let expected = if has_alpha {
        rgba
    } else {
        rgba & 0x00ff_ffff
    };
    let mut sample = 0u32;
    let mut ok = true;
    for (i, (x, y)) in [
        (0u32, 0u32),
        (gem.width.saturating_sub(1), 0),
        (0, gem.height.saturating_sub(1)),
        (gem.width / 2, gem.height / 2),
        (gem.width.saturating_sub(1), gem.height.saturating_sub(1)),
    ]
    .iter()
    .enumerate()
    {
        let off = (*y as u64) * gem.stride as u64 + (*x as u64) * 4;
        let px = ptr::read_volatile((gem.pa + off) as *const u32);
        let px = if has_alpha { px } else { px & 0x00ff_ffff };
        if i == 0 {
            sample = px;
        }
        if px != expected {
            ok = false;
        }
    }
    if ok {
        mark_3d(FERRUM_GPU_CAP_VERIFIED_PIXELS, FERRUM_GPU_STAGE_PIXELS);
        let g = &mut *ptr::addr_of_mut!(GPU);
        g.gpu3d_error = 0;
        g.verified_handle = handle;
    } else {
        return Err(fail_3d(EIO));
    }
    Ok(FerrumGpuClear {
        handle,
        flags: 0,
        rgba,
        pad: 0,
        fence: fence_id,
        pixel_ok: 1,
        stage: FERRUM_GPU_STAGE_PIXELS,
        sample,
        error: 0,
    })
}

// ---- Userspace DRM ioctls ------------------------------------------------

fn ioctl_version(pml4: u64, arg: u64) -> i64 {
    // Linux's virtio_gpu driver reports major 0.  Mesa's virgl winsys uses
    // `version_major == 0` to accept the device and `version_minor >= 1` to
    // select dma-fence-fd execbuffer.  This driver implements synchronous
    // submit + WAIT but not fence fds, so it reports 0.0 and Mesa takes its
    // legacy fence path.  The name must be `virtio_gpu` so the DRI loader
    // picks `virtio_gpu_dri.so`.
    const NAME: &[u8] = b"virtio_gpu";
    const DATE: &[u8] = b"20261128";
    const DESC: &[u8] = b"FerrumOS virtio-gpu virgl/KMS";
    let mut v: DrmVersion = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    v.major = 0;
    v.minor = 0;
    v.patchlevel = 1;
    for (text, len, ptr) in [
        (NAME, &mut v.name_len, v.name),
        (DATE, &mut v.date_len, v.date),
        (DESC, &mut v.desc_len, v.desc),
    ] {
        let cap = *len;
        if ptr.is_null() {
            if cap != 0 {
                return EFAULT as i64;
            }
            // A count query reports the required bytes including the NUL.
            *len = text.len() + 1;
            continue;
        }
        // Linux copies min(caller capacity, strlen + 1) and reports that
        // count.  libdrm passes exactly the size it allocated, so requiring
        // capacity > strlen would reject every real libdrm caller.
        let n = cap.min(text.len() + 1);
        if n == 0 {
            *len = 0;
            continue;
        }
        let mut out = [0u8; 64];
        let copy = (n - 1).min(text.len()).min(out.len() - 1);
        out[..copy].copy_from_slice(&text[..copy]);
        if let Err(e) = unsafe { crate::linux::write_user(pml4, ptr as u64, &out[..n.min(out.len())]) } {
            return e as i64;
        }
        *len = n;
    }
    match unsafe { write_struct(pml4, arg, &v) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_get_cap(pml4: u64, arg: u64) -> i64 {
    let mut c: DrmGetCap = match unsafe { read_struct(pml4, arg) } {
        Ok(c) => c,
        Err(e) => return e as i64,
    };
    c.value = match c.capability {
        DRM_CAP_DUMB_BUFFER => 1,
        DRM_CAP_DUMB_PREFERRED_DEPTH => 24,
        DRM_CAP_DUMB_PREFER_SHADOW => 1,
        DRM_CAP_PRIME => 3, // DRM_PRIME_CAP_IMPORT | DRM_PRIME_CAP_EXPORT
        DRM_CAP_SYNCOBJ => 1,
        // No vblank/event delivery, no async flip, no modifiers, no
        // timeline syncobj and no hardware cursor plane.  Reporting 0 is
        // deliberate: a compositor must not infer support that is absent.
        DRM_CAP_VBLANK_HIGH_CRTC => 0,
        DRM_CAP_TIMESTAMP_MONOTONIC => 0,
        DRM_CAP_ASYNC_PAGE_FLIP => 0,
        DRM_CAP_CURSOR_WIDTH => 0,
        DRM_CAP_CURSOR_HEIGHT => 0,
        DRM_CAP_ADDFB2_MODIFIERS => 0,
        DRM_CAP_PAGE_FLIP_TARGET => 0,
        DRM_CAP_CRTC_IN_VBLANK_EVENT => 0,
        DRM_CAP_SYNCOBJ_TIMELINE => 0,
        DRM_CAP_ATOMIC_ASYNC_PAGE_FLIP => 0,
        _ => return EINVAL as i64,
    };
    match unsafe { write_struct(pml4, arg, &c) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

/// Format `pci:0000:bb:dd.f` (Linux `GET_UNIQUE` bus ID) for this device.
fn unique_name() -> ([u8; 24], usize) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let g = unsafe { &*ptr::addr_of!(GPU) };
    let mut out = [0u8; 24];
    out[..9].copy_from_slice(b"pci:0000:");
    let mut n = 9;
    for (i, value) in [g.bus, g.dev].into_iter().enumerate() {
        out[n] = HEX[(value >> 4) as usize];
        out[n + 1] = HEX[(value & 0xf) as usize];
        out[n + 2] = if i == 0 { b':' } else { b'.' };
        n += 3;
    }
    out[n] = HEX[(g.func & 0xf) as usize];
    n += 1;
    out[n] = 0;
    (out, n + 1)
}

fn ioctl_get_unique(pml4: u64, arg: u64) -> i64 {
    let mut u: DrmUnique = match unsafe { read_struct(pml4, arg) } {
        Ok(u) => u,
        Err(e) => return e as i64,
    };
    let (buf, len) = unique_name();
    if u.unique_len >= len as u64 {
        if u.unique == 0 {
            return EFAULT as i64;
        }
        if let Err(e) = unsafe { crate::linux::write_user(pml4, u.unique, &buf[..len]) } {
            return e as i64;
        }
    }
    u.unique_len = len as u64;
    match unsafe { write_struct(pml4, arg, &u) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_get_magic(token: u64, pml4: u64, arg: u64) -> i64 {
    let Some(index) = client_index_locked(token) else {
        return EACCES as i64;
    };
    let a = DrmAuth {
        magic: ensure_client_magic(index),
    };
    match unsafe { write_struct(pml4, arg, &a) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_auth_magic(token: u64, pml4: u64, arg: u64) -> i64 {
    let a: DrmAuth = match unsafe { read_struct(pml4, arg) } {
        Ok(a) => a,
        Err(e) => return e as i64,
    };
    if a.magic == 0 {
        return EINVAL as i64;
    }
    if !is_master(token) {
        return EACCES as i64;
    }
    unsafe {
        for client in (*ptr::addr_of_mut!(CLIENTS)).iter_mut() {
            if client.used && client.magic == a.magic {
                // Re-authenticating an already authenticated client is a
                // no-op success, as in Linux.
                client.authenticated = true;
                return 0;
            }
        }
    }
    EINVAL as i64
}

fn ioctl_set_master(token: u64) -> i64 {
    let Some(index) = client_index_locked(token) else {
        return EACCES as i64;
    };
    let slot = index as u32 + 1;
    unsafe {
        if MASTER_SLOT == slot {
            return 0;
        }
        if MASTER_SLOT != NO_MASTER {
            return EACCES as i64;
        }
        MASTER_SLOT = slot;
    }
    0
}

fn ioctl_drop_master(token: u64) -> i64 {
    if !is_master(token) {
        return EINVAL as i64;
    }
    unsafe {
        MASTER_SLOT = NO_MASTER;
    }
    0
}

fn ioctl_set_client_cap(token: u64, pml4: u64, arg: u64) -> i64 {
    let Some(index) = client_index_locked(token) else {
        return EACCES as i64;
    };
    let c: DrmSetClientCap = match unsafe { read_struct(pml4, arg) } {
        Ok(c) => c,
        Err(e) => return e as i64,
    };
    if c.value != 1 {
        return EINVAL as i64;
    }
    match c.capability {
        DRM_CLIENT_CAP_UNIVERSAL_PLANES => {
            unsafe {
                (*ptr::addr_of_mut!(CLIENTS))[index].caps |= CLIENT_CAP_F_UNIVERSAL_PLANES;
            }
            0
        }
        // No atomic commits, no stereo layouts, no aspect-ratio modes, no
        // writeback connectors and no cursor-plane hotspot property.
        DRM_CLIENT_CAP_STEREO_3D
        | DRM_CLIENT_CAP_ATOMIC
        | DRM_CLIENT_CAP_ASPECT_RATIO
        | DRM_CLIENT_CAP_WRITEBACK_CONNECTORS
        | DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT => EOPNOTSUPP as i64,
        _ => EINVAL as i64,
    }
}

fn ioctl_getresources(pml4: u64, arg: u64) -> i64 {
    let mut r: DrmModeCardRes = match unsafe { read_struct(pml4, arg) } {
        Ok(r) => r,
        Err(e) => return e as i64,
    };
    let object_fbs = unsafe { live_fbs() };
    // A dumb buffer that has been registered through ADDFB is already listed
    // by its framebuffer id; do not report the same object twice under the
    // legacy handle-as-fb convention.
    let legacy_dumb = unsafe {
        let bufs = &*ptr::addr_of!(BUFFERS);
        bufs.iter()
            .enumerate()
            .filter(|(i, b)| {
                b.used && b.owner == owner() && !fb_holds(FB_KIND_DUMB, *i as u8)
            })
            .count()
    };
    let fbs = legacy_dumb + object_fbs;
    let in_fbs = r.count_fbs.min(64);
    let in_crtcs = r.count_crtcs.min(64);
    let in_conns = r.count_connectors.min(64);
    let in_encs = r.count_encoders.min(64);

    if in_fbs > 0 {
        if r.fb_id_ptr == 0 {
            return EFAULT as i64;
        }
        let mut n = 0u32;
        // ADDFB(2) ids first, then legacy dumb handles that double as fb ids.
        let fbs = unsafe { &*ptr::addr_of!(FBS) };
        for f in fbs.iter() {
            if n >= in_fbs {
                break;
            }
            if f.used && f.owner == owner() {
                if let Err(e) = unsafe { write_u32(pml4, r.fb_id_ptr + n as u64 * 4, f.id) } {
                    return e as i64;
                }
                n += 1;
            }
        }
        let bufs = unsafe { &*ptr::addr_of!(BUFFERS) };
        for (i, b) in bufs.iter().enumerate() {
            if n >= in_fbs {
                break;
            }
            if b.used && b.owner == owner() && !unsafe { fb_holds(FB_KIND_DUMB, i as u8) } {
                if let Err(e) = unsafe { write_u32(pml4, r.fb_id_ptr + n as u64 * 4, b.handle) } {
                    return e as i64;
                }
                n += 1;
            }
        }
    }
    if in_crtcs > 0 {
        if r.crtc_id_ptr == 0 {
            return EFAULT as i64;
        }
        if let Err(e) = unsafe { write_u32(pml4, r.crtc_id_ptr, CRTC_ID) } {
            return e as i64;
        }
    }
    if in_conns > 0 {
        if r.connector_id_ptr == 0 {
            return EFAULT as i64;
        }
        if let Err(e) = unsafe { write_u32(pml4, r.connector_id_ptr, CONNECTOR_ID) } {
            return e as i64;
        }
    }
    if in_encs > 0 {
        if r.encoder_id_ptr == 0 {
            return EFAULT as i64;
        }
        if let Err(e) = unsafe { write_u32(pml4, r.encoder_id_ptr, ENCODER_ID) } {
            return e as i64;
        }
    }
    r.count_fbs = fbs as u32;
    r.count_crtcs = 1;
    r.count_connectors = 1;
    r.count_encoders = 1;
    r.min_width = 1;
    r.max_width = MAX_DUMB_DIM;
    r.min_height = 1;
    r.max_height = MAX_DUMB_DIM;
    match unsafe { write_struct(pml4, arg, &r) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_getplane_resources(pml4: u64, arg: u64) -> i64 {
    let mut r: DrmModeGetPlaneRes = match unsafe { read_struct(pml4, arg) } {
        Ok(r) => r,
        Err(e) => return e as i64,
    };
    if r.count_planes > 0 {
        if r.plane_id_ptr == 0 {
            return EFAULT as i64;
        }
        if let Err(e) = unsafe { write_u32(pml4, r.plane_id_ptr, PLANE_ID) } {
            return e as i64;
        }
    }
    r.count_planes = 1;
    match unsafe { write_struct(pml4, arg, &r) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_getplane(pml4: u64, arg: u64) -> i64 {
    let mut p: DrmModeGetPlane = match unsafe { read_struct(pml4, arg) } {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    if p.plane_id != PLANE_ID {
        return ENOENT as i64;
    }
    let g = unsafe { &*ptr::addr_of!(GPU) };
    p.crtc_id = if g.active_fb != 0 { CRTC_ID } else { 0 };
    p.fb_id = g.active_fb;
    p.possible_crtcs = 1;
    p.gamma_size = 0;
    if p.count_format_types > 0 {
        if p.format_type_ptr == 0 {
            return EFAULT as i64;
        }
        // The primary plane advertises the one KMS format the driver
        // accepts: XRGB8888.  GEM may also be created as ARGB8888 for
        // rendering, but ADDFB rejects it because the plane does not
        // advertise an alpha format.
        if let Err(e) = unsafe { write_u32(pml4, p.format_type_ptr, DRM_FORMAT_XRGB8888) } {
            return e as i64;
        }
    }
    p.count_format_types = 1;
    match unsafe { write_struct(pml4, arg, &p) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_getproperty(pml4: u64, arg: u64) -> i64 {
    let mut p: DrmModeGetProperty = match unsafe { read_struct(pml4, arg) } {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    if p.prop_id != PROP_PLANE_TYPE_ID {
        return ENOENT as i64;
    }
    if p.count_values > 0 {
        if p.values_ptr == 0 {
            return EFAULT as i64;
        }
        if let Err(e) = unsafe { write_u64(pml4, p.values_ptr, DRM_PLANE_TYPE_PRIMARY) } {
            return e as i64;
        }
    }
    if p.count_enum_blobs > 0 {
        if p.enum_blob_ptr == 0 {
            return EFAULT as i64;
        }
        let mut entry = DrmModePropertyEnum {
            value: DRM_PLANE_TYPE_PRIMARY,
            name: [0; 32],
        };
        entry.name[..7].copy_from_slice(b"Primary");
        if let Err(e) = unsafe { write_struct(pml4, p.enum_blob_ptr, &entry) } {
            return e as i64;
        }
    }
    p.flags = DRM_MODE_PROP_ENUM | DRM_MODE_PROP_IMMUTABLE;
    p.name = [0; 32];
    p.name[..4].copy_from_slice(b"type");
    p.count_values = 1;
    p.count_enum_blobs = 1;
    match unsafe { write_struct(pml4, arg, &p) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_obj_getproperties(pml4: u64, arg: u64) -> i64 {
    let mut o: DrmModeObjGetProperties = match unsafe { read_struct(pml4, arg) } {
        Ok(o) => o,
        Err(e) => return e as i64,
    };
    if o.obj_id != PLANE_ID
        || (o.obj_type != 0 && o.obj_type != DRM_MODE_OBJECT_PLANE)
    {
        return ENOENT as i64;
    }
    if o.count_props > 0 {
        if o.props_ptr == 0 || o.prop_values_ptr == 0 {
            return EFAULT as i64;
        }
        if let Err(e) = unsafe { write_u32(pml4, o.props_ptr, PROP_PLANE_TYPE_ID) } {
            return e as i64;
        }
        if let Err(e) = unsafe { write_u64(pml4, o.prop_values_ptr, DRM_PLANE_TYPE_PRIMARY) } {
            return e as i64;
        }
    }
    o.count_props = 1;
    match unsafe { write_struct(pml4, arg, &o) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

/// No blob-backed property exists in this milestone (there is no EDID blob,
/// no IN_FORMATS descriptor and no atomic MODE_ID).  Recognize the ioctl and
/// fail closed with ENOENT rather than copying an arbitrary length.
fn ioctl_getpropblob(pml4: u64, arg: u64) -> i64 {
    match unsafe { read_struct::<DrmModeGetBlob>(pml4, arg) } {
        Ok(_) => ENOENT as i64,
        Err(e) => e as i64,
    }
}

fn ioctl_getcrtc(pml4: u64, arg: u64) -> i64 {
    let mut c: DrmModeGetCrtc = match unsafe { read_struct(pml4, arg) } {
        Ok(c) => c,
        Err(e) => return e as i64,
    };
    if c.crtc_id != 0 && c.crtc_id != CRTC_ID {
        return ENOENT as i64;
    }
    let g = unsafe { &*ptr::addr_of!(GPU) };
    c.crtc_id = CRTC_ID;
    c.fb_id = g.active_fb;
    c.x = 0;
    c.y = 0;
    c.gamma_size = 0;
    c.count_connectors = 0;
    c.mode_valid = if g.display_w != 0 && g.display_h != 0 { 1 } else { 0 };
    c.mode = display_mode(g);
    match unsafe { write_struct(pml4, arg, &c) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_getencoder(pml4: u64, arg: u64) -> i64 {
    let mut e: DrmModeGetEncoder = match unsafe { read_struct(pml4, arg) } {
        Ok(e) => e,
        Err(e) => return e as i64,
    };
    if e.encoder_id != 0 && e.encoder_id != ENCODER_ID {
        return ENOENT as i64;
    }
    e.encoder_id = ENCODER_ID;
    e.encoder_type = DRM_MODE_ENCODER_VIRTUAL;
    e.crtc_id = CRTC_ID;
    e.possible_crtcs = 1;
    e.possible_clones = 1;
    match unsafe { write_struct(pml4, arg, &e) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_getconnector(pml4: u64, arg: u64) -> i64 {
    let mut c: DrmModeGetConnector = match unsafe { read_struct(pml4, arg) } {
        Ok(c) => c,
        Err(e) => return e as i64,
    };
    if c.connector_id != 0 && c.connector_id != CONNECTOR_ID {
        return ENOENT as i64;
    }
    let g = unsafe { &*ptr::addr_of!(GPU) };
    let in_encoders = c.count_encoders.min(64);
    let in_modes = c.count_modes.min(16);
    if in_encoders > 0 {
        if c.encoders_ptr == 0 {
            return EFAULT as i64;
        }
        if let Err(e) = unsafe { write_u32(pml4, c.encoders_ptr, ENCODER_ID) } {
            return e as i64;
        }
    }
    if in_modes > 0 {
        if c.modes_ptr == 0 {
            return EFAULT as i64;
        }
        let m = display_mode(g);
        if let Err(e) = unsafe { write_struct(pml4, c.modes_ptr, &m) } {
            return e as i64;
        }
    }
    c.connector_id = CONNECTOR_ID;
    c.encoder_id = ENCODER_ID;
    c.connector_type = DRM_MODE_CONNECTOR_VIRTUAL;
    c.connector_type_id = 1;
    c.connection = DRM_MODE_CONNECTED;
    c.mm_width = 0;
    c.mm_height = 0;
    c.subpixel = 0;
    c.count_encoders = 1;
    c.count_modes = 1;
    c.count_props = 0;
    match unsafe { write_struct(pml4, arg, &c) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_create_dumb(pml4: u64, arg: u64) -> i64 {
    let mut c: DrmModeCreateDumb = match unsafe { read_struct(pml4, arg) } {
        Ok(c) => c,
        Err(e) => return e as i64,
    };
    if c.width == 0
        || c.height == 0
        || c.width > MAX_DUMB_DIM
        || c.height > MAX_DUMB_DIM
        || c.bpp != 32
        || c.flags != 0
    {
        return EINVAL as i64;
    }
    let pitch = match c.width.checked_mul(4) {
        Some(v) => v,
        None => return EINVAL as i64,
    };
    let size = match (pitch as u64).checked_mul(c.height as u64) {
        Some(v) if v != 0 && v <= MAX_DUMB_BYTES => v,
        _ => return ENOMEM as i64,
    };
    let pages = size.div_ceil(4096) as usize;

    unsafe {
        let bufs = &mut *ptr::addr_of_mut!(BUFFERS);
        let Some(index) = bufs.iter().position(|b| !b.used) else {
            return ENOMEM as i64;
        };
        let g = &mut *ptr::addr_of_mut!(GPU);
        if g.next_handle == 0 {
            g.next_handle = 1;
        }
        let handle = g.next_handle;
        g.next_handle = g.next_handle.wrapping_add(1);
        let resource_id = 0x100u32.wrapping_add(index as u32);
        let Some(pa) = pmm::alloc_contig(pages) else {
            return ENOMEM as i64;
        };
        ptr::write_bytes(pa as *mut u8, 0, pages * 4096);
        if let Err(e) = resource_create_2d(resource_id, c.width, c.height) {
            pmm::free_pages(pa, pages);
            return e as i64;
        }
        if let Err(e) = resource_attach(resource_id, pa, size) {
            let _ = resource_unref(resource_id);
            pmm::free_pages(pa, pages);
            return e as i64;
        }
        bufs[index] = Buffer {
            used: true,
            handle,
            owner: owner(),
            resource_id,
            width: c.width,
            height: c.height,
            pitch,
            size,
            pa,
            pages,
            attached: true,
        };
        c.handle = handle;
        c.pitch = pitch;
        c.size = size;
        if let Err(e) = write_struct(pml4, arg, &c) {
            let g = &mut *ptr::addr_of_mut!(GPU);
            if g.active_res == resource_id {
                let _ = set_scanout(0, 0, 0);
                g.active_fb = 0;
                g.active_res = 0;
            }
            let _ = resource_unref(resource_id);
            pmm::free_pages(pa, pages);
            (*ptr::addr_of_mut!(BUFFERS))[index] = Buffer::empty();
            return e as i64;
        }
    }
    0
}

fn ioctl_map_dumb(pml4: u64, arg: u64) -> i64 {
    let mut m: DrmModeMapDumb = match unsafe { read_struct(pml4, arg) } {
        Ok(m) => m,
        Err(e) => return e as i64,
    };
    if m.pad != 0 {
        return EINVAL as i64;
    }
    let index = match unsafe { find_buffer(m.handle) } {
        Some(i) => i,
        None => return ENOENT as i64,
    };
    m.offset = DUMB_OFFSET_BASE + index as u64 * DUMB_OFFSET_STRIDE;
    match unsafe { write_struct(pml4, arg, &m) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_destroy_dumb(pml4: u64, arg: u64) -> i64 {
    let d: DrmModeDestroyDumb = match unsafe { read_struct(pml4, arg) } {
        Ok(d) => d,
        Err(e) => return e as i64,
    };
    let index = match unsafe { find_buffer(d.handle) } {
        Some(i) => i,
        None => return ENOENT as i64,
    };
    // A registered framebuffer keeps the pages live until RMFB, matching the
    // reference Linux's framebuffer object holds on its GEM object.
    if unsafe { fb_holds(FB_KIND_DUMB, index as u8) } {
        return EBUSY as i64;
    }
    unsafe {
        let buf = (*ptr::addr_of!(BUFFERS))[index];
        let g = &mut *ptr::addr_of_mut!(GPU);
        if g.active_res == buf.resource_id {
            let _ = set_scanout(0, 0, 0);
            g.active_fb = 0;
            g.active_res = 0;
            text_console_scanout_taken();
        }
        if buf.attached {
            let _ = resource_unref(buf.resource_id);
        }
        match unmap_records_for_slot(index, pml4) {
            Ok(false) => {}
            Ok(true) => return EBUSY as i64,
            Err(e) => return e as i64,
        }
        pmm::free_pages(buf.pa, buf.pages);
        (*ptr::addr_of_mut!(BUFFERS))[index] = Buffer::empty();
    }
    0
}

/// Register a dumb buffer or virgl GEM object as a KMS framebuffer.  The
/// object must already have the requested geometry/stride; `ADDFB2` adds one
/// GEM reference so the framebuffer outlives a closed handle.
unsafe fn add_fb(
    kind: u8,
    slot: usize,
    handle: u32,
    width: u32,
    height: u32,
    format: u32,
    pitch: u32,
) -> Result<u32, i32> {
    if width == 0 || height == 0 || width > MAX_DUMB_DIM || height > MAX_DUMB_DIM {
        return Err(EINVAL);
    }
    if format != DRM_FORMAT_XRGB8888 {
        return Err(EINVAL);
    }
    if kind == FB_KIND_DUMB {
        let bufs = &*ptr::addr_of!(BUFFERS);
        let Some(buf) = bufs.get(slot).filter(|b| b.used && b.owner == owner()) else {
            return Err(ENOENT);
        };
        if buf.handle != handle
            || buf.width != width
            || buf.height != height
            || buf.pitch != pitch
        {
            return Err(EINVAL);
        }
    } else {
        let gems = &*ptr::addr_of!(GEMS);
        let Some(gem) = gems
            .get(slot)
            .filter(|g| g.used && g.handle_live && g.handle == handle && g.owner == owner())
        else {
            return Err(ENOENT);
        };
        let want = VIRGL_FORMAT_B8G8R8X8_UNORM;
        let res_created = alloc_of_gem(&gem).map(|a| a.res_created).unwrap_or(false);
        if gem.width != width
            || gem.height != height
            || gem.stride != pitch
            || gem.target != PIPE_TEXTURE_2D
            || (!res_created
                && gem.format != 0
                && gem.format != DRM_FORMAT_XRGB8888)
            || (res_created && gem.virgl_format != want)
        {
            return Err(EINVAL);
        }
        if !gem_add_ref(slot) {
            return Err(ENOENT);
        }
    }
    let fbs = &mut *ptr::addr_of_mut!(FBS);
    let Some(index) = fbs.iter().position(|f| !f.used) else {
        if kind == FB_KIND_GEM {
            let _ = gem_release_ref(slot);
        }
        return Err(ENOMEM);
    };
    let id = {
        let g = &mut *ptr::addr_of_mut!(GPU);
        FB_ID_BASE.wrapping_add(g.next_fb_id)
    };
    {
        let g = &mut *ptr::addr_of_mut!(GPU);
        g.next_fb_id = g.next_fb_id.wrapping_add(1);
        if g.next_fb_id == 0 {
            g.next_fb_id = 1;
        }
    }
    fbs[index] = Fb {
        used: true,
        id,
        owner: owner(),
        kind,
        slot: slot as u8,
        handle,
        width,
        height,
        format,
        pitch,
    };
    Ok(id)
}

unsafe fn remove_fb(id: u32) -> Result<(), i32> {
    let Some(index) = find_fb(id) else {
        return Err(ENOENT);
    };
    let fb = (*ptr::addr_of!(FBS))[index];
    {
        let g = &mut *ptr::addr_of_mut!(GPU);
        if g.active_fb == fb.id {
            let _ = set_scanout(0, 0, 0);
            g.active_fb = 0;
            g.active_res = 0;
            text_console_scanout_taken();
        }
    }
    if fb.kind == FB_KIND_GEM {
        let _ = gem_release_ref(fb.slot as usize);
    }
    (*ptr::addr_of_mut!(FBS))[index] = Fb::empty();
    Ok(())
}

fn ioctl_addfb(pml4: u64, arg: u64) -> i64 {
    let mut f: DrmModeFbCmd = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if f.fb_id != 0 || f.bpp != 32 || f.depth != 24 {
        return EINVAL as i64;
    }
    let format = DRM_FORMAT_XRGB8888;
    let kind;
    let slot;
    unsafe {
        if let Some(i) = find_buffer(f.handle) {
            kind = FB_KIND_DUMB;
            slot = i;
        } else if let Some(i) = find_gem(f.handle) {
            kind = FB_KIND_GEM;
            slot = i;
        } else {
            return ENOENT as i64;
        }
    }
    let id = match unsafe { add_fb(kind, slot, f.handle, f.width, f.height, format, f.pitch) } {
        Ok(id) => id,
        Err(e) => return e as i64,
    };
    f.fb_id = id;
    match unsafe { write_struct(pml4, arg, &f) } {
        Ok(()) => 0,
        Err(e) => {
            let _ = unsafe { remove_fb(id) };
            e as i64
        }
    }
}

fn ioctl_addfb2(pml4: u64, arg: u64) -> i64 {
    let mut f: DrmModeFbCmd2 = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    // One plane, no interlacing.  Modifiers are accepted only as LINEAR,
    // which is the format every contiguous Ferrum allocation uses.
    if f.fb_id != 0
        || f.flags & !(DRM_MODE_FB_MODIFIERS) != 0
        || f.pixel_format != DRM_FORMAT_XRGB8888
        || f.handles[0] == 0
        || f.handles[1..].iter().any(|h| *h != 0)
        || f.pitches[0] == 0
        || f.pitches[1..].iter().any(|p| *p != 0)
        || f.offsets.iter().any(|o| *o != 0)
        || f.modifier[0] != 0
        || f.modifier[1..].iter().any(|m| *m != 0)
    {
        return EINVAL as i64;
    }
    let kind;
    let slot;
    unsafe {
        if let Some(i) = find_gem(f.handles[0]) {
            kind = FB_KIND_GEM;
            slot = i;
        } else if let Some(i) = find_buffer(f.handles[0]) {
            kind = FB_KIND_DUMB;
            slot = i;
        } else {
            return ENOENT as i64;
        }
    }
    let id = match unsafe {
        add_fb(
            kind,
            slot,
            f.handles[0],
            f.width,
            f.height,
            f.pixel_format,
            f.pitches[0],
        )
    } {
        Ok(id) => id,
        Err(e) => return e as i64,
    };
    f.fb_id = id;
    match unsafe { write_struct(pml4, arg, &f) } {
        Ok(()) => 0,
        Err(e) => {
            let _ = unsafe { remove_fb(id) };
            e as i64
        }
    }
}

fn ioctl_rmfb(pml4: u64, arg: u64) -> i64 {
    let id: u32 = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    match unsafe { remove_fb(id) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_getfb(pml4: u64, arg: u64) -> i64 {
    let mut f: DrmModeFbCmd = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let Some(index) = (unsafe { find_fb(f.fb_id) }) else {
        return ENOENT as i64;
    };
    let fb = unsafe { (*ptr::addr_of!(FBS))[index] };
    if !unsafe { fb_backing_live(&fb) } {
        return ENOENT as i64;
    }
    f.handle = fb.handle;
    f.width = fb.width;
    f.height = fb.height;
    f.pitch = fb.pitch;
    f.bpp = 32;
    f.depth = 24;
    match unsafe { write_struct(pml4, arg, &f) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_getfb2(pml4: u64, arg: u64) -> i64 {
    let mut f: DrmModeFbCmd2 = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let Some(index) = (unsafe { find_fb(f.fb_id) }) else {
        return ENOENT as i64;
    };
    let fb = unsafe { (*ptr::addr_of!(FBS))[index] };
    if !unsafe { fb_backing_live(&fb) } {
        return ENOENT as i64;
    }
    f.width = fb.width;
    f.height = fb.height;
    f.pixel_format = fb.format;
    f.flags = 0;
    f.handles = [fb.handle, 0, 0, 0];
    f.pitches = [fb.pitch, 0, 0, 0];
    f.offsets = [0; 4];
    f.modifier = [0; 4];
    match unsafe { write_struct(pml4, arg, &f) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

unsafe fn fb_backing_live(fb: &Fb) -> bool {
    match fb.kind {
        FB_KIND_GEM => (*ptr::addr_of!(GEMS))
            .get(fb.slot as usize)
            .map_or(false, |g| g.used && g.refs != 0),
        _ => (*ptr::addr_of!(BUFFERS))
            .get(fb.slot as usize)
            .map_or(false, |b| b.used && b.handle == fb.handle),
    }
}

fn ioctl_dirtyfb(pml4: u64, arg: u64) -> i64 {
    let d: DrmModeFbDirtyCmd = match unsafe { read_struct(pml4, arg) } {
        Ok(d) => d,
        Err(e) => return e as i64,
    };
    if d.flags != 0 {
        return EINVAL as i64;
    }
    let (target, fb_id) = match unsafe { resolve_fb(d.fb_id) } {
        Some(t) => t,
        None => return ENOENT as i64,
    };
    match unsafe { commit_target(target, fb_id) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_setcrtc(pml4: u64, arg: u64) -> i64 {
    let c: DrmModeGetCrtc = match unsafe { read_struct(pml4, arg) } {
        Ok(c) => c,
        Err(e) => return e as i64,
    };
    if c.crtc_id != 0 && c.crtc_id != CRTC_ID {
        return ENOENT as i64;
    }
    unsafe {
        if c.fb_id == 0 {
            let g = &mut *ptr::addr_of_mut!(GPU);
            let r = set_scanout(0, 0, 0);
            if r.is_ok() {
                g.active_fb = 0;
                g.active_res = 0;
                text_console_scanout_taken();
            }
            return match r {
                Ok(()) => 0,
                Err(e) => e as i64,
            };
        }
        let (target, fb_id) = match resolve_fb(c.fb_id) {
            Some(t) => t,
            None => return ENOENT as i64,
        };
        match commit_target(target, fb_id) {
            Ok(()) => 0,
            Err(e) => e as i64,
        }
    }
}

fn ioctl_page_flip(pml4: u64, arg: u64) -> i64 {
    let f: DrmModeCrtcPageFlip = match unsafe { read_struct(pml4, arg) } {
        Ok(f) => f,
        Err(e) => return e as i64,
    };
    if f.crtc_id != CRTC_ID || f.flags & DRM_MODE_PAGE_FLIP_ASYNC != 0 {
        return EINVAL as i64;
    }
    if f.flags & !(DRM_MODE_PAGE_FLIP_EVENT | DRM_MODE_PAGE_FLIP_ASYNC) != 0 {
        return EINVAL as i64;
    }
    let (target, fb_id) = match unsafe { resolve_fb(f.fb_id) } {
        Some(t) => t,
        None => return ENOENT as i64,
    };
    let want_event = f.flags & DRM_MODE_PAGE_FLIP_EVENT != 0;
    unsafe {
        let g = &mut *ptr::addr_of_mut!(GPU);
        if want_event {
            // The event fires when this flip's transfer returns inside
            // commit_target.  A pending event from an earlier flip that was
            // never consumed is coalesced by the bounded ring.
            g.flip_want_event = true;
            g.flip_pending = g.flip_pending.saturating_add(1);
        }
    }
    let r = unsafe { commit_target(target, fb_id) };
    if r.is_err() {
        unsafe {
            let g = &mut *ptr::addr_of_mut!(GPU);
            if want_event {
                g.flip_want_event = false;
                g.flip_pending = g.flip_pending.saturating_sub(1);
            }
        }
    }
    match r {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

// ---- vblank waits --------------------------------------------------------
//
// `DRM_IOCTL_WAIT_VBLANK` is the legacy vblank UAPI.  A compositor that is
// not using page-flip events can block here for the next scanout completion;
// `_DRM_VBLANK_EVENT` asks for the same `drm_event_vblank` a flip event
// delivers, so both paths share one bounded queue.  The reply carries the
// current completion sequence and the monotonic time of the last commit.
#[repr(C)]
#[derive(Clone, Copy)]
union DrmWaitVblank {
    request: DrmWaitVblankRequest,
    reply: DrmWaitVblankReply,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmWaitVblankRequest {
    type_: u32,
    sequence: u32,
    signal: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmWaitVblankReply {
    type_: u32,
    sequence: u32,
    tval_sec: i64,
    tval_usec: i64,
}

fn ioctl_wait_vblank(pml4: u64, arg: u64) -> i64 {
    let req = match unsafe { read_struct::<DrmWaitVblankRequest>(pml4, arg) } {
        Ok(r) => r,
        Err(e) => return e as i64,
    };
    // Only the relative file-descriptor wait is meaningful without separate
    // CRTC routing; everything else (secondary, high CRTC, signal) is a
    // legacy feature this device does not have.
    const VBLANK_EVENT: u32 = 0x4000_0000;
    const VBLANK_SIGNAL: u32 = 0x4000_0000; // same bit: signal instead of event
    if req.type_ & VBLANK_SIGNAL != 0 && req.type_ & VBLANK_EVENT == 0 {
        return EINVAL as i64;
    }
    if req.type_ & VBLANK_EVENT != 0 {
        unsafe {
            let g = &mut *ptr::addr_of_mut!(GPU);
            g.flip_want_event = true;
            g.flip_pending = g.flip_pending.saturating_add(1);
        }
        // The event is delivered by the next commit; an EVENT request itself
        // returns immediately, as in the real UAPI.
        let reply = DrmWaitVblankReply {
            type_: req.type_,
            sequence: 0,
            tval_sec: 0,
            tval_usec: 0,
        };
        return match unsafe { write_struct(pml4, arg, &reply) } {
            Ok(()) => 0,
            Err(e) => e as i64,
        };
    }
    // Relative: wait until the completion sequence advances.  Bounded so a
    // device that is not presenting (firmware framebuffer, no flips) cannot
    // spin a caller forever.
    let start = unsafe { (*ptr::addr_of!(GPU)).flip_seq };
    let want = req.sequence.max(1) as u64;
    let deadline = crate::pit::ticks().saturating_add(100);
    loop {
        let seq = unsafe { (*ptr::addr_of!(GPU)).flip_seq };
        if seq.saturating_sub(start) >= want {
            break;
        }
        if crate::pit::ticks() >= deadline {
            return ETIMEDOUT as i64;
        }
        if crate::linux::signal_pending() {
            return EINTR as i64;
        }
        crate::linux::block_ticks(1);
    }
    let g = unsafe { &*ptr::addr_of!(GPU) };
    let reply = DrmWaitVblankReply {
        type_: req.type_,
        sequence: g.flip_seq as u32,
        tval_sec: (crate::pit::uptime_ms() / 1000) as i64,
        tval_usec: ((crate::pit::uptime_ms() % 1000) as i64) * 1000,
    };
    match unsafe { write_struct(pml4, arg, &reply) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

// ---- gamma LUT -----------------------------------------------------------
//
// `GETGAMMA`/`SETGAMMA` are the legacy gamma UAPI used by
// wlr-gamma-control-unstable-v1.  virtio-gpu has no gamma pipeline, so the
// real LUT size is 0.  `GETGAMMA` reporting 0 is how a gamma client learns
// that `SETGAMMA` would be a no-op; `SETGAMMA` with a non-empty LUT is then
// rejected with EOPNOTSUPP instead of pretending to apply it.
#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeCrtcLut {
    crtc_id: u32,
    gamma_size: u32,
    red: u64,
    green: u64,
    blue: u64,
}

fn ioctl_getgamma(pml4: u64, arg: u64) -> i64 {
    let mut c: DrmModeCrtcLut = match unsafe { read_struct(pml4, arg) } {
        Ok(c) => c,
        Err(e) => return e as i64,
    };
    if c.crtc_id != 0 && c.crtc_id != CRTC_ID {
        return ENOENT as i64;
    }
    let g = unsafe { &*ptr::addr_of!(GPU) };
    c.crtc_id = CRTC_ID;
    c.gamma_size = g.gamma_size;
    match unsafe { write_struct(pml4, arg, &c) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_setgamma(pml4: u64, arg: u64) -> i64 {
    let c: DrmModeCrtcLut = match unsafe { read_struct(pml4, arg) } {
        Ok(c) => c,
        Err(e) => return e as i64,
    };
    if c.crtc_id != CRTC_ID {
        return ENOENT as i64;
    }
    let g = unsafe { &mut *ptr::addr_of_mut!(GPU) };
    // A zero-size LUT is the documented way to reset gamma, and is accepted.
    if c.gamma_size == 0 {
        g.gamma_installed = false;
        return 0;
    }
    if c.gamma_size != g.gamma_size {
        return EINVAL as i64;
    }
    if c.red == 0 || c.green == 0 || c.blue == 0 {
        return EFAULT as i64;
    }
    // No hardware LUT exists; accepting a non-empty one would be a lie.
    EOPNOTSUPP as i64
}

fn ioctl_gpu_info(pml4: u64, arg: u64) -> i64 {
    let mut info: FerrumGpuInfo = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let g = unsafe { &*ptr::addr_of!(GPU) };
    info.abi = FERRUM_GPU_ABI;
    info.flags = g.gpu3d_flags
        | FERRUM_GPU_CAP_RENDER_NODE
        | FERRUM_GPU_CAP_PRIME
        | FERRUM_GPU_CAP_SYNCOBJ
        | FERRUM_GPU_CAP_DMABUF;
    info.device_features_lo = g.device_features as u32;
    info.device_features_hi = (g.device_features >> 32) as u32;
    info.negotiated_lo = g.negotiated_features as u32;
    info.negotiated_hi = (g.negotiated_features >> 32) as u32;
    info.capset_count = g.cap_count;
    for i in 0..4usize {
        let c = g.capsets[i];
        info.capset_id[i] = c.id;
        info.capset_version[i] = c.version;
        info.capset_size[i] = c.size;
        info.capset_hash[i] = c.hash;
    }
    info.display_width = g.display_w;
    info.display_height = g.display_h;
    info.max_bo_bytes = MAX_GEM_BYTES as u32;
    info.live_bos = unsafe { live_gems() } as u32;
    info.max_bos = MAX_GEMS as u32;
    info.fences_waited = g.fences_waited;
    info.stage = g.gpu3d_stage;
    info.last_error = g.gpu3d_error;
    info.last_fence = g.last_fence;
    info.verified_handle = g.verified_handle;
    info.reserved = 0;
    match unsafe { write_struct(pml4, arg, &info) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_gem_create(pml4: u64, arg: u64) -> i64 {
    let mut c: FerrumGemCreate = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if c.flags != 0 || c.pad != 0 {
        return EINVAL as i64;
    }
    let index = match unsafe {
        gem_create_locked(c.width, c.height, c.format, c.usage, c.modifier)
    } {
        Ok(i) => i,
        Err(e) => return e as i64,
    };
    let gem = unsafe { (*ptr::addr_of!(GEMS))[index] };
    c.flags = gem.flags;
    c.handle = gem.handle;
    c.stride = gem.stride;
    c.size = gem.size;
    c.modifier = gem.modifier;
    c.pad = 0;
    if let Err(e) = unsafe { write_struct(pml4, arg, &c) } {
        unsafe {
            gem_release_ref(index);
        }
        return e as i64;
    }
    0
}

fn ioctl_gem_info(pml4: u64, arg: u64) -> i64 {
    let mut info: FerrumGemInfo = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let index = match unsafe { find_gem(info.handle) } {
        Some(i) => i,
        None => return ENOENT as i64,
    };
    let gem = unsafe { (*ptr::addr_of!(GEMS))[index] };
    info.width = gem.width;
    info.height = gem.height;
    info.format = gem.format;
    info.flags = gem.flags;
    info.stride = gem.stride;
    info.size = gem.size;
    info.modifier = gem.modifier;
    info.refs = gem.refs;
    info.pad0 = 0;
    info.pad1 = 0;
    info.pad2 = 0;
    match unsafe { write_struct(pml4, arg, &info) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_gem_map(pml4: u64, arg: u64) -> i64 {
    let mut m: FerrumGemMap = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if m.pad != 0 {
        return EINVAL as i64;
    }
    let index = match unsafe { find_gem(m.handle) } {
        Some(i) => i,
        None => return ENOENT as i64,
    };
    m.offset = GEM_OFFSET_BASE + index as u64 * GEM_OFFSET_STRIDE;
    match unsafe { write_struct(pml4, arg, &m) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_gem_destroy(pml4: u64, arg: u64) -> i64 {
    let d: FerrumGemDestroy = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if d.pad != 0 {
        return EINVAL as i64;
    }
    let index = match unsafe { find_gem(d.handle) } {
        Some(i) => i,
        None => return ENOENT as i64,
    };
    unsafe {
        let gems = &mut *ptr::addr_of_mut!(GEMS);
        gems[index].handle_live = false;
        gem_release_ref(index);
    }
    0
}

fn ioctl_gpu_3d_clear(pml4: u64, arg: u64) -> i64 {
    let mut c: FerrumGpuClear = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if c.flags != 0 || c.pad != 0 {
        return EINVAL as i64;
    }
    match unsafe { gpu_3d_clear(c.handle, c.rgba) } {
        Ok(done) => {
            c = done;
            match unsafe { write_struct(pml4, arg, &c) } {
                Ok(()) => 0,
                Err(e) => e as i64,
            }
        }
        Err(e) => {
            let g = unsafe { &*ptr::addr_of!(GPU) };
            c.flags = g.gpu3d_flags;
            c.stage = g.gpu3d_stage;
            c.error = g.gpu3d_error as u32;
            c.pixel_ok = 0;
            let _ = unsafe { write_struct(pml4, arg, &c) };
            e as i64
        }
    }
}

/// `DRM_IOCTL_VIRTGPU_GETPARAM`: the Linux virtgpu parameter query.  Values
/// are honest: 3D and CONTEXT_INIT are reported only when the virgl feature
/// was negotiated; blob/host-visible/cross-device stay 0 because those
/// resource classes are not implemented.
fn ioctl_virtgpu_getparam(pml4: u64, arg: u64) -> i64 {
    let p: DrmVirtgpuGetparam = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if p.value == 0 {
        return EFAULT as i64;
    }
    let g = unsafe { &*ptr::addr_of!(GPU) };
    let value = match p.param {
        VIRTGPU_PARAM_3D_FEATURES => u64::from(g.virgl_negotiated),
        VIRTGPU_PARAM_CAPSET_QUERY_FIX => 1,
        VIRTGPU_PARAM_RESOURCE_BLOB => 0,
        VIRTGPU_PARAM_HOST_VISIBLE => 0,
        VIRTGPU_PARAM_CROSS_DEVICE => 0,
        VIRTGPU_PARAM_CONTEXT_INIT => u64::from(g.virgl_negotiated),
        VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS => {
            let mut mask = 0u64;
            for rec in g.capsets.iter().take(g.cap_count as usize) {
                if rec.id < 64 {
                    mask |= 1u64 << rec.id;
                }
            }
            mask
        }
        // We accept a DEBUG_NAME context parameter but do not copy the user
        // string into CTX_CREATE, so the explicit-debug-name capability is
        // honestly absent (Mesa falls back to its default name).
        VIRTGPU_PARAM_EXPLICIT_DEBUG_NAME => 0,
        _ => return EINVAL as i64,
    };
    if unsafe { crate::linux::write_user(pml4, p.value, &value.to_le_bytes()) }.is_err() {
        return EFAULT as i64;
    }
    0
}

/// `DRM_IOCTL_VIRTGPU_GET_CAPS`: copy the capset payload downloaded by the
/// probe.  Linux copies `min(caller size, host size)` and accepts a version no
/// newer than the advertised maximum; Mesa passes the size of its
/// `union virgl_caps` and expects the shorter host blob to win.
fn ioctl_virtgpu_get_caps(pml4: u64, arg: u64) -> i64 {
    let c: DrmVirtgpuGetCaps = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if c.pad != 0 || c.addr == 0 || c.size == 0 {
        return EINVAL as i64;
    }
    let g = unsafe { &*ptr::addr_of!(GPU) };
    if g.cap_count == 0 {
        return ENOSYS as i64;
    }
    let mut found = None;
    for (i, rec) in g.capsets.iter().take(g.cap_count as usize).enumerate() {
        if rec.id == c.cap_set_id && rec.version >= c.cap_set_ver {
            found = Some((i, rec.size));
            break;
        }
    }
    let Some((index, size)) = found else {
        return EINVAL as i64;
    };
    let copy = c.size.min(size) as usize;
    let base = ptr::addr_of!(CAPSET_DATA) as *const u8;
    let data = unsafe { core::slice::from_raw_parts(base.add(index * MAX_CAPSET_BYTES as usize), copy) };
    if unsafe { crate::linux::write_user(pml4, c.addr, data) }.is_err() {
        return EFAULT as i64;
    }
    0
}

/// `DRM_IOCTL_VIRTGPU_MAP`: translate a GEM handle into the synthetic mmap
/// token used by the Ferrum GEM allocator.  This is the Linux virtgpu contract
/// (`mmap(fd, map.offset, size, MAP_SHARED)`) over the same refcounted object.
fn ioctl_virtgpu_map(pml4: u64, arg: u64) -> i64 {
    let mut m: DrmVirtgpuMap = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if m.pad != 0 {
        return EINVAL as i64;
    }
    let index = match unsafe { find_gem(m.handle) } {
        Some(i) => i,
        None => return ENOENT as i64,
    };
    m.offset = GEM_OFFSET_BASE + index as u64 * GEM_OFFSET_STRIDE;
    if let Err(e) = unsafe { write_struct(pml4, arg, &m) } {
        return e as i64;
    }
    0
}

/// Compute the guest backing size for a `RESOURCE_CREATE` request.  Mesa
/// supplies the exact byte size for buffers/staging resources and for
/// textures it either supplies `total_size` or asks for a one-byte staging
/// placeholder.  When no size is given, derive a conservative level-0
/// allocation from the supplied stride/width/dimensions.
fn virtgpu_backing_size(c: &DrmVirtgpuResourceCreate) -> Option<u64> {
    // The caller's `size` is the *storage* size.  Ubuntu Mesa's virgl winsys
    // passes `stride * format-block-size` for a wrapped (GBM/EGLImage)
    // texture, i.e. one row, while an unwrapped resource passes its whole
    // byte count.  Trusting a one-row value as the backing made the GEM
    // object 1 byte long: PRIME export then produced a dma-buf of size 1 and
    // every import/mmap of it failed (Mesa's EGLImage dma-buf export/import
    // round trip).  A texture backing must always hold the whole image, and
    // a byte buffer still honours the caller's exact size.
    let mut size = c.size as u64;
    if c.target != PIPE_BUFFER {
        let row = if c.stride != 0 {
            c.stride as u64
        } else {
            (c.width as u64).saturating_mul(4).max(1)
        };
        let height = c.height.max(1) as u64;
        let depth = c.depth.max(1) as u64;
        let layers = if c.array_size == 0 { 1 } else { c.array_size as u64 };
        let levels = (c.last_level as u64).saturating_add(1).min(16);
        let whole = row
            .checked_mul(height)?
            .checked_mul(depth)?
            .checked_mul(layers)?
            .checked_mul(levels)?;
        size = size.max(whole);
    }
    Some(size.max(4096))
}

/// `DRM_IOCTL_VIRTGPU_RESOURCE_CREATE`: allocate a guest backing and create
/// the host pipe resource with the caller's exact target/format/bind and
/// dimensions.  Buffers (`PIPE_BUFFER`, target 0), textures, render targets
/// and depth resources all use this one Linux UAPI entry point; the kernel
/// treats the virgl format token as opaque.  Blob/multi-plane imports are not
/// part of this path and use `RESOURCE_CREATE_BLOB`, which stays unimplemented.
fn ioctl_virtgpu_resource_create(pml4: u64, arg: u64, token: u64) -> i64 {
    let mut c: DrmVirtgpuResourceCreate = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    // PIPE_BUFFER(0) through PIPE_TEXTURE_RECT(5)/PIPE_TEXTURE_1D_ARRAY(6).
    if c.target > 6
        || c.width == 0
        || c.height > MAX_DUMB_DIM
        || c.depth > 256
        || c.array_size > 256
        || c.last_level > 15
        || c.nr_samples > 16
        || c.width > MAX_GEM_BYTES as u32
    {
        return EINVAL as i64;
    }
    let Some(size) = virtgpu_backing_size(&c) else {
        return ENOMEM as i64;
    };
    if size == 0 || size > MAX_GEM_BYTES {
        return ENOMEM as i64;
    }
    let index = if c.bo_handle == 0 {
        match unsafe {
            gem_create_virgl(
                size,
                c.width,
                c.height,
                c.stride,
                c.target,
                c.format,
                c.bind,
                c.depth,
                c.array_size,
                c.last_level,
                c.nr_samples,
                c.flags,
            )
        } {
            Ok(i) => i,
            Err(e) => return e as i64,
        }
    } else {
        match unsafe { find_gem(c.bo_handle) } {
            Some(i) => {
                let gems = unsafe { &*ptr::addr_of!(GEMS) };
                let gem = gems[i];
                if alloc_of_gem(&gem).map(|a| a.res_created).unwrap_or(false) {
                    return EEXIST as i64;
                }
                i
            }
            None => return ENOENT as i64,
        }
    };
    let resource_id = match unsafe {
        gem_host_create(
            index,
            token,
            c.target,
            c.format,
            c.bind,
            c.width,
            c.height,
            c.depth,
            c.array_size,
            c.last_level,
            c.nr_samples,
            c.flags,
        )
    } {
        Ok(id) => id,
        Err(e) => {
            // A resource-create failure must not leak a freshly allocated
            // GEM object or its pages.
            if c.bo_handle == 0 {
                unsafe {
                    let gems = &mut *ptr::addr_of_mut!(GEMS);
                    gems[index].handle_live = false;
                    gem_release_ref(index);
                }
            }
            return e as i64;
        }
    };
    unsafe {
        let gems = &*ptr::addr_of!(GEMS);
        c.bo_handle = gems[index].handle;
        c.res_handle = resource_id;
        c.size = gems[index].size.min(u32::MAX as u64) as u32;
        if c.stride == 0 {
            c.stride = gems[index].stride;
        }
    }
    if let Err(e) = unsafe { write_struct(pml4, arg, &c) } {
        return e as i64;
    }
    0
}

fn ioctl_virtgpu_resource_info(pml4: u64, arg: u64) -> i64 {
    let mut i: DrmVirtgpuResourceInfo = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let Some(index) = (unsafe { find_gem(i.bo_handle) }) else {
        return ENOENT as i64;
    };
    unsafe {
        let gems = &*ptr::addr_of!(GEMS);
        let gem = gems[index];
        let res = alloc_of_gem(&gem);
        i.res_handle = res.map(|a| a.res_id).unwrap_or(0);
        i.size = gem.size.min(u32::MAX as u64) as u32;
        i.blob_mem = 0;
    }
    match unsafe { write_struct(pml4, arg, &i) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

/// `DRM_IOCTL_VIRTGPU_CONTEXT_INIT`: select a capset and create this open
/// file description's virgl context.  Linux has one context per DRM file, and
/// the desktop needs that: Xwayland's glamor, Mutter's Cogl and a DRI3 client
/// each own a winsys and must not submit through one shared host context.
/// `NUM_RINGS` is accepted only as zero; poll rings and explicit debug-name
/// copying remain unsupported.  `EEXIST` now means only that this same client
/// already initialized, matching Linux.
fn ioctl_virtgpu_context_init(pml4: u64, arg: u64, token: u64) -> i64 {
    let c: DrmVirtgpuContextInit = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if c.pad != 0
        || c.num_params == 0
        || c.num_params > MAX_VIRTGPU_CONTEXT_PARAMS
        || c.ctx_set_params == 0
    {
        return EINVAL as i64;
    }
    let mut capset = 0u64;
    let mut seen_capset = false;
    for n in 0..c.num_params {
        let p: DrmVirtgpuContextSetParam = match unsafe {
            read_struct(pml4, c.ctx_set_params + n as u64 * 16)
        } {
            Ok(v) => v,
            Err(e) => return e as i64,
        };
        match p.param {
            VIRTGPU_CONTEXT_PARAM_CAPSET_ID => {
                if seen_capset {
                    return EINVAL as i64;
                }
                seen_capset = true;
                capset = p.value;
            }
            VIRTGPU_CONTEXT_PARAM_NUM_RINGS => {
                if p.value != 0 {
                    return EOPNOTSUPP as i64;
                }
            }
            VIRTGPU_CONTEXT_PARAM_POLL_RINGS_MASK => {
                if p.value != 0 {
                    return EOPNOTSUPP as i64;
                }
            }
            VIRTGPU_CONTEXT_PARAM_DEBUG_NAME => {
                // Accepted but not forwarded: `VIRTGPU_PARAM_EXPLICIT_DEBUG_NAME`
                // reports 0, so a correct Mesa never supplies this.
            }
            _ => return EINVAL as i64,
        }
    }
    let g = unsafe { &*ptr::addr_of!(GPU) };
    if !g.virgl_negotiated {
        return EOPNOTSUPP as i64;
    }
    let offered = |id: u32| g.capsets.iter().take(g.cap_count as usize).any(|r| r.id == id);
    let capset = if capset == 0 {
        if offered(VIRTIO_GPU_CAPSET_VIRGL2) {
            VIRTIO_GPU_CAPSET_VIRGL2
        } else if offered(VIRTIO_GPU_CAPSET_VIRGL) {
            VIRTIO_GPU_CAPSET_VIRGL
        } else {
            return EOPNOTSUPP as i64;
        }
    } else if capset == VIRTIO_GPU_CAPSET_VIRGL as u64 || capset == VIRTIO_GPU_CAPSET_VIRGL2 as u64 {
        let id = capset as u32;
        if !offered(id) {
            return EINVAL as i64;
        }
        id
    } else {
        return EINVAL as i64;
    };
    let Some(ci) = client_index_locked(token) else {
        return EINVAL as i64;
    };
    if unsafe { (*ptr::addr_of!(CLIENTS))[ci].ctx_live } {
        return EEXIST as i64;
    }
    let ctx_id = unsafe { (*ptr::addr_of!(CLIENTS))[ci].ctx_id };
    match unsafe { ctx_create_with(ctx_id, capset, b"mesa-virgl") } {
        Ok(()) => {
            unsafe {
                let client = &mut (*ptr::addr_of_mut!(CLIENTS))[ci];
                client.ctx_live = true;
                client.ctx_capset = capset;
                let m = b"mesa-virgl".len().min(client.ctx_debug.len());
                client.ctx_debug[..m].copy_from_slice(b"mesa-virgl");
                client.ctx_debug_len = m as u32;
            }
            0
        }
        Err(e) => e as i64,
    }
}

/// `DRM_IOCTL_VIRTGPU_EXECBUFFER`: pass a bounded virgl command stream to the
/// host with a fence.  Every listed GEM handle is ensured to be a host 3D
/// resource attached to the caller's context first; the stream itself is
/// opaque to the kernel (as on Linux), so shader/draw semantics are the host
/// virglrenderer's.  Submissions are synchronous, which is why WAIT below can
/// be a no-op.  Fence fds, syncobjs and multiple rings are not implemented and
/// return `EOPNOTSUPP`; Mesa's legacy path (DRM version 0.0) only uses WAIT.
fn ioctl_virtgpu_execbuffer(pml4: u64, arg: u64, token: u64) -> i64 {
    let e: DrmVirtgpuExecbuffer = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(x) => {
            crate::sprintln!(
                "drm: execbuffer read fail pid={} err={}",
                crate::sched::current_pid(),
                x
            );
            return x as i64;
        }
    };
    if e.flags & !VIRTGPU_EXECBUF_FLAGS != 0 {
        crate::sprintln!("drm: execbuffer bad flags {:#x}", e.flags);
        return EINVAL as i64;
    }
    if e.flags & (VIRTGPU_EXECBUF_FENCE_FD_IN | VIRTGPU_EXECBUF_FENCE_FD_OUT | VIRTGPU_EXECBUF_RING_IDX) != 0
        || e.num_in_syncobjs != 0
        || e.num_out_syncobjs != 0
        || e.syncobj_stride != 0
    {
        crate::sprintln!(
            "drm: execbuffer unsupported flags={:#x} in={} out={} stride={}",
            e.flags,
            e.num_in_syncobjs,
            e.num_out_syncobjs,
            e.syncobj_stride
        );
        return EOPNOTSUPP as i64;
    }
    if e.size == 0
        || e.size as usize > MAX_VIRTGPU_CMD_BYTES
        || e.size & 3 != 0
        || e.command == 0
        || e.num_bo_handles > MAX_VIRTGPU_BO_HANDLES
        || (e.num_bo_handles != 0 && e.bo_handles == 0)
    {
        crate::sprintln!(
            "drm: execbuffer bad size={} cmd={:#x} nbo={} boptr={:#x}",
            e.size,
            e.command,
            e.num_bo_handles,
            e.bo_handles
        );
        return EINVAL as i64;
    }
    let words = (e.size / 4) as usize;
    let mut stream: Vec<u32> = Vec::new();
    if stream.try_reserve_exact(words).is_err() {
        return ENOMEM as i64;
    }
    stream.resize(words, 0);
    let bytes = unsafe { core::slice::from_raw_parts_mut(stream.as_mut_ptr() as *mut u8, words * 4) };
    if unsafe { crate::linux::copy_from_user(pml4, e.command, bytes) }.is_err() {
        return EFAULT as i64;
    }
    let mut handles = [0u32; MAX_VIRTGPU_BO_HANDLES as usize];
    if e.num_bo_handles != 0 {
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(
                handles.as_mut_ptr() as *mut u8,
                e.num_bo_handles as usize * 4,
            )
        };
        if unsafe { crate::linux::copy_from_user(pml4, e.bo_handles, bytes) }.is_err() {
            return EFAULT as i64;
        }
    }
    for h in handles.iter().take(e.num_bo_handles as usize) {
        let Some(index) = (unsafe { find_gem(*h) }) else {
            crate::sprintln!(
                "drm: execbuffer unknown handle={} pid={}",
                *h,
                crate::sched::current_pid()
            );
            return ENOENT as i64;
        };
        // Mesa creates these through RESOURCE_CREATE, but a private caller
        // may pass a GEM created by FERRUM_GEM_CREATE; materialize it with
        // the object's own pipe geometry instead of rejecting it.
        let gem = unsafe { (*ptr::addr_of!(GEMS))[index] };
        let created = alloc_of_gem(&gem).map(|a| a.res_created).unwrap_or(false);
        let r = if created {
            unsafe { gem_attach_3d(index, token) }
        } else {
            unsafe { gem_ensure_3d(index, token) }
        };
        if let Err(err) = r {
            crate::sprintln!(
                "drm: execbuffer attach fail pid={} handle={} created={} target={} {}x{} err={}",
                crate::sched::current_pid(),
                *h,
                created,
                gem.target,
                gem.width,
                gem.height,
                err
            );
            return err as i64;
        }
    }
    let ctx_id = match client_ctx_id(token) {
        Ok(id) => id,
        Err(err) => {
            crate::sprintln!(
                "drm: execbuffer no ctx pid={} err={}",
                crate::sched::current_pid(),
                err
            );
            return err as i64;
        }
    };
    unsafe { mark_3d(FERRUM_GPU_CAP_3D_CONTEXT, FERRUM_GPU_STAGE_CONTEXT) };
    let fence_id = {
        let g = unsafe { &mut *ptr::addr_of_mut!(GPU) };
        g.last_fence = g.last_fence.wrapping_add(1).max(1);
        g.last_fence
    };
    if let Err(err) = unsafe { send_submit_3d(ctx_id, fence_id, &stream) } {
        crate::sprintln!(
            "drm: execbuffer submit fail pid={} ctx={} bytes={} err={}",
            crate::sched::current_pid(),
            ctx_id,
            stream.len() * 4,
            err
        );
        return err as i64;
    }
    if unsafe { response_fence_value() } != fence_id {
        return EIO as i64;
    }
    unsafe {
        let g = &mut *ptr::addr_of_mut!(GPU);
        g.fences_waited = g.fences_waited.saturating_add(1);
        mark_3d(
            FERRUM_GPU_CAP_3D_SUBMIT | FERRUM_GPU_CAP_FENCE,
            FERRUM_GPU_STAGE_SUBMIT,
        );
    }
    0
}

/// Validate a transfer box against the guest backing.  Textures are checked
/// against their dimensions; buffer transfers treat `box.x..box.x+w` as a
/// byte range.  `stride`/`layer_stride` are accepted only within the backing
/// and are bounded, so a malformed ioctl cannot make the host walk past the
/// allocation.
fn virtgpu_box_valid(gem: &Gem, b: &DrmVirtgpu3dBox, level: u32, offset: u32, stride: u32, layer_stride: u32) -> bool {
    if b.w == 0 || b.h == 0 || b.d == 0 || level > gem.last_level {
        return false;
    }
    if b.x.checked_add(b.w).is_none()
        || b.y.checked_add(b.h).is_none()
        || b.z.checked_add(b.d).is_none()
    {
        return false;
    }
    if offset as u64 > gem.size {
        return false;
    }
    let bytes_per_pixel = if gem.width != 0 && gem.stride != 0 {
        ((gem.stride as u64) + gem.width as u64 - 1) / gem.width as u64
    } else {
        4
    };
    let span = |w: u32, h: u32, d: u32, stride: u32| -> Option<u64> {
        let row = if stride != 0 {
            stride as u64
        } else {
            (w as u64).checked_mul(bytes_per_pixel.max(1))?.max(1)
        };
        row.checked_mul(h.max(1) as u64)?
            .checked_mul(d.max(1) as u64)?
            .checked_add(offset as u64)
    };
    if gem.target == PIPE_BUFFER {
        return (offset as u64)
            .checked_add(b.x as u64)
            .and_then(|o| o.checked_add(b.w as u64))
            .map_or(false, |end| end <= gem.size && b.y == 0 && b.z == 0);
    }
    if b.x + b.w > gem.width || b.y + b.h > gem.height || b.z + b.d > gem.depth.max(1) {
        return false;
    }
    let Some(need) = span(b.w, b.h, b.d, stride) else {
        return false;
    };
    if layer_stride != 0 {
        let Some(ls) = (layer_stride as u64).checked_mul(b.d.max(1) as u64) else {
            return false;
        };
        if ls > gem.size {
            return false;
        }
        return need <= gem.size;
    }
    need <= gem.size
}

fn ioctl_virtgpu_transfer(pml4: u64, arg: u64, from_host: bool, token: u64) -> i64 {
    let t: DrmVirtgpuTransfer = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let Some(index) = (unsafe { find_gem(t.bo_handle) }) else {
        return ENOENT as i64;
    };
    let gem = unsafe { (*ptr::addr_of!(GEMS))[index] };
    let Some(alloc) = alloc_of_gem(&gem) else {
        return EINVAL as i64;
    };
    if !alloc.res_created {
        return EINVAL as i64;
    }
    if !virtgpu_box_valid(&gem, &t.box_, t.level, t.offset, t.stride, t.layer_stride) {
        return EINVAL as i64;
    }
    // Linux attaches resources when the GEM handle is created.  FerrumOS
    // creates the host resource through RESOURCE_CREATE and attaches it to the
    // creator's context; an importer that transfers the same dma-buf attaches
    // it to its own context here.
    let resource_id = match unsafe { gem_attach_3d(index, token) } {
        Ok(id) => id,
        Err(e) => return e as i64,
    };
    let ctx_id = match client_ctx_id(token) {
        Ok(id) => id,
        Err(e) => return e as i64,
    };
    let box_ = GpuBox {
        x: t.box_.x,
        y: t.box_.y,
        z: t.box_.z,
        w: t.box_.w,
        h: t.box_.h,
        d: t.box_.d,
    };
    match unsafe {
        transfer_3d(
            ctx_id,
            resource_id,
            box_,
            t.level,
            t.offset as u64,
            t.stride,
            t.layer_stride,
            from_host,
        )
    } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

/// `DRM_IOCTL_VIRTGPU_WAIT`: submissions are synchronous (the control queue
/// completion is waited with a fence before `EXECBUFFER` returns), so a live
/// resource has no outstanding work.  The handle is still validated and an
/// unknown handle returns `ENOENT`, matching the Linux UAPI.  `NOWAIT` never
/// reports `EBUSY` because there is no asynchronous queue in this driver.
fn ioctl_virtgpu_wait(pml4: u64, arg: u64) -> i64 {
    let w: DrmVirtgpu3dWait = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if w.flags & !VIRTGPU_WAIT_NOWAIT != 0 {
        return EINVAL as i64;
    }
    match unsafe { find_gem(w.handle) } {
        Some(_) => 0,
        None => ENOENT as i64,
    }
}

fn ioctl_gem_close(pml4: u64, arg: u64) -> i64 {
    let c: DrmGemClose = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if c.pad != 0 {
        return EINVAL as i64;
    }
    let index = match unsafe { find_gem(c.handle) } {
        Some(i) => i,
        None => return EINVAL as i64,
    };
    unsafe {
        let gems = &mut *ptr::addr_of_mut!(GEMS);
        gems[index].handle_live = false;
        gem_release_ref(index);
    }
    0
}

/// `DRM_IOCTL_PRIME_HANDLE_TO_FD`.  Called without `DRM_LOCK` because the
/// failure path drops a freshly installed descriptor, whose release hook takes
/// the lock.  The lock only covers the handle lookup and the extra reference.
fn ioctl_prime_handle_to_fd(pml4: u64, arg: u64, token: u64) -> i64 {
    let mut p: DrmPrimeHandle = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    // `fd` is an output field here; libdrm initializes it to -1, and the
    // kernel overwrites it, so only the flags are validated.
    if p.flags & !DRM_CLOEXEC != 0 {
        return EINVAL as i64;
    }
    // Exporting a dma-buf is a handle/metadata operation.  Do not transfer
    // the host rendering into the guest pages here: a GPU compositor imports
    // the fd precisely to scan the host texture out without a CPU round trip.
    // CPU consumers still get fresh pixels because `mmap_dmabuf`, `read(2)`
    // and the explicit `FERRUM_DMABUF_SYNC` path transfer on demand.
    let index = {
        let _g = DRM_LOCK.lock();
        match unsafe { find_gem(p.handle) } {
            Some(i) => {
                let gems = unsafe { &*ptr::addr_of!(GEMS) };
                let gem = gems[i];
                let Some(alloc) = alloc_of_gem(&gem) else {
                    return EINVAL as i64;
                };
                if alloc.res_created {
                    // Attach the shared host resource to the exporter's
                    // context (idempotent); exporting itself copies no pixels.
                    if let Err(e) = unsafe { gem_attach_3d(i, token) } {
                        return e as i64;
                    }
                }
                i
            }
            _ => return ENOENT as i64,
        }
    };
    let index = {
        let _g = DRM_LOCK.lock();
        match unsafe { find_gem(p.handle) } {
            Some(i) if unsafe { gem_add_ref(i) } => i,
            _ => return ENOENT as i64,
        }
    };
    let fd = unsafe { install_dmabuf_fd(index, p.flags & DRM_CLOEXEC != 0) };
    if fd < 0 {
        return fd;
    }
    p.fd = fd as i32;
    if let Err(e) = unsafe { write_struct(pml4, arg, &p) } {
        unsafe {
            let table = crate::sched::task_fdtable(crate::sched::current());
            if !table.is_null() {
                let _ = crate::sched::fdtable::close(table, fd as i32);
            }
        }
        return e as i64;
    }
    0
}

/// `DRM_IOCTL_PRIME_FD_TO_HANDLE`: import a dma-buf descriptor as a new GEM
/// handle owned by the caller.  The imported handle shares the exporter's
/// physical allocation through the `GemAlloc` refcount.
fn ioctl_prime_fd_to_handle(pml4: u64, arg: u64) -> i64 {
    let mut p: DrmPrimeHandle = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if p.flags != 0 || p.fd < 0 {
        return EINVAL as i64;
    }
    let (kind, id) = unsafe {
        let open = crate::sched::fdtable::acquire(
            crate::sched::task_fdtable(crate::sched::current()),
            p.fd,
        );
        if open.is_null() {
            return EBADF as i64;
        }
        let kind = (*open).kind;
        let id = (*open).pipe;
        crate::sched::fdtable::open_put(open);
        (kind, id)
    };
    if kind != crate::pipe::FD_DMABUF {
        return EINVAL as i64;
    }
    let handle = {
        let _g = DRM_LOCK.lock();
        match unsafe { gem_import_locked(id as usize) } {
            Ok(index) => {
                let gems = unsafe { &*ptr::addr_of!(GEMS) };
                let gem = gems[index];
                gem.handle
            }
            Err(e) => return e as i64,
        }
    };
    p.handle = handle;
    if let Err(e) = unsafe { write_struct(pml4, arg, &p) } {
        unsafe {
            let _g = DRM_LOCK.lock();
            if let Some(index) = find_gem(handle) {
                let gems = &mut *ptr::addr_of_mut!(GEMS);
                gems[index].handle_live = false;
                gem_release_ref(index);
            }
        }
        return e as i64;
    }
    0
}

fn ioctl_syncobj_create(pml4: u64, arg: u64) -> i64 {
    let mut c: DrmSyncObjCreate = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if c.handle != 0 {
        return EINVAL as i64;
    }
    let handle = match unsafe { syncobj_create(c.flags) } {
        Ok(h) => h,
        Err(e) => return e as i64,
    };
    c.handle = handle;
    if let Err(e) = unsafe { write_struct(pml4, arg, &c) } {
        unsafe {
            if let Some(index) = find_syncobj(handle) {
                (*ptr::addr_of_mut!(SYNCOBJS))[index] = SyncObj::empty();
            }
        }
        return e as i64;
    }
    0
}

fn ioctl_syncobj_destroy(pml4: u64, arg: u64) -> i64 {
    let d: DrmSyncObjDestroy = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if d.pad != 0 {
        return EINVAL as i64;
    }
    let Some(index) = (unsafe { find_syncobj(d.handle) }) else {
        return ENOENT as i64;
    };
    unsafe {
        (*ptr::addr_of_mut!(SYNCOBJS))[index] = SyncObj::empty();
    }
    0
}

fn copy_syncobj_handles(pml4: u64, ptr: u64, count: u32, out: &mut [u32; MAX_SYNCOBJS]) -> Result<(), i32> {
    if count == 0 || count as usize > MAX_SYNCOBJS || ptr == 0 {
        return Err(EINVAL);
    }
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(
            out.as_mut_ptr() as *mut u8,
            count as usize * core::mem::size_of::<u32>(),
        )
    };
    unsafe { crate::linux::copy_from_user(pml4, ptr, bytes) }
}

fn ioctl_syncobj_wait(pml4: u64, arg: u64) -> i64 {
    let mut w: DrmSyncObjWait = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if w.pad != 0 || w.flags & !SYNCOBJ_WAIT_ALL != 0 {
        return EINVAL as i64;
    }
    let mut handles = [0u32; MAX_SYNCOBJS];
    if let Err(e) = copy_syncobj_handles(pml4, w.handles, w.count_handles, &mut handles) {
        return e as i64;
    }
    let count = w.count_handles as usize;
    let all_mode = w.flags & SYNCOBJ_WAIT_ALL != 0;
    let max_ticks = if w.timeout_nsec < 0 {
        5_000u64
    } else if w.timeout_nsec == 0 {
        0
    } else {
        let ms = ((w.timeout_nsec as u64).saturating_add(999_999)) / 1_000_000;
        ms.max(1).min(SYNCOBJ_WAIT_MAX_NS / 1_000_000)
    };
    let deadline = crate::pit::ticks().saturating_add(max_ticks);
    loop {
        let (all, first) = {
            let _g = DRM_LOCK.lock();
            let mut all = true;
            let mut first = None;
            for (i, handle) in handles[..count].iter().enumerate() {
                let Some(index) = (unsafe { find_syncobj(*handle) }) else {
                    return ENOENT as i64;
                };
                let signaled = unsafe { (*ptr::addr_of!(SYNCOBJS))[index].signaled };
                if signaled {
                    if first.is_none() {
                        first = Some(i as u32);
                    }
                } else {
                    all = false;
                }
            }
            (all, first)
        };
        let done = if all_mode { all } else { first.is_some() };
        if done {
            w.first_signaled = if all_mode { 0 } else { first.unwrap_or(0) };
            return match unsafe { write_struct(pml4, arg, &w) } {
                Ok(()) => 0,
                Err(e) => e as i64,
            };
        }
        if w.timeout_nsec == 0 || crate::pit::ticks() >= deadline {
            return ETIMEDOUT as i64;
        }
        if crate::linux::signal_pending() {
            return -4; // EINTR
        }
        crate::linux::block_ticks(1);
    }
}

fn ioctl_syncobj_array(pml4: u64, arg: u64, signal: bool) -> i64 {
    let a: DrmSyncObjArray = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if a.pad != 0 {
        return EINVAL as i64;
    }
    let mut handles = [0u32; MAX_SYNCOBJS];
    if let Err(e) = copy_syncobj_handles(pml4, a.handles, a.count_handles, &mut handles) {
        return e as i64;
    }
    let count = a.count_handles as usize;
    let _g = DRM_LOCK.lock();
    // Validate the whole array first so a bad handle cannot partially apply.
    for handle in &handles[..count] {
        if unsafe { find_syncobj(*handle) }.is_none() {
            return ENOENT as i64;
        }
    }
    for handle in &handles[..count] {
        if let Some(index) = unsafe { find_syncobj(*handle) } {
            unsafe {
                (*ptr::addr_of_mut!(SYNCOBJS))[index].signaled = signal;
            }
        }
    }
    0
}


fn primary_node_only(nr: u8) -> bool {
    // Linux allows dumb-buffer create/map/destroy on a render node because
    // they are just GEM allocations with a CPU mapping; GBM's kms_swrast
    // backend depends on that.  Every other mode/plane/master/auth request
    // stays primary-node-only.
    if matches!(nr, 0xb2..=0xb4) {
        return false;
    }
    matches!(
        nr,
        0x01 | 0x02 | 0x08 | 0x0d | 0x10 | 0x11 | 0x1e | 0x1f
    ) || (0xa0..=0xbe).contains(&nr)
        || nr == 0xce
}

fn ioctl(node: u8, token: u64, cmd: u32, arg: u64, pml4: u64) -> i64 {
    let typ = (cmd >> 8) & 0xff;
    if typ != DRM_IOCTL_BASE as u32 {
        return ENOTTY as i64;
    }
    let nr = (cmd & 0xff) as u8;
    if node == DRM_NODE_RENDER && primary_node_only(nr) {
        // Linux render nodes reject primary-node/KMS master, auth, property
        // and mode ioctls with EACCES.  Generic GET_CAP/VERSION/GEM/PRIME/
        // syncobj remain available.
        return EACCES as i64;
    }
    match nr {
        DRM_IOCTL_VERSION => ioctl_version(pml4, arg),
        DRM_IOCTL_GET_UNIQUE => ioctl_get_unique(pml4, arg),
        DRM_IOCTL_GET_MAGIC => ioctl_get_magic(token, pml4, arg),
        DRM_IOCTL_GEM_CLOSE => ioctl_gem_close(pml4, arg),
        DRM_IOCTL_GET_CAP => ioctl_get_cap(pml4, arg),
        DRM_IOCTL_SET_CLIENT_CAP => ioctl_set_client_cap(token, pml4, arg),
        DRM_IOCTL_AUTH_MAGIC => ioctl_auth_magic(token, pml4, arg),
        DRM_IOCTL_SET_MASTER => ioctl_set_master(token),
        DRM_IOCTL_DROP_MASTER => ioctl_drop_master(token),
        DRM_IOCTL_PRIME_HANDLE_TO_FD => ioctl_prime_handle_to_fd(pml4, arg, token),
        DRM_IOCTL_PRIME_FD_TO_HANDLE => ioctl_prime_fd_to_handle(pml4, arg),
        DRM_IOCTL_MODE_GETRESOURCES => ioctl_getresources(pml4, arg),
        DRM_IOCTL_MODE_GETCRTC => ioctl_getcrtc(pml4, arg),
        DRM_IOCTL_MODE_GETFB => ioctl_getfb(pml4, arg),
        DRM_IOCTL_MODE_ADDFB => ioctl_addfb(pml4, arg),
        DRM_IOCTL_MODE_RMFB => ioctl_rmfb(pml4, arg),
        DRM_IOCTL_MODE_ADDFB2 => ioctl_addfb2(pml4, arg),
        DRM_IOCTL_MODE_GETFB2 => ioctl_getfb2(pml4, arg),
        DRM_IOCTL_MODE_SETCRTC => {
            if !kms_allowed(token) {
                EACCES as i64
            } else {
                ioctl_setcrtc(pml4, arg)
            }
        }
        DRM_IOCTL_MODE_GETENCODER => ioctl_getencoder(pml4, arg),
        DRM_IOCTL_MODE_GETCONNECTOR => ioctl_getconnector(pml4, arg),
        DRM_IOCTL_MODE_GETPROPERTY => ioctl_getproperty(pml4, arg),
        DRM_IOCTL_MODE_GETPROPBLOB => ioctl_getpropblob(pml4, arg),
        DRM_IOCTL_MODE_PAGE_FLIP => {
            if !kms_allowed(token) {
                EACCES as i64
            } else {
                ioctl_page_flip(pml4, arg)
            }
        }
        DRM_IOCTL_MODE_GETGAMMA => ioctl_getgamma(pml4, arg),
        DRM_IOCTL_MODE_SETGAMMA => {
            if !kms_allowed(token) {
                EACCES as i64
            } else {
                ioctl_setgamma(pml4, arg)
            }
        }
        DRM_IOCTL_WAIT_VBLANK => ioctl_wait_vblank(pml4, arg),
        DRM_IOCTL_MODE_DIRTYFB => {
            if !kms_allowed(token) {
                EACCES as i64
            } else {
                ioctl_dirtyfb(pml4, arg)
            }
        }
        DRM_IOCTL_MODE_CREATE_DUMB => ioctl_create_dumb(pml4, arg),
        DRM_IOCTL_MODE_MAP_DUMB => ioctl_map_dumb(pml4, arg),
        DRM_IOCTL_MODE_DESTROY_DUMB => ioctl_destroy_dumb(pml4, arg),
        DRM_IOCTL_MODE_GETPLANERESOURCES => ioctl_getplane_resources(pml4, arg),
        DRM_IOCTL_MODE_GETPLANE => ioctl_getplane(pml4, arg),
        DRM_IOCTL_MODE_OBJ_GETPROPERTIES => ioctl_obj_getproperties(pml4, arg),
        DRM_IOCTL_SYNCOBJ_CREATE => ioctl_syncobj_create(pml4, arg),
        DRM_IOCTL_SYNCOBJ_DESTROY => ioctl_syncobj_destroy(pml4, arg),
        DRM_IOCTL_SYNCOBJ_WAIT => ioctl_syncobj_wait(pml4, arg),
        DRM_IOCTL_SYNCOBJ_RESET => ioctl_syncobj_array(pml4, arg, false),
        DRM_IOCTL_SYNCOBJ_SIGNAL => ioctl_syncobj_array(pml4, arg, true),
        DRM_IOCTL_VIRTGPU_MAP => ioctl_virtgpu_map(pml4, arg),
        DRM_IOCTL_VIRTGPU_EXECBUFFER => {
            let r = ioctl_virtgpu_execbuffer(pml4, arg, token);
            if r < 0 {
                crate::sprintln!(
                    "drm: execbuffer ioctl ret pid={} cmd={:#x} ret={}",
                    crate::sched::current_pid(),
                    cmd,
                    r
                );
            }
            r
        }
        DRM_IOCTL_VIRTGPU_GETPARAM => ioctl_virtgpu_getparam(pml4, arg),
        DRM_IOCTL_VIRTGPU_RESOURCE_CREATE => ioctl_virtgpu_resource_create(pml4, arg, token),
        DRM_IOCTL_VIRTGPU_RESOURCE_INFO => ioctl_virtgpu_resource_info(pml4, arg),
        DRM_IOCTL_VIRTGPU_TRANSFER_FROM_HOST => ioctl_virtgpu_transfer(pml4, arg, true, token),
        DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST => ioctl_virtgpu_transfer(pml4, arg, false, token),
        DRM_IOCTL_VIRTGPU_WAIT => ioctl_virtgpu_wait(pml4, arg),
        DRM_IOCTL_VIRTGPU_GET_CAPS => ioctl_virtgpu_get_caps(pml4, arg),
        DRM_IOCTL_VIRTGPU_CONTEXT_INIT => ioctl_virtgpu_context_init(pml4, arg, token),
        DRM_IOCTL_FERRUM_GPU_INFO => ioctl_gpu_info(pml4, arg),
        DRM_IOCTL_FERRUM_GEM_CREATE => ioctl_gem_create(pml4, arg),
        DRM_IOCTL_FERRUM_GEM_INFO => ioctl_gem_info(pml4, arg),
        DRM_IOCTL_FERRUM_GEM_MAP => ioctl_gem_map(pml4, arg),
        DRM_IOCTL_FERRUM_GEM_DESTROY => ioctl_gem_destroy(pml4, arg),
        DRM_IOCTL_FERRUM_GPU_3D_CLEAR => ioctl_gpu_3d_clear(pml4, arg),
        _ => ENOTTY as i64,
    }
}

/// Entry point from the shared device ioctl path.  `dev_id` selects the
/// card or render node and `token` is the per-open DRM client stored in the
/// open description's offset.  PRIME export runs outside `DRM_LOCK` because
/// its descriptor-install failure path re-enters the release hook.
pub fn ioctl_dev(dev_id: u8, token: u64, cmd: u32, arg: u64, pml4: u64) -> i64 {
    if !present() {
        return ENODEV as i64;
    }
    let node = match crate::devfs::info(dev_id as u16).map(|d| d.role) {
        Some(crate::devfs::ROLE_DRM_RENDER) => DRM_NODE_RENDER,
        _ => DRM_NODE_CARD,
    };
    let nr = (cmd & 0xff) as u8;
    let self_locking = matches!(
        nr,
        DRM_IOCTL_PRIME_HANDLE_TO_FD
            | DRM_IOCTL_PRIME_FD_TO_HANDLE
            | DRM_IOCTL_SYNCOBJ_WAIT
            | DRM_IOCTL_SYNCOBJ_RESET
            | DRM_IOCTL_SYNCOBJ_SIGNAL
    );
    if (cmd >> 8) & 0xff == DRM_IOCTL_BASE as u32 && self_locking {
        return ioctl(node, token, cmd, arg, pml4);
    }
    let _g = DRM_LOCK.lock();
    ioctl(node, token, cmd, arg, pml4)
}

/// Map one dumb buffer or GEM object into `pml4` at `va`.
/// Returns the mapped address or a Linux errno.
///
/// The `off` argument is the synthetic token returned by MAP_DUMB or
/// FERRUM_GEM_MAP; it must match a live object owned by the calling thread
/// group.  Only page-aligned MAP_SHARED mappings of at most the rounded
/// object size are accepted.  A GEM mapping takes one lifetime reference: the
/// pages stay alive after GEM_DESTROY until the address space is torn down.
pub unsafe fn mmap(pml4: u64, dev_id: u8, va: u64, len: u64, off: u64, writable: bool) -> i64 {
    if !present() {
        return ENODEV as i64;
    }
    if len == 0 || len & 0xfff != 0 || va & 0xfff != 0 {
        return EINVAL as i64;
    }
    let _g = DRM_LOCK.lock();
    let mut kind = 0xffu8;
    let mut index = 0usize;
    let mut base_pa = 0u64;
    let mut map_pages = 0usize;
    // Dumb buffers are valid on both nodes (Linux's render-node rule); the
    // owner tag still prevents one client from mapping another's buffer.
    {
        let bufs = &*ptr::addr_of!(BUFFERS);
        for (i, b) in bufs.iter().enumerate() {
            if !b.used || b.owner != owner() {
                continue;
            }
            if off == DUMB_OFFSET_BASE + i as u64 * DUMB_OFFSET_STRIDE {
                kind = MAP_KIND_DUMB;
                index = i;
                base_pa = b.pa;
                map_pages = b.pages;
                break;
            }
        }
    }
    if kind == 0xff {
        let gems = &*ptr::addr_of!(GEMS);
        for (i, gem) in gems.iter().enumerate() {
            if !gem.used || !gem.handle_live || gem.owner != owner() {
                continue;
            }
            if off == GEM_OFFSET_BASE + i as u64 * GEM_OFFSET_STRIDE {
                kind = MAP_KIND_GEM;
                index = i;
                base_pa = gem.pa;
                map_pages = gem.pages;
                break;
            }
        }
    }
    if kind == 0xff {
        return EINVAL as i64;
    }
    let map_bytes = (map_pages as u64) * 4096;
    if len > map_bytes {
        return EINVAL as i64;
    }
    let maps = &mut *ptr::addr_of_mut!(MAPPINGS);
    let Some(mslot) = maps.iter().position(|m| !m.used) else {
        return ENOMEM as i64;
    };
    if kind == MAP_KIND_GEM && !gem_add_ref(index) {
        return EINVAL as i64;
    }

    let flags = vmm::PRESENT
        | vmm::USER
        | vmm::NX
        | vmm::SHARED
        | if writable { vmm::WRITE } else { 0 };
    let pages = (len / 4096) as usize;
    let mut mapped = 0usize;
    while mapped < pages {
        let dest = va + mapped as u64 * 4096;
        let pa = base_pa + mapped as u64 * 4096;
        if !vmm::map_page(pml4, dest, pa, flags, || pmm::alloc_zeroed_page()) {
            let mut undo = 0usize;
            while undo < mapped {
                vmm::unmap_page(pml4, va + undo as u64 * 4096);
                undo += 1;
            }
            if kind == MAP_KIND_GEM {
                gem_release_ref(index);
            }
            return ENOMEM as i64;
        }
        mapped += 1;
    }
    maps[mslot] = Mapping {
        used: true,
        pml4,
        va,
        len,
        slot: index as u16,
        kind,
    };
    va as i64
}

/// Track shared mappings copied by a Linux fork.  Dumb mappings stay owned by
/// the buffer (destroy returns EBUSY for another address space); GEM mappings
/// take a lifetime reference so the parent may destroy its handle while a
/// forked child still reads the mapping.
pub fn fork_pml4(src: u64, dst: u64) -> bool {
    if !present() {
        return true;
    }
    let _g = DRM_LOCK.lock();
    unsafe {
        let maps = &mut *ptr::addr_of_mut!(MAPPINGS);
        let snapshot = *maps;
        let mut added = [false; MAX_MAPPINGS];
        for m in snapshot.iter() {
            if !m.used || m.pml4 != src {
                continue;
            }
            let Some(slot) = maps.iter().position(|x| !x.used) else {
                for (j, on) in added.iter().enumerate() {
                    if *on {
                        if maps[j].kind == MAP_KIND_GEM {
                            gem_release_ref(maps[j].slot as usize);
                        }
                        maps[j] = Mapping::empty();
                    }
                }
                return false;
            };
            if m.kind == MAP_KIND_GEM && !gem_add_ref(m.slot as usize) {
                for (j, on) in added.iter().enumerate() {
                    if *on {
                        if maps[j].kind == MAP_KIND_GEM {
                            gem_release_ref(maps[j].slot as usize);
                        }
                        maps[j] = Mapping::empty();
                    }
                }
                return false;
            }
            maps[slot] = Mapping {
                used: true,
                pml4: dst,
                va: m.va,
                len: m.len,
                slot: m.slot,
                kind: m.kind,
            };
            added[slot] = true;
        }
    }
    true
}

/// True when `pml4` owns at least one live DRM mapping record.  Native fork
/// refuses such a process because the buffer-ownership record has no
/// per-address-space clone hook; sharing the PTEs without duplicating the
/// record could outlive the pages.
pub fn pml4_has_mappings(pml4: u64) -> bool {
    if !present() {
        return false;
    }
    let _g = DRM_LOCK.lock();
    unsafe {
        let maps = &*ptr::addr_of!(MAPPINGS);
        maps.iter().any(|m| m.used && m.pml4 == pml4)
    }
}

/// Drop mapping records for an explicit `munmap`.  The native compositor maps
/// every imported wl_drm buffer once and unmaps it when the Wayland buffer is
/// released; without this hook those records leaked until the process exited
/// and a 16-entry table failed the first 800x600 GNOME frame with ENOMEM.
/// Partial unmap keeps the remaining range (splitting the record when the
/// hole is in the middle) so `release_pml4` still releases exactly one GEM
/// reference per surviving record.
pub unsafe fn munmap(pml4: u64, addr: u64, len: u64) {
    if !present() || len == 0 {
        return;
    }
    let Some(end) = addr.checked_add(len) else {
        return;
    };
    let _g = DRM_LOCK.lock();
    let maps = &mut *ptr::addr_of_mut!(MAPPINGS);
    for i in 0..MAX_MAPPINGS {
        let m = maps[i];
        if !m.used || m.pml4 != pml4 {
            continue;
        }
        let mstart = m.va;
        let mend = m.va.saturating_add(m.len);
        if end <= mstart || addr >= mend {
            continue;
        }
        if addr <= mstart && end >= mend {
            maps[i] = Mapping::empty();
            if m.kind == MAP_KIND_GEM {
                gem_release_ref(m.slot as usize);
            }
        } else if addr <= mstart {
            maps[i].va = end;
            maps[i].len = mend - end;
        } else if end >= mend {
            maps[i].len = addr - mstart;
        } else {
            let Some(j) = maps.iter().position(|x| !x.used) else {
                // No room to split: keep the record.  It still owns exactly
                // one reference and teardown releases it; the hole merely
                // leaves a stale PTE range that is already unmapped.
                continue;
            };
            if m.kind == MAP_KIND_GEM && !gem_add_ref(m.slot as usize) {
                continue;
            }
            maps[j] = Mapping {
                used: true,
                pml4,
                va: end,
                len: mend - end,
                slot: m.slot,
                kind: m.kind,
            };
            maps[i].len = addr - mstart;
        }
    }
}

/// Drop mapping records when a Linux address space is torn down.  Dumb pages
/// stay owned by the DRM buffer (a leaked handle must never become a dangling
/// PTE); a GEM mapping reference is released and the pages are freed only when
/// the last handle/mapping reference disappears.
pub fn release_pml4(pml4: u64) {
    if !present() {
        return;
    }
    let _g = DRM_LOCK.lock();
    unsafe {
        let maps = &mut *ptr::addr_of_mut!(MAPPINGS);
        for m in maps.iter_mut() {
            if !m.used || m.pml4 != pml4 {
                continue;
            }
            let record = *m;
            m.used = false;
            if record.kind == MAP_KIND_GEM && gem_release_ref(record.slot as usize) {
                let mut off = 0u64;
                while off < record.len {
                    vmm::unmap_page(pml4, record.va + off);
                    off += 4096;
                }
            }
        }
    }
}
