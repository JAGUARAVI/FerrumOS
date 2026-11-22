//! Bounded virtio-gpu 1.0 PCI driver and a minimal KMS/DRM front end.
//!
//! This is DRM/KMS **M1**: one modern virtio-gpu control queue, one virtual
//! connector/CRTC/encoder, dumb buffers backed by contiguous PMM pages, and a
//! synchronous commit path (`DIRTYFB`, `SETCRTC`, flag-less `PAGE_FLIP`) that
//! transfers the buffer to the host, flushes it, and binds it to scanout 0.
//!
//! Deliberate limits: no GEM/prime, no GPU 3D or virgl, no fences, no DRM
//! master/auth/lease, no hotplug, no cursor plane, no multiple CRTCs, no
//! vblank events, no demand paging and no GBM/EGL/Wayland.  A dumb-buffer
//! handle doubles as the KMS framebuffer id because there is no ADD_FB object
//! layer yet.  The driver is polled (no MSI/MSI-X) and uses the kernel
//! identity map only for DMA memory.
//!
//! Safety rules:
//! * all user pointers go through the checked Linux copy helpers;
//! * dumb dimensions are capped at 4096x4096 and 16 MiB;
//! * the mmap offset is a synthetic per-buffer token, never a physical
//!   address, and a mapping must match a live buffer owned by the caller;
//! * destroy unmaps only mappings in the caller's own PML4 and refuses
//!   (`EBUSY`) when another address space still maps the buffer;
//! * buffers and their pages are never freed implicitly on process exit, so a
//!   leaked handle consumes a bounded slot rather than becoming a dangling
//!   page table entry.

use crate::pci::{self, PciDevice};
use crate::pmm;
use crate::sync::IrqSpinLock;
use crate::vmm;
use core::ptr;
use core::sync::atomic::{fence, AtomicBool, Ordering};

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
const MAX_MAPPINGS: usize = 16;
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

const VIRTIO_GPU_RESP_OK_NODATA: u32 = 0x1100;
const VIRTIO_GPU_RESP_OK_DISPLAY_INFO: u32 = 0x1101;
const VIRTIO_GPU_RESP_ERR_UNSPEC: u32 = 0x1200;
const VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY: u32 = 0x1201;
const VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
const VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
const VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

// Virtio-gpu 2D formats are byte-order names, not DRM fourcc values.
// DRM_FORMAT_XRGB8888 (little-endian bytes B,G,R,X) is
// VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM = 2.
const VIRTIO_GPU_FORMAT_XRGB8888: u32 = 2;

const DRM_IOCTL_BASE: u8 = b'd';
const DRM_IOCTL_VERSION: u8 = 0x00;
const DRM_IOCTL_GET_CAP: u8 = 0x0c;
const DRM_IOCTL_MODE_GETRESOURCES: u8 = 0xa0;
const DRM_IOCTL_MODE_GETCRTC: u8 = 0xa1;
const DRM_IOCTL_MODE_SETCRTC: u8 = 0xa2;
const DRM_IOCTL_MODE_GETENCODER: u8 = 0xa6;
const DRM_IOCTL_MODE_GETCONNECTOR: u8 = 0xa7;
const DRM_IOCTL_MODE_PAGE_FLIP: u8 = 0xb0;
const DRM_IOCTL_MODE_DIRTYFB: u8 = 0xb1;
const DRM_IOCTL_MODE_CREATE_DUMB: u8 = 0xb2;
const DRM_IOCTL_MODE_MAP_DUMB: u8 = 0xb3;
const DRM_IOCTL_MODE_DESTROY_DUMB: u8 = 0xb4;

const DRM_CAP_DUMB_BUFFER: u64 = 0x1;
const DRM_CAP_DUMB_PREFERRED_DEPTH: u64 = 0x3;

const DRM_MODE_CONNECTOR_VIRTUAL: u32 = 15;
const DRM_MODE_ENCODER_VIRTUAL: u32 = 5;
const DRM_MODE_CONNECTED: u32 = 1;
const DRM_MODE_TYPE_PREFERRED: u32 = 1 << 3;

const DRM_MODE_PAGE_FLIP_EVENT: u32 = 0x01;
const DRM_MODE_PAGE_FLIP_ASYNC: u32 = 0x02;

const CRTC_ID: u32 = 0x10;
const ENCODER_ID: u32 = 0x20;
const CONNECTOR_ID: u32 = 0x30;

const ENOENT: i32 = -2;
const EIO: i32 = -5;
const ENOMEM: i32 = -12;
const EFAULT: i32 = -14;
const EBUSY: i32 = -16;
const ENODEV: i32 = -19;
const EINVAL: i32 = -22;
const ENOTTY: i32 = -25;
const EOPNOTSUPP: i32 = -95;
const ETIMEDOUT: i32 = -110;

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
    active_handle: u32,
    next_handle: u32,
}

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
            active_handle: 0,
            next_handle: 1,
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

#[derive(Clone, Copy)]
struct Mapping {
    used: bool,
    pml4: u64,
    va: u64,
    len: u64,
    slot: u8,
}

impl Mapping {
    const fn empty() -> Self {
        Mapping {
            used: false,
            pml4: 0,
            va: 0,
            len: 0,
            slot: 0,
        }
    }
}

// ---- Linux DRM UAPI structures (x86_64) -----------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmVersion {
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

const _: () = assert!(core::mem::size_of::<DrmVersion>() == 64);
const _: () = assert!(core::mem::size_of::<DrmGetCap>() == 16);
const _: () = assert!(core::mem::size_of::<DrmModeModeinfo>() == 68);
const _: () = assert!(core::mem::size_of::<DrmModeCardRes>() == 64);
const _: () = assert!(core::mem::size_of::<DrmModeGetCrtc>() == 104);
const _: () = assert!(core::mem::size_of::<DrmModeGetConnector>() == 80);
const _: () = assert!(core::mem::size_of::<DrmModeCreateDumb>() == 32);
const _: () = assert!(core::mem::size_of::<DrmModeFbDirtyCmd>() == 24);
const _: () = assert!(core::mem::size_of::<CtrlHdr>() == 24);
const _: () = assert!(core::mem::size_of::<Create2D>() == 40);
const _: () = assert!(core::mem::size_of::<AttachBacking>() == 48);
const _: () = assert!(core::mem::size_of::<SetScanout>() == 48);
const _: () = assert!(core::mem::size_of::<TransferToHost2D>() == 56);

static PRESENT: AtomicBool = AtomicBool::new(false);
static DRM_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut GPU: GpuState = GpuState::empty();
static mut BUFFERS: [Buffer; MAX_BUFFERS] = [Buffer::empty(); MAX_BUFFERS];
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

unsafe fn submit(cmd_len: usize, expected: u32) -> Result<(), i32> {
    let g = &mut *ptr::addr_of_mut!(GPU);
    if !g.present || g.broken || cmd_len > 4096 {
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
    let budget = hz / 2; // 500 ms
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
                    VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID => ENOENT,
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

unsafe fn send<T>(value: &T, expected: u32) -> Result<(), i32> {
    let g = &*ptr::addr_of!(GPU);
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

unsafe fn resource_flush(buf: &Buffer) -> Result<(), i32> {
    let mut cmd = ResourceFlush {
        hdr: CtrlHdr::default(),
        r: Rect {
            x: 0,
            y: 0,
            width: buf.width,
            height: buf.height,
        },
        resource_id: buf.resource_id,
        padding: 0,
    };
    cmd.hdr.type_ = VIRTIO_GPU_CMD_RESOURCE_FLUSH;
    send(&cmd, VIRTIO_GPU_RESP_OK_NODATA)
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

    // Require VIRTIO_F_VERSION_1 (device feature bit 32).
    wr32(common + 0x00, 0);
    let _ = rd32(common + 0x04);
    wr32(common + 0x00, 1);
    let hi = rd32(common + 0x04);
    if hi & 1 == 0 {
        return Err(EOPNOTSUPP);
    }
    // Do not negotiate VIRGL (bit 0) or any other GPU feature.
    wr32(common + 0x08, 0);
    wr32(common + 0x0c, 0);
    wr32(common + 0x08, 1);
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
        pmm::alloc_zeroed_page(),
    ];
    let mut pages = [0u64; 5];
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
    let desc_pa = pages[0];
    let avail_pa = pages[1];
    let used_pa = pages[2];
    let cmd_pa = pages[3];
    let resp_pa = pages[4];

    let desc = desc_pa as *mut Desc;
    ptr::write(
        desc.add(0),
        Desc {
            addr: cmd_pa,
            len: 4096,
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
        return Err(EINVAL);
    }
    wr8(common + 0x14, 3 | 8 | 4); // DRIVER_OK
    fence(Ordering::SeqCst);
    wr16(notify + noff * 4, 0);

    let g = &mut *ptr::addr_of_mut!(GPU);
    *g = GpuState::empty();
    g.common = common;
    g.notify = notify;
    g.notify_off = noff as u16;
    g.qsize = qsize;
    g.desc_pa = desc_pa;
    g.avail_pa = avail_pa;
    g.used_pa = used_pa;
    g.cmd_pa = cmd_pa;
    g.resp_pa = resp_pa;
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
        let _g = DRM_LOCK.lock();
        match unsafe { setup(dev) } {
            Ok(()) => {
                let g = unsafe { &*ptr::addr_of!(GPU) };
                PRESENT.store(true, Ordering::Release);
                crate::kprintln!(
                    "  virtio-gpu: KMS card0 {}x{} scanout={} ({}:{}:{})",
                    g.display_w,
                    g.display_h,
                    if g.display_enabled { "on" } else { "default" },
                    dev.bus,
                    dev.dev,
                    dev.func
                );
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

unsafe fn live_buffers() -> usize {
    let bufs = &*ptr::addr_of!(BUFFERS);
    bufs.iter()
        .filter(|b| b.used && b.owner == owner())
        .count()
}

unsafe fn commit_buffer(index: usize) -> Result<(), i32> {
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
    if g.active_handle != buf.handle {
        set_scanout(buf.resource_id, buf.width, buf.height)?;
        g.active_handle = buf.handle;
    }
    Ok(())
}

unsafe fn unmap_records_for_slot(index: usize, pml4: u64) -> Result<bool, i32> {
    let maps = &mut *ptr::addr_of_mut!(MAPPINGS);
    let mut other = false;
    for m in maps.iter_mut() {
        if m.used && m.slot as usize == index {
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

// ---- Userspace DRM ioctls ------------------------------------------------

fn ioctl_version(pml4: u64, arg: u64) -> i64 {
    const NAME: &[u8] = b"ferrum";
    const DATE: &[u8] = b"20261122";
    const DESC: &[u8] = b"FerrumOS virtio-gpu KMS M1";
    let mut v: DrmVersion = match unsafe { read_struct(pml4, arg) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    v.major = 1;
    v.minor = 0;
    v.patchlevel = 0;
    for (text, len, ptr) in [
        (NAME, &mut v.name_len, v.name),
        (DATE, &mut v.date_len, v.date),
        (DESC, &mut v.desc_len, v.desc),
    ] {
        let cap = *len;
        *len = text.len();
        if cap == 0 || ptr.is_null() {
            if cap != 0 {
                return EFAULT as i64;
            }
            continue;
        }
        if cap <= text.len() {
            return EINVAL as i64;
        }
        let mut out = [0u8; 64];
        let n = text.len().min(out.len() - 1);
        out[..n].copy_from_slice(&text[..n]);
        if let Err(e) = unsafe { crate::linux::write_user(pml4, ptr as u64, &out[..n + 1]) } {
            return e as i64;
        }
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
        _ => return EINVAL as i64,
    };
    match unsafe { write_struct(pml4, arg, &c) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl_getresources(pml4: u64, arg: u64) -> i64 {
    let mut r: DrmModeCardRes = match unsafe { read_struct(pml4, arg) } {
        Ok(r) => r,
        Err(e) => return e as i64,
    };
    let fbs = unsafe { live_buffers() };
    let in_fbs = r.count_fbs.min(64);
    let in_crtcs = r.count_crtcs.min(64);
    let in_conns = r.count_connectors.min(64);
    let in_encs = r.count_encoders.min(64);

    if in_fbs > 0 {
        if r.fb_id_ptr == 0 {
            return EFAULT as i64;
        }
        let bufs = unsafe { &*ptr::addr_of!(BUFFERS) };
        let mut n = 0u32;
        for b in bufs.iter() {
            if n >= in_fbs {
                break;
            }
            if b.used && b.owner == owner() {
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
    c.fb_id = g.active_handle;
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
            if g.active_handle == handle {
                let _ = set_scanout(0, 0, 0);
                g.active_handle = 0;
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
    unsafe {
        let buf = (*ptr::addr_of!(BUFFERS))[index];
        let g = &mut *ptr::addr_of_mut!(GPU);
        if g.active_handle == buf.handle {
            let _ = set_scanout(0, 0, 0);
            g.active_handle = 0;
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

fn ioctl_dirtyfb(pml4: u64, arg: u64) -> i64 {
    let d: DrmModeFbDirtyCmd = match unsafe { read_struct(pml4, arg) } {
        Ok(d) => d,
        Err(e) => return e as i64,
    };
    if d.flags != 0 {
        return EINVAL as i64;
    }
    let index = match unsafe { find_buffer(d.fb_id) } {
        Some(i) => i,
        None => return ENOENT as i64,
    };
    match unsafe { commit_buffer(index) } {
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
                g.active_handle = 0;
            }
            return match r {
                Ok(()) => 0,
                Err(e) => e as i64,
            };
        }
        let index = match find_buffer(c.fb_id) {
            Some(i) => i,
            None => return ENOENT as i64,
        };
        match commit_buffer(index) {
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
    if f.crtc_id != CRTC_ID || f.flags & (DRM_MODE_PAGE_FLIP_EVENT | DRM_MODE_PAGE_FLIP_ASYNC) != 0 {
        return EINVAL as i64;
    }
    let index = match unsafe { find_buffer(f.fb_id) } {
        Some(i) => i,
        None => return ENOENT as i64,
    };
    match unsafe { commit_buffer(index) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

fn ioctl(enabled: u8, cmd: u32, arg: u64, pml4: u64) -> i64 {
    if enabled == 0 {
        return ENOTTY as i64;
    }
    let dir = (cmd >> 30) & 3;
    let typ = (cmd >> 8) & 0xff;
    if dir != 3 || typ != DRM_IOCTL_BASE as u32 {
        return ENOTTY as i64;
    }
    let nr = (cmd & 0xff) as u8;
    match nr {
        DRM_IOCTL_VERSION => ioctl_version(pml4, arg),
        DRM_IOCTL_GET_CAP => ioctl_get_cap(pml4, arg),
        DRM_IOCTL_MODE_GETRESOURCES => ioctl_getresources(pml4, arg),
        DRM_IOCTL_MODE_GETCRTC => ioctl_getcrtc(pml4, arg),
        DRM_IOCTL_MODE_SETCRTC => ioctl_setcrtc(pml4, arg),
        DRM_IOCTL_MODE_GETENCODER => ioctl_getencoder(pml4, arg),
        DRM_IOCTL_MODE_GETCONNECTOR => ioctl_getconnector(pml4, arg),
        DRM_IOCTL_MODE_PAGE_FLIP => ioctl_page_flip(pml4, arg),
        DRM_IOCTL_MODE_DIRTYFB => ioctl_dirtyfb(pml4, arg),
        DRM_IOCTL_MODE_CREATE_DUMB => ioctl_create_dumb(pml4, arg),
        DRM_IOCTL_MODE_MAP_DUMB => ioctl_map_dumb(pml4, arg),
        DRM_IOCTL_MODE_DESTROY_DUMB => ioctl_destroy_dumb(pml4, arg),
        _ => ENOTTY as i64,
    }
}

/// Entry point from the Linux ABI device ioctl path.
pub fn ioctl_dev(_dev_id: u8, cmd: u32, arg: u64, pml4: u64) -> i64 {
    if !present() {
        return ENODEV as i64;
    }
    let _g = DRM_LOCK.lock();
    ioctl(1, cmd, arg, pml4)
}

/// Map one dumb buffer into `pml4` at `va`.  Returns 0 or a Linux errno.
///
/// The `off` argument is the synthetic token returned by MAP_DUMB; it must
/// match a live buffer owned by the calling thread group.  Only page-aligned
/// MAP_SHARED mappings of at most the rounded buffer size are accepted.
pub unsafe fn mmap(pml4: u64, _dev_id: u8, va: u64, len: u64, off: u64, writable: bool) -> i64 {
    if !present() {
        return ENODEV as i64;
    }
    if len == 0 || len & 0xfff != 0 || va & 0xfff != 0 {
        return EINVAL as i64;
    }
    let _g = DRM_LOCK.lock();
    let bufs = &mut *ptr::addr_of_mut!(BUFFERS);
    let mut found = None;
    for (i, b) in bufs.iter().enumerate() {
        if !b.used || b.owner != owner() {
            continue;
        }
        let base = DUMB_OFFSET_BASE + i as u64 * DUMB_OFFSET_STRIDE;
        if off == base {
            found = Some(i);
            break;
        }
    }
    let Some(index) = found else {
        return EINVAL as i64;
    };
    let buf = bufs[index];
    let map_bytes = (buf.pages as u64) * 4096;
    if len > map_bytes {
        return EINVAL as i64;
    }
    let maps = &mut *ptr::addr_of_mut!(MAPPINGS);
    let Some(mslot) = maps.iter().position(|m| !m.used) else {
        return ENOMEM as i64;
    };

    let flags = vmm::PRESENT
        | vmm::USER
        | vmm::NX
        | vmm::SHARED
        | if writable { vmm::WRITE } else { 0 };
    let pages = (len / 4096) as usize;
    let mut mapped = 0usize;
    while mapped < pages {
        let dest = va + mapped as u64 * 4096;
        let pa = buf.pa + mapped as u64 * 4096;
        if !vmm::map_page(pml4, dest, pa, flags, || pmm::alloc_zeroed_page()) {
            let mut undo = 0usize;
            while undo < mapped {
                vmm::unmap_page(pml4, va + undo as u64 * 4096);
                undo += 1;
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
        slot: index as u8,
    };
    va as i64
}

/// Track shared dumb-buffer mappings copied by a Linux fork.  Without this a
/// parent `DESTROY_DUMB` would free pages still mapped in the child; with it
/// the parent gets `EBUSY` until the child exits and drops the record.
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
                        maps[j] = Mapping::empty();
                    }
                }
                return false;
            };
            maps[slot] = Mapping {
                used: true,
                pml4: dst,
                va: m.va,
                len: m.len,
                slot: m.slot,
            };
            added[slot] = true;
        }
    }
    true
}

/// Drop mapping records when a Linux address space is torn down.  Pages stay
/// owned by the DRM buffer (a leaked handle must never become a dangling PTE).
pub fn release_pml4(pml4: u64) {
    if !present() {
        return;
    }
    let _g = DRM_LOCK.lock();
    unsafe {
        let maps = &mut *ptr::addr_of_mut!(MAPPINGS);
        for m in maps.iter_mut() {
            if m.used && m.pml4 == pml4 {
                m.used = false;
            }
        }
    }
}
