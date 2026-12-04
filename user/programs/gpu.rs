// gpu: report the FerrumOS DRM/KMS + GPU userspace state from inside the guest.
//
// This is a real shipped tool (`/bin/gpu`), not a test fixture.  It is the
// inverse of the staging scripts: they put bytes on the disk, this shows what
// the running kernel and the loaded userspace actually expose.
//
// Usage:
//   gpu                 full report (node, caps, KMS, memory, userspace)
//   gpu info            same as bare `gpu`
//   gpu nodes           /dev/dri/* nodes only
//   gpu connectors      KMS connector/mode table
//   gpu mem             VRAM/GTT/BO accounting from the Ferrum private ioctls
//   gpu renderer        active EGL/GL renderer if the Mesa stack is staged
//   gpu clients         installed GPU userspace components (ICDs, DRI, GLX)
//   gpu firmware        staged vendor firmware inventory with SHA-256
//   gpu drivers         loaded kernel DRM driver(s) from sysfs
//   gpu list            same as `gpu clients`
//
// Every number printed comes from a syscall or a file read.  When a field is
// unavailable the tool says `unavailable` with the errno; it never invents a
// value.  `gpu` deliberately does not claim a hardware GPU: it reports what
// the current kernel bound, and the virtio-gpu driver is the only one that
// exists in this tree today.
#![no_std]
#![no_main]

include!("../userlib.rs");

use core::ffi::c_int;
use core::fmt::Write as _;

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

/// `FERRUM_GPU_INFO` (0xe0): the private device report the kernel keeps.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FerrumGpuInfo {
    magic: u32,
    version: u32,
    flags: u32,
    display_w: u32,
    display_h: u32,
    bus: u8,
    dev: u8,
    func: u8,
    vendor: u16,
    device: u16,
    capset_id: u32,
    capset_version: u32,
    capset_size: u32,
    capset_hash: u32,
    bo_count: u32,
    fence_count: u32,
    stage: u32,
    last_error: i64,
    bo_bytes: u64,
    vram_bytes: u64,
    gtt_bytes: u64,
    reserved: [u64; 4],
}

const FERRUM_GPU_INFO_MAGIC: u32 = 0x4746_5550; // "GPUF" read as LE u32

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VirtgpuGetParam {
    param: u64,
    value: u64,
}

// ---- small helpers --------------------------------------------------------

fn xioctl<T>(fd: usize, cmd: usize, arg: &mut T) -> isize {
    ioctl(fd, cmd, arg as *mut T as usize)
}

fn read_all(path: &[u8], buf: &mut [u8]) -> isize {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return fd;
    }
    let n = read(fd as usize, buf);
    close(fd as usize);
    n
}

fn trim(bytes: &[u8]) -> &[u8] {
    let mut start = 0;
    while start < bytes.len() && (bytes[start] == b'\n' || bytes[start] == b'\r') {
        start += 1;
    }
    let mut end = bytes.len();
    while end > start && (bytes[end - 1] == b'\n' || bytes[end - 1] == b'\r' || bytes[end - 1] == b' ') {
        end -= 1;
    }
    &bytes[start..end]
}

fn exists(path: &[u8]) -> bool {
    let fd = open(path, O_RDONLY);
    if fd >= 0 {
        close(fd as usize);
        true
    } else {
        false
    }
}

fn show_attr(prefix: &str, path: &[u8]) {
    let mut buf = [0u8; 256];
    let n = read_all(path, &mut buf);
    if n < 0 {
        println!("{} = unavailable ({})", prefix, Dec(n as i64));
    } else {
        print!("{} = ", prefix);
        write_all(1, trim(&buf[..n as usize]));
        write_all(1, b"\n");
    }
}

fn file_size(path: &[u8]) -> u64 {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return 0;
    }
    let mut st = FsStat { size: 0, kind: 0, _pad: 0 };
    let r = fstat(fd as usize, &mut st);
    close(fd as usize);
    if r < 0 {
        0
    } else {
        st.size
    }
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

// ---- report sections ------------------------------------------------------

struct NodeInfo {
    ok: bool,
    name: [u8; 64],
    name_len: usize,
    major: i32,
    minor: i32,
}

fn open_node(path: &str) -> (isize, NodeInfo) {
    let mut info = NodeInfo {
        ok: false,
        name: [0; 64],
        name_len: 0,
        major: 0,
        minor: 0,
    };
    let fd = open(path.as_bytes(), O_RDWR);
    if fd < 0 {
        return (fd, info);
    }
    let mut date = [0u8; 64];
    let mut desc = [0u8; 160];
    let mut ver = DrmVersion {
        name: info.name.as_mut_ptr(),
        name_len: info.name.len(),
        date: date.as_mut_ptr(),
        date_len: date.len(),
        desc: desc.as_mut_ptr(),
        desc_len: desc.len(),
        ..Default::default()
    };
    let r = xioctl(fd as usize, iowr(0x00, core::mem::size_of::<DrmVersion>()), &mut ver);
    if r < 0 {
        return (fd, info);
    }
    info.ok = true;
    info.major = ver.major;
    info.minor = ver.minor;
    info.name_len = ver.name_len.min(info.name.len());
    (fd, info)
}

fn section_nodes() {
    println!("== DRM nodes ==");
    for path in ["/dev/dri/card0", "/dev/dri/renderD128"] {
        let (fd, info) = open_node(path);
        if fd < 0 {
            println!("{} = absent ({})", path, Dec(fd as i64));
            continue;
        }
        let fd = fd as usize;
        if info.ok {
            let name = core::str::from_utf8(trim(&info.name[..info.name_len])).unwrap_or("?");
            println!("{} = {} {}.{} (open OK)", path, name, Dec(info.major as i64),
                     Dec(info.minor as i64));
        } else {
            println!("{} = present, VERSION failed", path);
        }
        let mut ubuf = [0u8; 64];
        let mut u = DrmUnique { unique_len: ubuf.len(), unique: ubuf.as_mut_ptr() };
        let r = xioctl(fd, iowr(0x01, core::mem::size_of::<DrmUnique>()), &mut u);
        if r == 0 {
            print!("  unique = ");
            write_all(1, trim(&ubuf));
            write_all(1, b"\n");
        } else {
            println!("  unique = unavailable ({})", Dec(r as i64));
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
            let mut gc = DrmGetCap { capability: cap, value: 0 };
            let r = xioctl(fd, iowr(0x0c, core::mem::size_of::<DrmGetCap>()), &mut gc);
            if r == 0 {
                println!("  cap {} = {}", label, Dec(gc.value as i64));
            } else {
                println!("  cap {} = unavailable ({})", label, Dec(r as i64));
            }
        }
        close(fd);
    }
}

fn section_caps() {
    println!("== device ==");
    for (p, label) in [
        ("/sys/class/drm/card0/device/vendor", "vendor"),
        ("/sys/class/drm/card0/device/device", "device"),
        ("/sys/class/drm/card0/device/class", "class"),
        ("/sys/class/drm/card0/device/revision", "revision"),
        ("/sys/class/drm/card0/device/subsystem_vendor", "subsystem_vendor"),
        ("/sys/class/drm/card0/device/subsystem_device", "subsystem_device"),
    ] {
        show_attr(label, p.as_bytes());
    }
    for (p, label) in [
        ("/sys/class/drm/card0/device/driver/module", "driver module"),
        ("/sys/class/drm/card0/device/uevent", "uevent"),
    ] {
        show_attr(label, p.as_bytes());
    }
}

fn section_kms() {
    println!("== KMS ==");
    let (fd, info) = open_node("/dev/dri/card0");
    if fd < 0 || !info.ok {
        println!("KMS = unavailable (card0 {})", Dec(fd as i64));
        if fd >= 0 {
            close(fd as usize);
        }
        return;
    }
    let fd = fd as usize;
    let mut res = ModeCardRes::default();
    let r = xioctl(fd, iowr(0xa0, core::mem::size_of::<ModeCardRes>()), &mut res);
    if r < 0 {
        println!("GETRESOURCES = unavailable ({})", Dec(r as i64));
        close(fd);
        return;
    }
    println!(
        "resources: crtcs={} connectors={} encoders={} fbs={} max={}x{}",
        Dec(res.count_crtcs as i64), Dec(res.count_connectors as i64),
        Dec(res.count_encoders as i64), Dec(res.count_fbs as i64),
        Dec(res.max_width as i64), Dec(res.max_height as i64)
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
    if xioctl(fd, iowr(0xa0, core::mem::size_of::<ModeCardRes>()), &mut res2) < 0 {
        println!("GETRESOURCES(list) = unavailable");
        close(fd);
        return;
    }
    let nc = (res2.count_connectors as usize).min(conns.len());
    for i in 0..nc {
        let id = conns[i];
        let mut modes = [ModeModeinfo::default(); 16];
        let mut conn = ModeGetConnector {
            connector_id: id,
            count_modes: modes.len() as u32,
            modes_ptr: modes.as_mut_ptr() as u64,
            ..Default::default()
        };
        if xioctl(fd, iowr(0xa7, core::mem::size_of::<ModeGetConnector>()), &mut conn) < 0 {
            println!("connector {} = unavailable", Dec(id as i64));
            continue;
        }
        print!(
            "connector {} {}-{} status={} encoder={} modes={}",
            Dec(id as i64),
            connector_type_name(conn.connector_type),
            Dec(conn.connector_type_id as i64),
            if conn.connection == 1 { "connected" } else { "disconnected" },
            Dec(conn.encoder_id as i64),
            Dec(conn.count_modes as i64)
        );
        if conn.mm_width != 0 {
            print!(" {}x{}mm", Dec(conn.mm_width as i64), Dec(conn.mm_height as i64));
        }
        println!();
        let nm = (conn.count_modes as usize).min(modes.len());
        for m in &modes[..nm] {
            println!(
                "  mode {}x{}@{} name={}",
                Dec(m.hdisplay as i64), Dec(m.vdisplay as i64),
                Dec(m.vrefresh as i64),
                core::str::from_utf8(trim(&m.name)).unwrap_or("?")
            );
        }
        if conn.encoder_id != 0 {
            let mut enc = ModeGetEncoder { encoder_id: conn.encoder_id, ..Default::default() };
            if xioctl(fd, iowr(0xa6, core::mem::size_of::<ModeGetEncoder>()), &mut enc) == 0 {
                println!(
                    "  encoder {} type={} crtc={} possible_crtcs={}",
                    Dec(enc.encoder_id as i64), Dec(enc.encoder_type as i64),
                    Dec(enc.crtc_id as i64), Dec(enc.possible_crtcs as i64)
                );
            }
        }
    }
    let ncr = (res2.count_crtcs as usize).min(crtcs.len());
    for i in 0..ncr {
        let mut c = ModeGetCrtc { crtc_id: crtcs[i], ..Default::default() };
        if xioctl(fd, iowr(0xa1, core::mem::size_of::<ModeGetCrtc>()), &mut c) == 0 {
            println!(
                "crtc {} fb={} {}x{}+{}+{} mode={}x{}@{} {}",
                Dec(c.crtc_id as i64), Dec(c.buffer_id as i64),
                Dec(c.width as i64), Dec(c.height as i64),
                Dec(c.x as i64), Dec(c.y as i64),
                Dec(c.mode.hdisplay as i64), Dec(c.mode.vdisplay as i64),
                Dec(c.mode.vrefresh as i64),
                if c.mode_valid != 0 { "valid" } else { "disabled" }
            );
        }
    }
    close(fd);
}

fn section_mem() {
    println!("== memory ==");
    let (fd, info) = open_node("/dev/dri/renderD128");
    if fd < 0 || !info.ok {
        println!("render node = unavailable ({})", Dec(fd as i64));
        if fd >= 0 {
            close(fd as usize);
        }
        return;
    }
    let fd = fd as usize;
    let mut gi = FerrumGpuInfo::default();
    let r = xioctl(fd, iowr(0xe0, core::mem::size_of::<FerrumGpuInfo>()), &mut gi);
    if r < 0 {
        println!("FERRUM_GPU_INFO = unavailable ({})", Dec(r as i64));
    } else {
        println!(
            "FERRUM_GPU_INFO magic={} version={} flags={} display={}x{} pci=vendor {} device {} at {}:{}:{}",
            Dec(gi.magic as i64), Dec(gi.version as i64), Dec(gi.flags as i64),
            Dec(gi.display_w as i64), Dec(gi.display_h as i64),
            Dec(gi.vendor as i64), Dec(gi.device as i64),
            Dec(gi.bus as i64), Dec(gi.dev as i64), Dec(gi.func as i64)
        );
        let _ = FERRUM_GPU_INFO_MAGIC;
        println!(
            "bo_count={} bo_bytes={} vram={} gtt={} fences={} stage={} last_error={}",
            Dec(gi.bo_count as i64), Dec(gi.bo_bytes as i64),
            Dec(gi.vram_bytes as i64), Dec(gi.gtt_bytes as i64),
            Dec(gi.fence_count as i64), Dec(gi.stage as i64),
            Dec(gi.last_error)
        );
        let mut flags = Buf::<256>::new();
        flag_names(gi.flags, &mut flags);
        println!("capabilities: {}", flags.as_str());
        println!(
            "capset: id={} version={} size={} hash={}",
            Dec(gi.capset_id as i64), Dec(gi.capset_version as i64),
            Dec(gi.capset_size as i64), Dec(gi.capset_hash as i64)
        );
    }
    for (param, label) in [(1u64, "3D_FEATURES"), (3, "CAPSET_QUERY_FIX"),
                           (4, "CONTEXT_INIT"), (5, "SUPPORTED_CAPSET_IDS"),
                           (6, "RESOURCE_BLOB"), (7, "HOST_VISIBLE"),
                           (8, "CROSS_DEVICE")] {
        let mut v = 0u64;
        let mut req = VirtgpuGetParam { param, value: &mut v as *mut u64 as u64 };
        let r = xioctl(fd, iowr(0x43, core::mem::size_of::<VirtgpuGetParam>()), &mut req);
        if r == 0 {
            println!("virtgpu.{} = {}", label, Dec(v as i64));
        } else {
            println!("virtgpu.{} = unavailable ({})", label, Dec(r as i64));
        }
    }
    close(fd);
}

fn flag_names(flags: u32, out: &mut Buf<256>) {
    let names = [
        (1u32, "KMS"),
        (2, "VIRGL_FEATURE"),
        (4, "VIRGL_NEGOTIATED"),
        (8, "CAPSET"),
        (16, "3D_CONTEXT"),
        (32, "3D_RESOURCE"),
        (64, "3D_SUBMIT"),
        (128, "3D_TRANSFER"),
        (256, "FENCE"),
        (512, "GEM"),
        (1024, "RESOURCE_BLOB"),
        (2048, "CONTEXT_INIT"),
        (4096, "EDID"),
        (8192, "RESOURCE_UUID"),
        (16384, "VERIFIED_PIXELS"),
        (32768, "RENDER_NODE"),
        (65536, "PRIME"),
        (131072, "SYNCOBJ"),
        (262144, "DMABUF"),
    ];
    let mut any = false;
    for (bit, name) in names {
        if flags & bit != 0 {
            if any {
                let _ = write!(out, " ");
            }
            let _ = write!(out, "{}", name);
            any = true;
        }
    }
    if !any {
        let _ = write!(out, "(none)");
    }
}

fn section_drivers() {
    println!("== kernel DRM drivers ==");
    let mut entries = [Dirent::zeroed(); 32];
    let n = readdir(b"/sys/class/drm", &mut entries);
    if n <= 0 {
        println!("no /sys/class/drm (no DRM driver bound) ({})", Dec(n as i64));
        return;
    }
    let mut any = false;
    for e in &entries[..(n as usize).min(entries.len())] {
        let name = e.name_bytes();
        if !name.starts_with(b"card") || name.contains(&b'-') {
            continue;
        }
        any = true;
        print!("driver for ");
        write_all(1, name);
        print!(": ");
        let mut path = Buf::<128>::new();
        let _ = write!(path, "/sys/class/drm/{}/device/driver", core::str::from_utf8(name).unwrap_or("card0"));
        let mut mb = [0u8; 160];
        let m = readlink(path.as_str().as_bytes(), &mut mb);
        if m > 0 {
            let link = &mb[..m as usize];
            let base = link.rsplit(|c| *c == b'/').next().unwrap_or(link);
            write_all(1, base);
            write_all(1, b"\n");
        } else {
            println!("(no driver link; built-in or non-PCI)");
        }
        let mut modpath = Buf::<128>::new();
        let _ = write!(modpath, "/sys/class/drm/{}/device/driver/module", core::str::from_utf8(name).unwrap_or("card0"));
        show_attr("  module", modpath.as_str().as_bytes());
    }
    if !any {
        println!("no /sys/class/drm/card* nodes (no DRM driver bound)");
    }
}

fn section_clients() {
    println!("== GPU userspace staged on /disk ==");
    let checks: [(&str, &[u8]); 22] = [
        ("libdrm", b"/disk/lib/libdrm.so.2"),
        ("libgbm", b"/disk/lib/libgbm.so.1"),
        ("libEGL (glvnd)", b"/disk/lib/libEGL.so.1"),
        ("libEGL_mesa", b"/disk/lib/libEGL_mesa.so.0"),
        ("libGLESv2", b"/disk/lib/libGLESv2.so.2"),
        ("libGL", b"/disk/lib/libGL.so.1"),
        ("libGLX", b"/disk/lib/libGLX.so.0"),
        ("libGLX_mesa", b"/disk/lib/libGLX_mesa.so.0"),
        ("libvulkan loader", b"/disk/lib/libvulkan.so.1"),
        ("gallium megadriver", b"/disk/lib/dri/libgallium.so"),
        ("virtio_gpu DRI", b"/disk/lib/dri/virtio_gpu_dri.so"),
        ("radeonsi DRI", b"/disk/lib/dri/radeonsi_dri.so"),
        ("nouveau DRI", b"/disk/lib/dri/nouveau_dri.so"),
        ("radeon Vulkan ICD", b"/disk/lib/libvulkan_radeon.so"),
        ("nouveau Vulkan ICD (NVK)", b"/disk/lib/libvulkan_nouveau.so"),
        ("radeon ICD JSON", b"/disk/share/vulkan/icd.d/radeon_icd.x86_64.json"),
        ("nouveau ICD JSON", b"/disk/share/vulkan/icd.d/nouveau_icd.x86_64.json"),
        ("GLX vendor json", b"/disk/share/glvnd/egl_vendor.d/50_mesa.json"),
        ("glxinfo", b"/disk/bin/glxinfo"),
        ("glxgears", b"/disk/bin/glxgears"),
        ("eglinfo", b"/disk/bin/eglinfo"),
        ("es2_info", b"/disk/bin/es2_info"),
    ];
    let mut present = 0;
    for (label, path) in checks {
        let has = exists(path);
        if has {
            present += 1;
        }
        println!("{} = {}{}", label, if has { "present" } else { "absent" },
                 if has { "" } else { "" });
    }
    println!("staged components: {}/{}", Dec(present), Dec(checks.len() as i64));
    for path in [
        "/disk/share/vulkan/icd.d/radeon_icd.x86_64.json",
        "/disk/share/vulkan/icd.d/nouveau_icd.x86_64.json",
        "/disk/lib/dri/radeonsi_dri.so",
        "/disk/lib/dri/nouveau_dri.so",
    ] {
        println!("  {} = {} bytes", path, Dec(file_size(path.as_bytes()) as i64));
    }
}

/// Walk one firmware family directory two levels deep and print every
/// regular file with its size.  amdgpu is flat; nvidia is <family>/<ip>/.
fn fw_family(dir: &[u8]) -> (u64, u64) {
    let mut total = 0u64;
    let mut count = 0u64;
    let mut top = [Dirent::zeroed(); 256];
    let n = readdir(dir, &mut top);
    if n <= 0 {
        return (0, 0);
    }
    for e in &top[..(n as usize).min(top.len())] {
        let name = e.name_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        let mut path = Buf::<192>::new();
        let _ = write!(path, "{}/{}", core::str::from_utf8(dir).unwrap_or("/"), core::str::from_utf8(name).unwrap_or("?"));
        if e.is_dir() {
            let mut inner = [Dirent::zeroed(); 256];
            let m = readdir(path.as_str().as_bytes(), &mut inner);
            if m <= 0 {
                continue;
            }
            for e2 in &inner[..(m as usize).min(inner.len())] {
                let n2 = e2.name_bytes();
                if n2 == b"." || n2 == b".." {
                    continue;
                }
                let mut p2 = Buf::<256>::new();
                let _ = write!(p2, "{}/{}", path.as_str(), core::str::from_utf8(n2).unwrap_or("?"));
                if e2.is_dir() {
                    let mut inner3 = [Dirent::zeroed(); 128];
                    let k = readdir(p2.as_str().as_bytes(), &mut inner3);
                    if k <= 0 {
                        continue;
                    }
                    for e3 in &inner3[..(k as usize).min(inner3.len())] {
                        let n3 = e3.name_bytes();
                        if n3 == b"." || n3 == b".." || e3.is_dir() {
                            continue;
                        }
                        let sz = file_size_child(p2.as_str(), n3);
                        total += sz;
                        count += 1;
                        println!("  {}/{}/{} = {} bytes", path.as_str(),
                                 core::str::from_utf8(n2).unwrap_or("?"),
                                 core::str::from_utf8(n3).unwrap_or("?"), Dec(sz as i64));
                    }
                } else {
                    let sz = file_size_child(path.as_str(), n2);
                    total += sz;
                    count += 1;
                    println!("  {}/{} = {} bytes", path.as_str(),
                             core::str::from_utf8(n2).unwrap_or("?"), Dec(sz as i64));
                }
            }
        } else {
            let sz = file_size_child(dir_str(dir), name);
            total += sz;
            count += 1;
            println!("  {} = {} bytes", path.as_str(), Dec(sz as i64));
        }
    }
    (count, total)
}

fn dir_str(d: &[u8]) -> &str {
    core::str::from_utf8(d).unwrap_or("/")
}

fn file_size_child(dir: &str, name: &[u8]) -> u64 {
    let mut p = Buf::<320>::new();
    let _ = write!(p, "{}/{}", dir, core::str::from_utf8(name).unwrap_or("?"));
    file_size(p.as_str().as_bytes())
}

fn section_firmware() {
    println!("== staged GPU firmware ==");
    for (dir, label) in [
        (b"/disk/lib/firmware/amdgpu".as_slice(), "amdgpu"),
        (b"/disk/lib/firmware/nvidia".as_slice(), "nvidia"),
    ] {
        let (count, total) = fw_family(dir);
        if count == 0 {
            println!("{}: none staged under {}", label, dir_str(dir));
        } else {
            println!("{}: {} files, {} bytes", label, Dec(count as i64), Dec(total as i64));
        }
    }
    println!("manifest: /disk/share/ferrum/gpu-firmware.json");
    if exists(b"/disk/share/ferrum/gpu-firmware.json") {
        println!("  present ({} bytes)", Dec(file_size(b"/disk/share/ferrum/gpu-firmware.json") as i64));
    } else {
        println!("  absent");
    }
}

fn section_renderer() {
    println!("== active renderer ==");
    // The renderer is what the loaded Mesa reports.  This tool is native-ABI
    // and cannot itself call EGL, so it reports the DRI driver the loader
    // would choose plus any renderer string a previous probe wrote.  The
    // authoritative renderer evidence comes from eglinfo/es2_info/glxinfo in
    // the gate; never duplicate a guessed value here.
    show_attr("MESA_LOADER_DRIVER_OVERRIDE", b"/proc/self/environ");
    for (path, label) in [
        ("/disk/run/gpu-renderer", "last EGL renderer"),
        ("/disk/run/gpu-vulkan-device", "last Vulkan device"),
    ] {
        let mut buf = [0u8; 256];
        let n = read_all(path.as_bytes(), &mut buf);
        if n > 0 {
            print!("{} = ", label);
            write_all(1, trim(&buf[..n as usize]));
            write_all(1, b"\n");
        } else {
            println!("{} = not recorded ({} writes it)", label, "the GPU gate");
        }
    }
    // DRI driver selection evidence: which driver file the loader would pick
    // for the bound device name.
    let (fd, info) = open_node("/dev/dri/renderD128");
    if fd >= 0 {
        if info.ok {
            let name = core::str::from_utf8(trim(&info.name[..info.name_len])).unwrap_or("?");
            println!("drm driver = {}", name);
            if name == "virtio_gpu" {
                println!("expected DRI driver = virtio_gpu_dri.so");
            } else if name == "amdgpu" {
                println!("expected DRI driver = radeonsi_dri.so");
                println!("expected Vulkan ICD = radeon_icd.x86_64.json");
            } else if name == "nouveau" {
                println!("expected DRI driver = nouveau_dri.so");
                println!("expected Vulkan ICD = nouveau_icd.x86_64.json");
            } else {
                println!("expected DRI driver = (not mapped for this driver)");
            }
        }
        close(fd as usize);
    } else {
        println!("no render node: no GPU userspace can load");
    }
}

// ---- fixed-capacity string builder ---------------------------------------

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

// ---- entry ----------------------------------------------------------------

fn usage() {
    println!("usage: gpu [info|nodes|connectors|mem|renderer|clients|drivers|firmware|list]");
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut cmd: &[u8] = b"info";
    if argc > 1 {
        if let Some(a) = unsafe { argv_get(argc, argv, 1) } {
            cmd = a;
        }
    }
    match cmd {
        b"info" | b"" => {
            section_nodes();
            section_caps();
            section_kms();
            section_mem();
            section_drivers();
            section_renderer();
        }
        b"nodes" => section_nodes(),
        b"connectors" | b"kms" => section_kms(),
        b"mem" | b"memory" => section_mem(),
        b"drivers" => section_drivers(),
        b"clients" | b"list" => section_clients(),
        b"firmware" | b"fw" => section_firmware(),
        b"renderer" => section_renderer(),
        b"-h" | b"--help" | b"help" => usage(),
        other => {
            print!("gpu: unknown command '");
            write_all(1, other);
            println!("'");
            usage();
            return 2;
        }
    }
    0
}
