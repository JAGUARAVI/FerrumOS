//! Bound KMS client for the FerrumOS virtio-gpu DRM driver.
//!
//! Raw Linux DRM UAPI ioctls only: VERSION/GET_CAP/GETRESOURCES/GETCONNECTOR/
//! GETCRTC/SETCRTC/CREATE_DUMB/MAP_DUMB/DIRTYFB/DESTROY_DUMB.  There is no
//! libdrm, GBM, EGL, GL, Vulkan, dmabuf, fence or page-flip event handling.
//! The scanout is one CPU-written XRGB8888 dumb buffer at the connector mode.

use std::os::raw::{c_int, c_void};

pub const FORMAT_XRGB8888: u32 = 1;

const DRM_IOCTL_BASE: u64 = 0x64;
const DRM_IOCTL_VERSION_NR: u64 = 0x00;
const DRM_IOCTL_GET_CAP_NR: u64 = 0x0c;
const DRM_IOCTL_MODE_GETRESOURCES_NR: u64 = 0xa0;
const DRM_IOCTL_MODE_SETCRTC_NR: u64 = 0xa2;
const DRM_IOCTL_MODE_GETCONNECTOR_NR: u64 = 0xa7;
const DRM_IOCTL_MODE_DIRTYFB_NR: u64 = 0xb1;
const DRM_IOCTL_MODE_CREATE_DUMB_NR: u64 = 0xb2;
const DRM_IOCTL_MODE_MAP_DUMB_NR: u64 = 0xb3;
const DRM_IOCTL_MODE_DESTROY_DUMB_NR: u64 = 0xb4;

const DRM_CAP_DUMB_BUFFER: u64 = 1;
const DRM_MODE_CONNECTED: u32 = 1;
const DRM_MODE_TYPE_PREFERRED: u32 = 1 << 3;
const DRM_MODE_TYPE_DRIVER: u32 = 1 << 6;

const O_RDWR: c_int = 2;
const O_CLOEXEC: c_int = 0o2000000;
const PROT_READ: c_int = 1;
const PROT_WRITE: c_int = 2;
const MAP_SHARED: c_int = 1;
const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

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

extern "C" {
    #[link_name = "open"]
    fn c_open(path: *const i8, flags: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn ioctl(fd: c_int, request: u64, ...) -> c_int;
    fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        off: i64,
    ) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> c_int;
    fn __errno_location() -> *mut c_int;
}

fn errno() -> c_int {
    unsafe { *__errno_location() }
}

fn e_str(e: c_int) -> String {
    match e {
        2 => "ENOENT".into(),
        13 => "EACCES".into(),
        19 => "ENODEV".into(),
        22 => "EINVAL".into(),
        25 => "ENOTTY".into(),
        _ => format!("errno {}", e),
    }
}

fn xioctl<T>(fd: c_int, nr: u64, arg: &mut T) -> Result<(), String> {
    let cmd = iowr(nr, std::mem::size_of::<T>());
    let r = unsafe { ioctl(fd, cmd, arg as *mut T) };
    if r < 0 {
        Err(e_str(errno()))
    } else {
        Ok(())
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
        let path = b"/dev/dri/card0\0";
        let fd = unsafe { c_open(path.as_ptr() as *const i8, O_RDWR | O_CLOEXEC) };
        if fd < 0 {
            let e = errno();
            if e == 2 || e == 19 {
                return Ok(None);
            }
            return Err(format!("open /dev/dri/card0: {}", e_str(e)));
        }
        match unsafe { Kms::init(fd) } {
            Ok(k) => Ok(Some(k)),
            Err(e) => {
                unsafe {
                    close(fd);
                }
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
        let ptr = mmap(
            std::ptr::null_mut(),
            len,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            fd,
            map.offset as i64,
        );
        if ptr == MAP_FAILED {
            return Err(format!("mmap dumb buffer: {}", e_str(errno())));
        }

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
            map: ptr as *mut u8,
            map_len: len,
        };
        // Bind scanout with the connector mode.  DIRTYFB below also transfers
        // and flushes the initial (black) buffer.
        kms.set_crtc()?;
        kms.dirty()?;
        Ok(kms)
    }

    unsafe fn set_crtc(&self) -> Result<(), String> {
        let mut c = DrmModeCrtc {
            crtc_id: self.crtc_id,
            fb_id: self.fb_id,
            mode: self.mode,
            mode_valid: 1,
            ..Default::default()
        };
        xioctl(self.fd, DRM_IOCTL_MODE_SETCRTC_NR, &mut c)
    }

    pub fn dirty(&self) -> Result<(), String> {
        let mut d = DrmModeFbDirtyCmd {
            fb_id: self.fb_id,
            flags: 0,
            color: 0,
            num_clips: 0,
            clips_ptr: 0,
        };
        xioctl(self.fd, DRM_IOCTL_MODE_DIRTYFB_NR, &mut d)
    }

    /// Raw scanout bytes; caller must respect `pitch`.
    pub fn pixels(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.map, self.map_len) }
    }
}

impl Drop for Kms {
    fn drop(&mut self) {
        unsafe {
            munmap(self.map as *mut c_void, self.map_len);
            let mut d = DrmModeDestroyDumb { handle: self.fb_id };
            let _ = ioctl(
                self.fd,
                iowr(DRM_IOCTL_MODE_DESTROY_DUMB_NR, std::mem::size_of::<DrmModeDestroyDumb>()),
                &mut d as *mut DrmModeDestroyDumb,
            );
            close(self.fd);
        }
    }
}
