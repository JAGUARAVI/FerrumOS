//! Bound KMS client for the FerrumOS virtio-gpu DRM driver.
//!
//! Raw Linux DRM UAPI ioctls only: VERSION/GET_CAP/GETRESOURCES/GETCONNECTOR/
//! GETCRTC/SETCRTC/CREATE_DUMB/MAP_DUMB/DIRTYFB/DESTROY_DUMB.  There is no
//! libdrm, GBM, EGL, GL, Vulkan, dmabuf, fence or page-flip event handling.
//! The scanout is one CPU-written XRGB8888 dumb buffer at the connector mode.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use core::ffi::c_int;

pub const FORMAT_XRGB8888: u32 = 1;
/// DRM fourcc for the only format the kernel accepts in `ADDFB2`.
pub const DRM_FOURCC_XRGB8888: u32 = 0x3432_5258;
pub const DRM_FOURCC_ARGB8888: u32 = 0x3432_5241;
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

const DRM_IOCTL_BASE: u64 = 0x64;
const DRM_IOCTL_VERSION_NR: u64 = 0x00;
const DRM_IOCTL_GEM_CLOSE_NR: u64 = 0x09;
const DRM_IOCTL_GET_CAP_NR: u64 = 0x0c;
const DRM_IOCTL_PRIME_FD_TO_HANDLE_NR: u64 = 0x2e;
const DRM_IOCTL_MODE_GETRESOURCES_NR: u64 = 0xa0;
const DRM_IOCTL_MODE_SETCRTC_NR: u64 = 0xa2;
const DRM_IOCTL_MODE_PAGE_FLIP_NR: u64 = 0xb0;
const DRM_MODE_PAGE_FLIP_EVENT: u32 = 0x01;
pub const EVENT_BYTES: usize = 32;
/// `DRM_EVENT_FLIP_COMPLETE`: the flip's backing transfer finished.
pub const EVENT_FLIP_COMPLETE: u32 = 2;
const DRM_IOCTL_MODE_GETCONNECTOR_NR: u64 = 0xa7;
const DRM_IOCTL_MODE_RMFB_NR: u64 = 0xaf;
const DRM_IOCTL_MODE_DIRTYFB_NR: u64 = 0xb1;
const DRM_IOCTL_MODE_CREATE_DUMB_NR: u64 = 0xb2;
const DRM_IOCTL_MODE_MAP_DUMB_NR: u64 = 0xb3;
const DRM_IOCTL_MODE_DESTROY_DUMB_NR: u64 = 0xb4;
const DRM_IOCTL_MODE_ADDFB2_NR: u64 = 0xb8;
const DRM_IOCTL_VIRTGPU_RESOURCE_INFO_NR: u64 = 0x45;

const DRM_CAP_DUMB_BUFFER: u64 = 1;
const DRM_MODE_CONNECTED: u32 = 1;
const DRM_MODE_TYPE_PREFERRED: u32 = 1 << 3;
const DRM_MODE_TYPE_DRIVER: u32 = 1 << 6;

use crate::sys::{O_CLOEXEC, O_RDWR, PROT_READ, PROT_WRITE};

const fn iowr(nr: u64, size: usize) -> u64 {
    (3u64 << 30) | ((size as u64) << 16) | (DRM_IOCTL_BASE << 8) | nr
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct DrmModeModeinfo {
    pub clock: u32,
    pub hdisplay: u16,
    pub hsync_start: u16,
    pub hsync_end: u16,
    pub htotal: u16,
    pub hskew: u16,
    pub vdisplay: u16,
    pub vsync_start: u16,
    pub vsync_end: u16,
    pub vtotal: u16,
    pub vscan: u16,
    pub vrefresh: u32,
    pub flags: u32,
    pub type_: u32,
    pub name: [u8; 32],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DrmVersion {
    major: c_int,
    minor: c_int,
    patchlevel: c_int,
    name_len: usize,
    name: *mut u8,
    date_len: usize,
    date: *mut u8,
    desc_len: usize,
    desc: *mut u8,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DrmGetCap {
    capability: u64,
    value: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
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
#[derive(Clone, Copy, Default)]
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
#[derive(Clone, Copy, Default)]
struct DrmModeCrtc {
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
#[derive(Clone, Copy, Default)]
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
#[derive(Clone, Copy, Default)]
struct DrmModeCrtcPageFlip {
    crtc_id: u32,
    fb_id: u32,
    flags: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DrmModeMapDumb {
    handle: u32,
    pad: u32,
    offset: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DrmModeDestroyDumb {
    handle: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DrmModeFbDirtyCmd {
    fb_id: u32,
    flags: u32,
    color: u32,
    num_clips: u32,
    clips_ptr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DrmPrimeHandle {
    handle: u32,
    flags: u32,
    fd: c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DrmGemClose {
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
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

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DrmVirtgpuResourceInfo {
    bo_handle: u32,
    res_handle: u32,
    size: u32,
    blob_mem: u32,
}

/// A dma-buf imported through card0 and registered as a KMS framebuffer.
#[derive(Clone, Copy)]
pub struct ImportedFb {
    pub handle: u32,
    pub fb_id: u32,
    pub res_id: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
}

fn e_str(e: c_int) -> String {
    crate::sys::errno_str(e).to_string()
}

fn xioctl<T>(fd: c_int, nr: u64, arg: &mut T) -> Result<(), String> {
    let cmd = iowr(nr, core::mem::size_of::<T>());
    match crate::sys::ioctl(fd, cmd, arg as *mut T as usize) {
        Ok(_) => Ok(()),
        Err(e) => Err(e_str(e)),
    }
}

pub struct Kms {
    pub fd: c_int,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub fb_id: u32,
    pub mode: DrmModeModeinfo,
    pub crtc_id: u32,
    pub connector_id: u32,
    pub encoder_id: u32,
    map: *mut u8,
    map_len: usize,
}

impl Kms {
    /// `Ok(None)` means `/dev/dri/card0` is absent (no virtio-gpu).
    pub fn open() -> Result<Option<Kms>, String> {
        // Non-blocking: the compositor polls this descriptor for flip-complete
        // events and must never be parked inside read(2).  DRM ioctls are
        // unaffected by O_NONBLOCK.
        let fd = match crate::sys::open(b"/dev/dri/card0", O_RDWR | O_CLOEXEC | crate::sys::O_NONBLOCK) {
            Ok(fd) => fd,
            Err(e) if crate::sys::is_missing_error(e) => return Ok(None),
            Err(e) => return Err(format!("open /dev/dri/card0: {}", e_str(e))),
        };
        match unsafe { Kms::init(fd) } {
            Ok(k) => Ok(Some(k)),
            Err(e) => {
                crate::sys::close(fd);
                Err(e)
            }
        }
    }

    unsafe fn init(fd: c_int) -> Result<Kms, String> {
        let mut name = [0u8; 64];
        let mut date = [0u8; 32];
        let mut desc = [0u8; 64];
        let mut ver = DrmVersion {
            name_len: name.len(),
            name: name.as_mut_ptr(),
            date_len: date.len(),
            date: date.as_mut_ptr(),
            desc_len: desc.len(),
            desc: desc.as_mut_ptr(),
            ..Default::default()
        };
        xioctl(fd, DRM_IOCTL_VERSION_NR, &mut ver)?;

        let mut cap = DrmGetCap { capability: DRM_CAP_DUMB_BUFFER, value: 0 };
        xioctl(fd, DRM_IOCTL_GET_CAP_NR, &mut cap)?;
        if cap.value != 1 {
            return Err("DRM_CAP_DUMB_BUFFER is not supported".into());
        }

        let mut res = DrmModeCardRes::default();
        xioctl(fd, DRM_IOCTL_MODE_GETRESOURCES_NR, &mut res)?;
        if res.count_crtcs == 0 || res.count_connectors == 0 {
            return Err("KMS has no CRTC or connector".into());
        }
        let mut crtcs = vec![0u32; res.count_crtcs.min(16) as usize];
        let mut conns = vec![0u32; res.count_connectors.min(16) as usize];
        let mut encs = vec![0u32; res.count_encoders.min(16) as usize];
        let mut fbs = vec![0u32; res.count_fbs.min(16) as usize];
        res.crtc_id_ptr = crtcs.as_mut_ptr() as u64;
        res.connector_id_ptr = conns.as_mut_ptr() as u64;
        res.encoder_id_ptr = encs.as_mut_ptr() as u64;
        res.fb_id_ptr = fbs.as_mut_ptr() as u64;
        res.count_crtcs = crtcs.len() as u32;
        res.count_connectors = conns.len() as u32;
        res.count_encoders = encs.len() as u32;
        res.count_fbs = fbs.len() as u32;
        xioctl(fd, DRM_IOCTL_MODE_GETRESOURCES_NR, &mut res)?;

        // Pick the first connected connector and its preferred (or first) mode.
        let mut chosen: Option<(u32, DrmModeModeinfo, u32)> = None;
        for &cid in conns.iter().take(res.count_connectors as usize) {
            let mut c = DrmModeGetConnector {
                connector_id: cid,
                ..Default::default()
            };
            if xioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR_NR, &mut c).is_err() {
                continue;
            }
            if c.connection != DRM_MODE_CONNECTED || c.count_modes == 0 {
                continue;
            }
            let mut modes = vec![DrmModeModeinfo::default(); c.count_modes.min(16) as usize];
            let mut enc = vec![0u32; c.count_encoders.min(16) as usize];
            c.modes_ptr = modes.as_mut_ptr() as u64;
            c.count_modes = modes.len() as u32;
            c.encoders_ptr = enc.as_mut_ptr() as u64;
            c.count_encoders = enc.len() as u32;
            if xioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR_NR, &mut c).is_err() {
                continue;
            }
            let mut best = modes[0];
            for m in &modes {
                if m.type_ & DRM_MODE_TYPE_PREFERRED != 0 {
                    best = *m;
                    break;
                }
                if best.type_ & DRM_MODE_TYPE_DRIVER == 0 && m.type_ & DRM_MODE_TYPE_DRIVER != 0 {
                    best = *m;
                }
            }
            let eid = if c.encoder_id != 0 {
                c.encoder_id
            } else {
                enc.first().copied().unwrap_or(0)
            };
            chosen = Some((cid, best, eid));
            break;
        }
        let (connector_id, mode, encoder_id) =
            chosen.ok_or_else(|| "no connected KMS connector/mod".to_string())?;
        if mode.hdisplay == 0 || mode.vdisplay == 0 {
            return Err("connector mode has zero dimensions".into());
        }
        let crtc_id = crtcs[0];

        let mut dumb = DrmModeCreateDumb {
            width: mode.hdisplay as u32,
            height: mode.vdisplay as u32,
            bpp: 32,
            flags: 0,
            ..Default::default()
        };
        xioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB_NR, &mut dumb)?;
        if dumb.handle == 0 || dumb.pitch < dumb.width * 4 {
            return Err("CREATE_DUMB returned bad geometry".into());
        }
        let mut map = DrmModeMapDumb { handle: dumb.handle, pad: 0, offset: 0 };
        xioctl(fd, DRM_IOCTL_MODE_MAP_DUMB_NR, &mut map)?;
        let len = dumb.size as usize;
        let ptr = match crate::sys::mmap_shared(
            fd,
            len,
            PROT_READ | PROT_WRITE,
            map.offset,
        ) {
            Ok(p) => p,
            Err(e) => return Err(format!("mmap dumb buffer: {}", e_str(e))),
        };

        let kms = Kms {
            fd,
            width: mode.hdisplay as u32,
            height: mode.vdisplay as u32,
            pitch: dumb.pitch,
            fb_id: dumb.handle,
            mode,
            crtc_id,
            connector_id,
            encoder_id,
            map: ptr,
            map_len: len,
        };
        // Bind scanout with the connector mode.  DIRTYFB below also transfers
        // and flushes the initial (black) buffer.
        kms.set_crtc()?;
        kms.dirty()?;
        Ok(kms)
    }

    unsafe fn set_crtc_fb(&self, fb_id: u32) -> Result<(), String> {
        let mut c = DrmModeCrtc {
            crtc_id: self.crtc_id,
            fb_id,
            mode: self.mode,
            mode_valid: 1,
            ..Default::default()
        };
        xioctl(self.fd, DRM_IOCTL_MODE_SETCRTC_NR, &mut c)
    }

    fn set_crtc(&self) -> Result<(), String> {
        unsafe { self.set_crtc_fb(self.fb_id) }
    }

    pub fn dirty_fb(&self, fb_id: u32) -> Result<(), String> {
        let mut d = DrmModeFbDirtyCmd {
            fb_id,
            flags: 0,
            color: 0,
            num_clips: 0,
            clips_ptr: 0,
        };
        xioctl(self.fd, DRM_IOCTL_MODE_DIRTYFB_NR, &mut d)
    }

    /// Present the compositor's dumb buffer with a real page flip that asks
    /// the kernel for a completion event.  This is the frame clock's source:
    /// the flip returns immediately and the event arrives on the DRM fd when
    /// the transfer/flush has completed.
    pub fn page_flip_event(&self) -> Result<(), String> {
        let mut f = DrmModeCrtcPageFlip {
            crtc_id: self.crtc_id,
            fb_id: self.fb_id,
            flags: DRM_MODE_PAGE_FLIP_EVENT,
            reserved: 0,
        };
        xioctl(self.fd, DRM_IOCTL_MODE_PAGE_FLIP_NR, &mut f)
    }

    /// Non-blocking read of pending `drm_event_vblank` records.  Returns the
    /// number of bytes copied; `0` means no event is queued.
    pub fn read_events(&self, out: &mut [u8]) -> usize {
        match crate::sys::read(self.fd, out) {
            Ok(n) => n,
            Err(_) => 0,
        }
    }

    pub fn dirty(&self) -> Result<(), String> {
        self.dirty_fb(self.fb_id)
    }

    /// Import a dma-buf fd as a compositor-owned GEM handle and register it
    /// as a KMS framebuffer.  The handle and framebuffer hold their own
    /// references, so the caller may close its fd after this returns.
    pub fn import_dmabuf(
        &self,
        fd: c_int,
        width: u32,
        height: u32,
        stride: u32,
        format: u32,
    ) -> Result<ImportedFb, String> {
        if fd < 0 || width == 0 || height == 0 || stride < width * 4 {
            return Err("dmabuf geometry".into());
        }
        let mut p = DrmPrimeHandle { handle: 0, flags: 0, fd };
        xioctl(self.fd, DRM_IOCTL_PRIME_FD_TO_HANDLE_NR, &mut p)?;
        if p.handle == 0 {
            return Err("PRIME_FD_TO_HANDLE returned handle 0".into());
        }
        let handle = p.handle;
        let mut info = DrmVirtgpuResourceInfo {
            bo_handle: handle,
            ..Default::default()
        };
        // Informational only: a software GEM has no host virgl resource.  The
        // import/scanout path does not require the query to succeed.
        let res_id = if xioctl(self.fd, DRM_IOCTL_VIRTGPU_RESOURCE_INFO_NR, &mut info).is_ok() {
            info.res_handle
        } else {
            0
        };
        // A buffer without a live host virgl resource cannot be scanned out
        // without first creating one from guest pages, which is the CPU copy
        // this path exists to avoid.  Let the caller fall back instead.
        if res_id == 0 {
            self.release_handle(handle);
            return Err("dmabuf has no host virgl resource".into());
        }
        let mut f = DrmModeFbCmd2 {
            width,
            height,
            pixel_format: format,
            flags: 0,
            handles: [handle, 0, 0, 0],
            pitches: [stride, 0, 0, 0],
            offsets: [0; 4],
            modifier: [DRM_FORMAT_MOD_LINEAR; 4],
            ..Default::default()
        };
        if let Err(e) = xioctl(self.fd, DRM_IOCTL_MODE_ADDFB2_NR, &mut f) {
            self.release_handle(handle);
            return Err(format!("ADDFB2 imported dmabuf: {}", e));
        }
        Ok(ImportedFb {
            handle,
            fb_id: f.fb_id,
            res_id,
            width,
            height,
            stride,
        })
    }

    pub fn bind_imported(&self, fb: &ImportedFb) -> Result<(), String> {
        // SETCRTC itself transfers/flushes the target and binds scanout 0.
        unsafe { self.set_crtc_fb(fb.fb_id) }
    }

    pub fn refresh_imported(&self, fb: &ImportedFb) -> Result<(), String> {
        self.dirty_fb(fb.fb_id)
    }

    pub fn restore_compositor(&self) -> Result<(), String> {
        unsafe { self.set_crtc_fb(self.fb_id) }
    }

    /// Drop the KMS framebuffer and GEM handle created by `import_dmabuf`.
    pub fn release_imported(&self, fb: &ImportedFb) {
        let mut rm: u32 = fb.fb_id;
        let _ = xioctl(self.fd, DRM_IOCTL_MODE_RMFB_NR, &mut rm);
        self.release_handle(fb.handle);
    }

    fn release_handle(&self, handle: u32) {
        let mut g = DrmGemClose { handle, pad: 0 };
        let _ = xioctl(self.fd, DRM_IOCTL_GEM_CLOSE_NR, &mut g);
    }

    /// Raw scanout bytes; caller must respect `pitch`.
    pub fn pixels(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.map, self.map_len) }
    }

    /// Log the connector/encoder/CRTC the mode was bound to.
    ///
    /// The compositor's `Scanout` wrapper hides the KMS fields, so the
    /// hardware identity is emitted here where they are still in scope.
    pub fn log_ids(&self) {
        crate::logline!(
            "WAYLAND-DRM ids connector={} encoder={} crtc={}",
            self.connector_id,
            self.encoder_id,
            self.crtc_id
        );
    }
}

impl Drop for Kms {
    fn drop(&mut self) {
        crate::sys::munmap(self.map, self.map_len);
        let mut d = DrmModeDestroyDumb { handle: self.fb_id };
        let _ = crate::sys::ioctl(
            self.fd,
            iowr(
                DRM_IOCTL_MODE_DESTROY_DUMB_NR,
                core::mem::size_of::<DrmModeDestroyDumb>(),
            ),
            &mut d as *mut DrmModeDestroyDumb as usize,
        );
        crate::sys::close(self.fd);
    }
}

/// Scanout backed by the kernel's boot framebuffer (`SYS_FB_INFO`/`SYS_FB_MAP`).
///
/// The firmware (VBE on BIOS, GOP on UEFI) leaves a linear 32-bit framebuffer
/// that the text console already draws into.  On a machine with no DRM device
/// -- the default `make run` command line, most physical hardware without a
/// virtio-gpu, and every pre-KMS setup -- that buffer is the only display the
/// compositor can reach.  Presenting into it is what turns `gui` from a
/// headless log into a visible desktop; the console is quiesced by `SYS_GUI`
/// while the GUI owns the pixels.
pub struct FbScanout {
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    map: *mut u8,
    map_len: usize,
}

impl FbScanout {
    /// `Ok(None)` means the kernel exposes no usable 32-bit framebuffer.
    pub fn open() -> Result<Option<FbScanout>, String> {
        let Some((base, width, height, pitch, bpp, rm, gm, bm)) = crate::sys::kernel_fb() else {
            return Ok(None);
        };
        if base == 0 || width == 0 || height == 0 || bpp != 32 {
            return Ok(None);
        }
        if pitch < width * 4 {
            return Ok(None);
        }
        // The compositor composites in native-endian XRGB8888, exactly like the
        // DRM dumb buffer.  A framebuffer whose masks are not the canonical
        // 0xff0000/0xff00/0xff order would render with swapped channels, so
        // reject it rather than paint wrong colours.
        if rm != 0x00ff_0000 || gm != 0x0000_ff00 || bm != 0x0000_00ff {
            return Ok(None);
        }
        let len = pitch as usize * height as usize;
        Ok(Some(FbScanout {
            width,
            height,
            pitch,
            map: base as *mut u8,
            map_len: len,
        }))
    }

    /// Raw scanout bytes; caller must respect `pitch`.
    pub fn pixels(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.map, self.map_len) }
    }

    /// Nothing to flush: the framebuffer is uncached MMIO that the display
    /// engine scans out continuously.  The call exists so present code is the
    /// same for both backends.
    pub fn dirty(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Scanout backed by an ordinary heap buffer.
///
/// This is the host-side development/test backend: it lets the same protocol
/// and composite code run on a workstation without touching the host DRM
/// master, and a caller can serialize the pixels to a PPM.  The shipped guest
/// paths use KMS or the firmware framebuffer.
pub struct MemScanout {
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    data: alloc::vec::Vec<u8>,
}

impl MemScanout {
    pub fn new(width: u32, height: u32) -> MemScanout {
        let pitch = width.saturating_mul(4);
        MemScanout {
            width,
            height,
            pitch,
            data: vec![0u8; pitch as usize * height as usize],
        }
    }

    pub fn pixels(&mut self) -> &mut [u8] {
        &mut self.data
    }

    pub fn dirty(&self) -> Result<(), String> {
        Ok(())
    }
}

/// The compositor's display: a real KMS card when one exists, otherwise the
/// firmware framebuffer.  `Option` remains the last resort (truly headless
/// boot, where the compositor still serves clients and logs its commits).
pub enum Scanout {
    Kms(Kms),
    Fb(FbScanout),
    Mem(MemScanout),
}

impl Scanout {
    /// Open the best available scanout.  DRM wins because it owns modesetting
    /// and page flips; the firmware framebuffer is the fallback that makes the
    /// shipped no-virtio-gpu boot visible.
    pub fn open() -> Result<(Option<Scanout>, &'static str), String> {
        match Kms::open()? {
            Some(k) => Ok((Some(Scanout::Kms(k)), "drm")),
            None => match FbScanout::open()? {
                Some(f) => Ok((Some(Scanout::Fb(f)), "fb")),
                None => Ok((None, "none")),
            },
        }
    }

    /// Heap-backed scanout for host-side protocol tests (never selected by
    /// `open`; the Linux frontend asks for it explicitly with `--headless`).
    pub fn open_memory(width: u32, height: u32) -> Scanout {
        Scanout::Mem(MemScanout::new(width, height))
    }

    /// Force the firmware framebuffer even when a KMS card exists.
    ///
    /// The GL test boots carry a `virtio-gpu-gl-pci` render node for virgl
    /// 3D while QEMU's `egl-headless` backend cannot screendump a GL-texture
    /// scanout.  Presenting through the firmware framebuffer keeps the
    /// nested-session pixels capturable by QMP; the renderer is unrelated to
    /// this presentation choice and the compositor still logs
    /// `WAYLAND-FBSCANOUT`, never `WAYLAND-DRM`.
    pub fn open_firmware() -> Result<(Option<Scanout>, &'static str), String> {
        match FbScanout::open()? {
            Some(f) => Ok((Some(Scanout::Fb(f)), "fb")),
            None => Ok((None, "none")),
        }
    }

    /// `--fb` is a preference, not an instruction to go headless.  A
    /// virtio-gpu-gl guest has both a render node and an emulated VGA
    /// framebuffer, but a 2D `virtio-gpu-pci` guest has no linear
    /// framebuffer.  Falling back to KMS keeps the latter's greeter and
    /// sessions visible instead of silently selecting headless scanout.
    pub fn open_fb_preferred() -> Result<(Option<Scanout>, &'static str), String> {
        match FbScanout::open()? {
            Some(f) => Ok((Some(Scanout::Fb(f)), "fb")),
            None => Self::open(),
        }
    }

    pub fn width(&self) -> u32 {
        match self {
            Scanout::Kms(k) => k.width,
            Scanout::Fb(f) => f.width,
            Scanout::Mem(m) => m.width,
        }
    }

    pub fn height(&self) -> u32 {
        match self {
            Scanout::Kms(k) => k.height,
            Scanout::Fb(f) => f.height,
            Scanout::Mem(m) => m.height,
        }
    }

    pub fn pitch(&self) -> u32 {
        match self {
            Scanout::Kms(k) => k.pitch,
            Scanout::Fb(f) => f.pitch,
            Scanout::Mem(m) => m.pitch,
        }
    }

    pub fn pixels(&mut self) -> &mut [u8] {
        match self {
            Scanout::Kms(k) => k.pixels(),
            Scanout::Fb(f) => f.pixels(),
            Scanout::Mem(m) => m.pixels(),
        }
    }

    pub fn dirty(&self) -> Result<(), String> {
        match self {
            Scanout::Kms(k) => k.dirty(),
            Scanout::Fb(f) => f.dirty(),
            Scanout::Mem(m) => m.dirty(),
        }
    }

    /// Present via a page flip that requests a completion event, when the
    /// scanout is a KMS card.  Other backends keep the synchronous path.
    pub fn request_flip_event(&mut self) -> Result<(), String> {
        match self {
            Scanout::Kms(k) => k.page_flip_event(),
            _ => Ok(()),
        }
    }

    /// Drain queued flip-complete events (KMS only).
    pub fn read_events(&mut self, out: &mut [u8]) -> usize {
        match self {
            Scanout::Kms(k) => k.read_events(out),
            _ => 0,
        }
    }

    pub fn backend(&self) -> &'static str {
        match self {
            Scanout::Kms(_) => "drm",
            Scanout::Fb(_) => "fb",
            Scanout::Mem(_) => "mem",
        }
    }

    /// The underlying DRM render/card descriptor (0 for non-KMS backends).
    pub fn fd(&self) -> c_int {
        match self {
            Scanout::Kms(k) => k.fd,
            _ => -1,
        }
    }

    /// Log the KMS connector/encoder/CRTC identity (no-op for the firmware
    /// framebuffer, which has no such ids).
    pub fn log_ids(&self) {
        if let Scanout::Kms(k) = self {
            k.log_ids();
        }
    }
}
