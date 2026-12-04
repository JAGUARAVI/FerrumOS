// drm_topo: machine-readable DRM/KMS/PCI topology dump for the GPU staging gates.
//
// This is a native-ABI diagnostic, built and injected by tests/gpu/gpu_stack_test.py;
// it is deliberately not part of the shipped initrd.  It only uses the Linux
// DRM UAPI ioctls the FerrumOS kernel implements (VERSION, GET_UNIQUE,
// GET_CAP, GETRESOURCES, GETCONNECTOR, GETENCODER, GETCRTC, GETPLANERESOURCES,
// GETPLANE) plus plain reads of /sys/class/drm/card0/device/*.
//
// Output is one `DRMTOPO-* key=value` record per line so a host gate can parse
// it without pattern-matching human prose.  Nothing here is vendor-specific:
// on a virtio-gpu it reports virtio_gpu, and on a machine with a real AMD or
// NVIDIA card it would report whatever driver the kernel bound.
#![no_std]
#![no_main]

include!("../../user/userlib.rs");

use core::ffi::c_int;
use core::fmt::Write as _;
use core::alloc::{GlobalAlloc, Layout};

// A tiny bump allocator over `SYS_MMAP`.  This is a short-lived diagnostic;
// the process exit releases every mapping, so dealloc is a no-op.
struct Bump;
static mut HEAP_CUR: usize = 0;
static mut HEAP_END: usize = 0;

unsafe impl GlobalAlloc for Bump {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let align = layout.align().max(8);
        let mut p = (HEAP_CUR + align - 1) & !(align - 1);
        if p.checked_add(layout.size()).map_or(true, |e| e > HEAP_END) {
            let need = layout.size().max(64 * 1024) + align + 4096;
            let len = (need + 4095) & !4095;
            let r = mmap(len, PROT_READ | PROT_WRITE);
            if r <= 0 {
                return core::ptr::null_mut();
            }
            let base = r as usize;
            HEAP_CUR = base;
            HEAP_END = base + len;
            p = (HEAP_CUR + align - 1) & !(align - 1);
        }
        HEAP_CUR = p + layout.size();
        p as *mut u8
    }
    unsafe fn dealloc(&self, _p: *mut u8, _l: Layout) {}
}

#[global_allocator]
static ALLOC: Bump = Bump;

/// Fixed-capacity ASCII string builder; no allocator needed at call sites.
struct Buf<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> Buf<N> {
    const fn new() -> Self {
        Buf { bytes: [0; N], len: 0 }
    }
    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("?")
    }
    fn clear(&mut self) {
        self.len = 0;
    }
}

impl<const N: usize> core::fmt::Write for Buf<N> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for &b in s.as_bytes() {
            if self.len + 1 >= N {
                return Err(core::fmt::Error);
            }
            self.bytes[self.len] = b;
            self.len += 1;
        }
        Ok(())
    }
}

// ---- DRM ioctl encoding ---------------------------------------------------

const DRM_IOCTL_BASE: usize = 0x64;

const fn iowr(nr: usize, size: usize) -> usize {
    (3usize << 30) | (size << 16) | (DRM_IOCTL_BASE << 8) | nr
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
struct DrmUnique {
    unique_len: usize,
    unique: *mut u8,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DrmGetCap {
    capability: u64,
    value: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ModeCardRes {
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
struct ModeModeinfo {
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

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ModeGetConnector {
    connector_id: u32,
    encoder_id: u32,
    connector_type: u32,
    connector_type_id: u32,
    connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    count_modes: u32,
    modes_ptr: u64,
    count_props: u32,
    props_ptr: u64,
    prop_values_ptr: u64,
    count_encoders: u32,
    encoders_ptr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ModeGetEncoder {
    encoder_id: u32,
    encoder_type: u32,
    crtc_id: u32,
    possible_crtcs: u32,
    possible_clones: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ModeGetCrtc {
    crtc_id: u32,
    buffer_id: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    mode_valid: u32,
    mode: ModeModeinfo,
    gamma_size: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ModeGetPlaneRes {
    plane_id_ptr: u64,
    count_planes: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ModeGetPlane {
    plane_id: u32,
    crtc_id: u32,
    fb_id: u32,
    possible_crtcs: u32,
    gamma_size: u32,
    count_format_types: u32,
    format_type_ptr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SetClientCap {
    capability: u64,
    value: u64,
}

// ---- helpers --------------------------------------------------------------

fn xioctl<T>(fd: usize, cmd: usize, arg: &mut T) -> isize {
    ioctl(fd, cmd, arg as *mut T as usize)
}

fn read_text_file(path: &[u8], out: &mut [u8]) -> Option<usize> {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return None;
    }
    let n = read(fd as usize, out);
    close(fd as usize);
    if n < 0 {
        None
    } else {
        Some(n as usize)
    }
}

fn trim(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0
        && (bytes[end - 1] == b'\n' || bytes[end - 1] == b'\r' || bytes[end - 1] == b' ')
    {
        end -= 1;
    }
    &bytes[..end]
}

macro_rules! out {
    ($($tt:tt)*) => {{
        let mut line = Buf::<512>::new();
        let _ = write!(line, $($tt)*);
        write_all(1, line.as_str().as_bytes());
        write_all(1, b"\n");
    }};
}

fn connector_type_name(t: u32) -> &'static str {
    match t {
        0 => "Unknown",
        1 => "VGA",
        2 => "DVI-I",
        3 => "DVI-D",
        4 => "DVI-A",
        5 => "Composite",
        6 => "SVIDEO",
        7 => "LVDS",
        8 => "Component",
        9 => "DIN",
        10 => "DP",
        11 => "HDMI-A",
        12 => "HDMI-B",
        13 => "TV",
        14 => "eDP",
        15 => "Virtual",
        16 => "DSI",
        17 => "DPI",
        18 => "Writeback",
        19 => "SPI",
        20 => "USB",
        _ => "Unknown",
    }
}

/// Fourcc -> 4 printable ASCII characters; non-printable bytes become '?'.
fn fourcc_name(v: u32, out: &mut [u8; 4]) {
    let b = [v as u8, (v >> 8) as u8, (v >> 16) as u8, (v >> 24) as u8];
    for i in 0..4 {
        out[i] = if b[i].is_ascii_graphic() || b[i] == b' ' { b[i] } else { b'?' };
    }
}

fn read_attr(node: &str, name: &str) {
    let mut buf = [0u8; 512];
    let mut full = Buf::<320>::new();
    let _ = write!(full, "{}/{}", node, name);
    match read_text_file(full.as_str().as_bytes(), &mut buf) {
        Some(n) => out!(
            "DRMTOPO-ATTR {}={}",
            name,
            core::str::from_utf8(trim(&buf[..n])).unwrap_or("?")
        ),
        None => out!("DRMTOPO-ATTR {}=<missing>", name),
    }
}

/// "name-<n>" without an allocator.
fn cat2(name: &str, sep: char, n: u32) -> Buf<32> {
    let mut b = Buf::<32>::new();
    let _ = write!(b, "{}{}{}", name, sep, Dec(n as i64));
    b
}

/// Decode a NUL-terminated C string without reading past `NUL_MAX` bytes.
fn decode_str(p: &str) -> &str { p }

/// `argv[index]` as a `&str`, or None when absent or not UTF-8.
fn argv_arg(argv: *const *const u8, argc: usize, index: usize) -> Option<&'static str> {
    if argv.is_null() || index >= argc {
        return None;
    }
    unsafe {
        let p = *argv.add(index);
        if p.is_null() {
            return None;
        }
        let mut len = 0usize;
        while *p.add(len) != 0 && len < 256 {
            len += 1;
        }
        core::str::from_utf8(core::slice::from_raw_parts(p, len)).ok()
    }
}

// ---- main -----------------------------------------------------------------

fn run(argc: usize, argv: *const *const u8) -> i32 {
    let mut path: &str = "/dev/dri/card0";
    if let Some(p) = argv_arg(argv, argc, 1) {
        if !p.is_empty() {
            path = p;
        }
    }
    let fd = open(path.as_bytes(), O_RDWR);
    if fd < 0 {
        out!("DRMTOPO-ERROR open={} result={}", path, Dec(fd as i64));
        return 1;
    }
    let fd = fd as usize;

    let mut name = [0u8; 64];
    let mut date = [0u8; 64];
    let mut desc = [0u8; 160];
    let mut ver = DrmVersion {
        name: name.as_mut_ptr(),
        name_len: name.len(),
        date: date.as_mut_ptr(),
        date_len: date.len(),
        desc: desc.as_mut_ptr(),
        desc_len: desc.len(),
        ..Default::default()
    };
    let r = xioctl(fd, iowr(0x00, core::mem::size_of::<DrmVersion>()), &mut ver);
    if r < 0 {
        out!("DRMTOPO-ERROR VERSION result={}", Dec(r as i64));
        close(fd);
        return 1;
    }
    out!(
        "DRMTOPO-NODE path={} name={} major={} minor={}",
        path,
        core::str::from_utf8(trim(&name)).unwrap_or("?"),
        Dec(ver.major as i64),
        Dec(ver.minor as i64)
    );
    out!(
        "DRMTOPO-DESC {}",
        core::str::from_utf8(trim(&desc)).unwrap_or("?")
    );

    let mut ubuf = [0u8; 64];
    let mut uniq = DrmUnique {
        unique_len: ubuf.len(),
        unique: ubuf.as_mut_ptr(),
    };
    let r = xioctl(fd, iowr(0x01, core::mem::size_of::<DrmUnique>()), &mut uniq);
    if r == 0 {
        out!("DRMTOPO-UNIQUE {}", core::str::from_utf8(trim(&ubuf)).unwrap_or("?"));
    } else {
        out!("DRMTOPO-UNIQUE err={}", Dec(r as i64));
    }

    for (cap, label) in [
        (1u64, "DUMB_BUFFER"),
        (3, "DUMB_PREFERRED_DEPTH"),
        (4, "DUMB_PREFER_SHADOW"),
        (5, "PRIME"),
        (6, "TIMESTAMP_MONOTONIC"),
        (13, "ASYNC_PAGE_FLIP"),
        (16, "ADDFB2_MODIFIERS"),
        (19, "SYNCOBJ"),
        (20, "SYNCOBJ_TIMELINE"),
        (24, "ATOMIC"),
    ] {
        let mut gc = DrmGetCap {
            capability: cap,
            value: 0,
        };
        let r = xioctl(fd, iowr(0x0c, core::mem::size_of::<DrmGetCap>()), &mut gc);
        if r == 0 {
            out!("DRMTOPO-CAP {}={}", label, Dec(gc.value as i64));
        } else {
            out!("DRMTOPO-CAP {} err={}", label, Dec(r as i64));
        }
    }

    let node = decode_str(path).strip_prefix("/dev/dri/").unwrap_or("card0");
    let mut sys = Buf::<128>::new();
    let _ = write!(sys, "/sys/class/drm/{}", node);
    let _ = decode_str;
    read_attr(sys.as_str(), "device/vendor");
    read_attr(sys.as_str(), "device/device");
    read_attr(sys.as_str(), "device/class");
    read_attr(sys.as_str(), "device/revision");
    read_attr(sys.as_str(), "device/subsystem_vendor");
    read_attr(sys.as_str(), "device/subsystem_device");
    read_attr(sys.as_str(), "status");
    out!("DRMTOPO-NODE0={}", node);

    // Universal-plane client cap is accepted by card0 and rejected by the
    // render node; report the result rather than assuming.
    let mut cap = SetClientCap {
        capability: 1,
        value: 1,
    };
    let r = xioctl(fd, iowr(0x0d, core::mem::size_of::<SetClientCap>()), &mut cap);
    out!("DRMTOPO-SETCLIENTCAP universal_planes={}", Dec(r as i64));

    let mut res = ModeCardRes::default();
    let r = xioctl(fd, iowr(0xa0, core::mem::size_of::<ModeCardRes>()), &mut res);
    if r < 0 {
        out!("DRMTOPO-KMS err={}", Dec(r as i64));
        close(fd);
        return 0;
    }
    out!(
        "DRMTOPO-KMS fbs={} crtcs={} connectors={} encoders={} max={}x{}",
        Dec(res.count_fbs as i64),
        Dec(res.count_crtcs as i64),
        Dec(res.count_connectors as i64),
        Dec(res.count_encoders as i64),
        Dec(res.max_width as i64),
        Dec(res.max_height as i64)
    );

    let mut crtcs = [0u32; 8];
    let mut conns = [0u32; 8];
    let mut encs = [0u32; 8];
    let mut fbs = [0u32; 8];
    let mut res2 = ModeCardRes {
        fb_id_ptr: fbs.as_mut_ptr() as u64,
        crtc_id_ptr: crtcs.as_mut_ptr() as u64,
        connector_id_ptr: conns.as_mut_ptr() as u64,
        encoder_id_ptr: encs.as_mut_ptr() as u64,
        count_fbs: fbs.len() as u32,
        count_crtcs: crtcs.len() as u32,
        count_connectors: conns.len() as u32,
        count_encoders: encs.len() as u32,
        ..Default::default()
    };
    let r = xioctl(fd, iowr(0xa0, core::mem::size_of::<ModeCardRes>()), &mut res2);
    if r < 0 {
        out!("DRMTOPO-KMS-LIST err={}", Dec(r as i64));
        close(fd);
        return 0;
    }
    let nc = (res2.count_connectors as usize).min(conns.len());
    for i in 0..nc {
        let id = conns[i];
        let mut modes = [ModeModeinfo::default(); 8];
        let mut conn = ModeGetConnector {
            connector_id: id,
            count_modes: modes.len() as u32,
            modes_ptr: modes.as_mut_ptr() as u64,
            ..Default::default()
        };
        let r = xioctl(fd, iowr(0xa7, core::mem::size_of::<ModeGetConnector>()), &mut conn);
        if r < 0 {
            out!("DRMTOPO-CONNECTOR id={} err={}", Dec(id as i64), Dec(r as i64));
            continue;
        }
        out!(
            "DRMTOPO-CONNECTOR id={} name={} status={} encoder={} modes={} mm={}x{}",
            Dec(id as i64),
            cat2(connector_type_name(conn.connector_type), '-', conn.connector_type_id).as_str(),
            Dec(conn.connection as i64),
            Dec(conn.encoder_id as i64),
            Dec(conn.count_modes as i64),
            Dec(conn.mm_width as i64),
            Dec(conn.mm_height as i64)
        );
        let nm = (conn.count_modes as usize).min(modes.len());
        for m in &modes[..nm] {
            out!(
                "DRMTOPO-MODE {}x{}@{}.{:03} type={} name={}",
                Dec(m.hdisplay as i64),
                Dec(m.vdisplay as i64),
                Dec((m.vrefresh / 1000) as i64),
                Dec((m.vrefresh % 1000) as i64),
                Dec(m.type_ as i64),
                core::str::from_utf8(trim(&m.name)).unwrap_or("?")
            );
        }
        if conn.encoder_id != 0 {
            let mut enc = ModeGetEncoder {
                encoder_id: conn.encoder_id,
                ..Default::default()
            };
            let r = xioctl(fd, iowr(0xa6, core::mem::size_of::<ModeGetEncoder>()), &mut enc);
            if r == 0 {
                out!(
                    "DRMTOPO-ENCODER id={} type={} crtc={} crtcs={}",
                    Dec(enc.encoder_id as i64),
                    Dec(enc.encoder_type as i64),
                    Dec(enc.crtc_id as i64),
                    Dec(enc.possible_crtcs as i64)
                );
            }
        }
    }
    let ncr = (res2.count_crtcs as usize).min(crtcs.len());
    for i in 0..ncr {
        let mut c = ModeGetCrtc {
            crtc_id: crtcs[i],
            ..Default::default()
        };
        let r = xioctl(fd, iowr(0xa1, core::mem::size_of::<ModeGetCrtc>()), &mut c);
        if r == 0 {
            out!(
                "DRMTOPO-CRTC id={} fb={} {}x{}+{}+{} mode_valid={} mode={}x{}@{}",
                Dec(c.crtc_id as i64),
                Dec(c.buffer_id as i64),
                Dec(c.width as i64),
                Dec(c.height as i64),
                Dec(c.x as i64),
                Dec(c.y as i64),
                Dec(c.mode_valid as i64),
                Dec(c.mode.hdisplay as i64),
                Dec(c.mode.vdisplay as i64),
                Dec(c.mode.vrefresh as i64)
            );
        }
    }

    let mut pr = ModeGetPlaneRes::default();
    if xioctl(fd, iowr(0xb5, core::mem::size_of::<ModeGetPlaneRes>()), &mut pr) == 0
        && pr.count_planes > 0
    {
        let mut pids = [0u32; 8];
        let mut pr2 = ModeGetPlaneRes {
            plane_id_ptr: pids.as_mut_ptr() as u64,
            count_planes: pids.len() as u32,
        };
        if xioctl(fd, iowr(0xb5, core::mem::size_of::<ModeGetPlaneRes>()), &mut pr2) == 0 {
            let np = (pr2.count_planes as usize).min(pids.len());
            for i in 0..np {
                let mut fmts = [0u32; 16];
                let mut pl = ModeGetPlane {
                    plane_id: pids[i],
                    count_format_types: fmts.len() as u32,
                    format_type_ptr: fmts.as_mut_ptr() as u64,
                    ..Default::default()
                };
                if xioctl(fd, iowr(0xb6, core::mem::size_of::<ModeGetPlane>()), &mut pl) == 0 {
                    let nf = (pl.count_format_types as usize).min(fmts.len());
                    let mut names = Buf::<128>::new();
                    for f in &fmts[..nf] {
                        if names.len != 0 {
                            let _ = write!(names, ",");
                        }
                        let mut cc = [b'?'; 4];
                        fourcc_name(*f, &mut cc);
                        let _ = write!(names, "{}", core::str::from_utf8(&cc).unwrap_or("????"));
                    }
                    out!(
                        "DRMTOPO-PLANE id={} crtc={} fb={} formats={} [{}]",
                        Dec(pl.plane_id as i64),
                        Dec(pl.crtc_id as i64),
                        Dec(pl.fb_id as i64),
                        Dec(pl.count_format_types as i64),
                        names.as_str()
                    );
                }
            }
        }
    }
    out!("DRMTOPO-END");
    close(fd);
    0
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    run(argc, argv)
}
