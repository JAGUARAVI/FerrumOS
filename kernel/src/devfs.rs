//! Bounded synthetic devtmpfs mounted at `/dev`.
//!
//! Device nodes are real VFS nodes with a device id in `vfs::Node::dev`; they
//! are not on-disk inodes and cannot be created on FAT32 or FerrumFS/FFS2.
//! Path lookup, `readdir`, `stat` and the native VFS see the nodes, while the
//! Linux ABI opens them as character devices through `FD_DEV`.
//!
//! This is a fixed device table, not a hotplug filesystem: there is no udev,
//! no netlink, no dynamic `/dev/pts/N` directory entry (the existing PTY
//! allocator is still reached through the stable `/dev/ptmx` path), and no
//! per-device permission/group policy.

use crate::mount::{self, FsKind};
use crate::vfs;

pub const ROLE_DIR: u8 = 0;
pub const ROLE_NULL: u8 = 1;
pub const ROLE_ZERO: u8 = 2;
pub const ROLE_FULL: u8 = 3;
pub const ROLE_RANDOM: u8 = 4;
pub const ROLE_URANDOM: u8 = 5;
pub const ROLE_TTY: u8 = 6;
pub const ROLE_CONSOLE: u8 = 7;
pub const ROLE_PTMX: u8 = 8;
pub const ROLE_EVDEV: u8 = 9;
pub const ROLE_DRM: u8 = 10;
pub const ROLE_AUDIO: u8 = 11;
pub const ROLE_AUDIOCTL: u8 = 12;
pub const ROLE_DRM_RENDER: u8 = 13;
pub const ROLE_SND_CONTROL: u8 = 14;
pub const ROLE_SND_PCM: u8 = 15;
pub const ROLE_SND_TIMER: u8 = 16;
/// Device registered at runtime by a loadable kernel module.
pub const ROLE_MODULE: u8 = 17;
pub const ROLE_SND_PCM_CAPTURE: u8 = 18;
/// Native AMD/NVIDIA KMS card (`card1`), a second DRM node with its own
/// driver backend.
pub const ROLE_DRM_HW: u8 = 19;
const ROLE_UNUSED: u8 = 0xff;

pub const PARENT_DEV: u8 = 0;
pub const PARENT_INPUT: u8 = 1;
pub const PARENT_PTS: u8 = 2;
pub const PARENT_DRI: u8 = 3;
pub const PARENT_SND: u8 = 4;

/// Evdev event nodes are assigned after the five fixed devices.
const FIRST_EVDEV_ID: u8 = 9;
const EVDEV_COUNT: u8 = 6;

#[derive(Clone, Copy)]
pub struct DevInfo {
    pub name: &'static str,
    pub parent: u8,
    pub major: u16,
    pub minor: u16,
    pub mode: u32,
    pub role: u8,
    /// Evdev index for `ROLE_EVDEV`, 0xff otherwise.
    pub evdev: u8,
}

const NO_EV: u8 = 0xff;

const DEVICES: [DevInfo; 24] = [
    DevInfo { name: "null", parent: PARENT_DEV, major: 1, minor: 3, mode: 0o20666, role: ROLE_NULL, evdev: NO_EV },
    DevInfo { name: "zero", parent: PARENT_DEV, major: 1, minor: 5, mode: 0o20666, role: ROLE_ZERO, evdev: NO_EV },
    DevInfo { name: "full", parent: PARENT_DEV, major: 1, minor: 7, mode: 0o20666, role: ROLE_FULL, evdev: NO_EV },
    DevInfo { name: "random", parent: PARENT_DEV, major: 1, minor: 8, mode: 0o20666, role: ROLE_RANDOM, evdev: NO_EV },
    DevInfo { name: "urandom", parent: PARENT_DEV, major: 1, minor: 9, mode: 0o20666, role: ROLE_URANDOM, evdev: NO_EV },
    DevInfo { name: "tty", parent: PARENT_DEV, major: 5, minor: 0, mode: 0o20666, role: ROLE_TTY, evdev: NO_EV },
    // The system console is not the controlling terminal: keep it root-only
    // so an unprivileged process cannot inject terminal escape/log output
    // into the kernel monitor.  `/dev/tty` is the 0666 per-process handle.
    DevInfo { name: "console", parent: PARENT_DEV, major: 5, minor: 1, mode: 0o20600, role: ROLE_CONSOLE, evdev: NO_EV },
    DevInfo { name: "ptmx", parent: PARENT_DEV, major: 5, minor: 2, mode: 0o20666, role: ROLE_PTMX, evdev: NO_EV },
    DevInfo { name: "ptmx", parent: PARENT_PTS, major: 5, minor: 2, mode: 0o20666, role: ROLE_PTMX, evdev: NO_EV },
    DevInfo { name: "event0", parent: PARENT_INPUT, major: 13, minor: 64, mode: 0o20644, role: ROLE_EVDEV, evdev: 0 },
    DevInfo { name: "event1", parent: PARENT_INPUT, major: 13, minor: 65, mode: 0o20644, role: ROLE_EVDEV, evdev: 1 },
    DevInfo { name: "event2", parent: PARENT_INPUT, major: 13, minor: 66, mode: 0o20644, role: ROLE_EVDEV, evdev: 2 },
    DevInfo { name: "event3", parent: PARENT_INPUT, major: 13, minor: 67, mode: 0o20644, role: ROLE_EVDEV, evdev: 3 },
    DevInfo { name: "event4", parent: PARENT_INPUT, major: 13, minor: 68, mode: 0o20644, role: ROLE_EVDEV, evdev: 4 },
    DevInfo { name: "event5", parent: PARENT_INPUT, major: 13, minor: 69, mode: 0o20644, role: ROLE_EVDEV, evdev: 5 },
    DevInfo { name: "card0", parent: PARENT_DRI, major: 226, minor: 0, mode: 0o20666, role: ROLE_DRM, evdev: NO_EV },
    // Render-only node: no KMS/mode/dumb ioctls, but GEM/PRIME/syncobj work.
    DevInfo { name: "renderD128", parent: PARENT_DRI, major: 226, minor: 128, mode: 0o20666, role: ROLE_DRM_RENDER, evdev: NO_EV },
    // Native AMD/NVIDIA KMS card.  A client reaches it only when a driver
    // bound; `visible()` keeps the node out of the tree otherwise.
    DevInfo { name: "card1", parent: PARENT_DRI, major: 226, minor: 1, mode: 0o20666, role: ROLE_DRM_HW, evdev: NO_EV },
    // Playback-only raw PCM; the 14:4 number follows the conventional
    // /dev/audio assignment but no OSS ioctl surface is implemented.
    DevInfo { name: "audio", parent: PARENT_DEV, major: 14, minor: 4, mode: 0o20666, role: ROLE_AUDIO, evdev: NO_EV },
    // FerrumOS-private playback control node (mixer, formats, statistics).
    // This is deliberately not /dev/dsp or /dev/mixer and implements no OSS
    // ioctl numbers.
    DevInfo { name: "audioctl", parent: PARENT_DEV, major: 10, minor: 200, mode: 0o20666, role: ROLE_AUDIOCTL, evdev: NO_EV },
    // Linux ALSA UAPI surface.  Major 116 is the ALSA character-device major;
    // minors follow sound/core/sound.c (control 0, playback 16, timer 33).
    DevInfo { name: "controlC0", parent: PARENT_SND, major: 116, minor: 0, mode: 0o20666, role: ROLE_SND_CONTROL, evdev: NO_EV },
    DevInfo { name: "pcmC0D0p", parent: PARENT_SND, major: 116, minor: 16, mode: 0o20666, role: ROLE_SND_PCM, evdev: NO_EV },
    DevInfo { name: "pcmC0D0c", parent: PARENT_SND, major: 116, minor: 32, mode: 0o20666, role: ROLE_SND_PCM_CAPTURE, evdev: NO_EV },
    DevInfo { name: "timer", parent: PARENT_SND, major: 116, minor: 33, mode: 0o20666, role: ROLE_SND_TIMER, evdev: NO_EV },
];

// Fixed rows before evdev are 9; six evdev nodes follow; then seven more
// (card0, renderD128, card1, audio, audioctl, and the four ALSA nodes).
const _: () = assert!(
    FIRST_EVDEV_ID as usize + EVDEV_COUNT as usize + 9 == DEVICES.len()
);

/// First devfs id owned by a loadable module.  The fixed table keeps ids
/// `0..FIRST_DYNAMIC_DEV-1`; each module device gets one of the eight slots
/// above it.  `Node::dev` is 1-based, so ids must stay below 255.
pub const FIRST_DYNAMIC_DEV: u16 = DEVICES.len() as u16;
pub const MAX_DYNAMIC_DEVS: usize = 8;

/// Runtime row installed by `register_dynamic()`.  `name` points at the
/// static byte array below and is never freed while the slot is live.
static mut DYN_INFO: [DevInfo; MAX_DYNAMIC_DEVS] = [
    DevInfo {
        name: "",
        parent: PARENT_DEV,
        major: 10,
        minor: 0,
        mode: 0o20666,
        role: ROLE_UNUSED,
        evdev: NO_EV,
    };
    MAX_DYNAMIC_DEVS
];
static mut DYN_NAMES: [[u8; 32]; MAX_DYNAMIC_DEVS] = [[0u8; 32]; MAX_DYNAMIC_DEVS];
static mut DYN_NODES: [u32; MAX_DYNAMIC_DEVS] = [vfs::NO_NODE; MAX_DYNAMIC_DEVS];
static mut DYN_FOPS: [*const crate::module::FmodFops; MAX_DYNAMIC_DEVS] =
    [core::ptr::null(); MAX_DYNAMIC_DEVS];
static mut DYN_OWNER: [u8; MAX_DYNAMIC_DEVS] = [0xff; MAX_DYNAMIC_DEVS];
static DYN_LOCK: crate::sync::IrqSpinLock = crate::sync::IrqSpinLock::new();

fn dyn_slot(id: u16) -> Option<usize> {
    let slot = id.checked_sub(FIRST_DYNAMIC_DEV)? as usize;
    if slot < MAX_DYNAMIC_DEVS {
        unsafe {
            if DYN_INFO[slot].role != ROLE_UNUSED {
                return Some(slot);
            }
        }
    }
    None
}

/// Install one module-owned device row and its `/dev` node.  The name is
/// copied into fixed storage; the fops pointer must already have been
/// validated against the module's text/data ranges by the caller.
pub fn register_dynamic(
    name: &[u8],
    major: u16,
    minor: u16,
    mode: u32,
    fops: *const crate::module::FmodFops,
    owner: u8,
) -> Result<u16, i64> {
    const EINVAL: i64 = -22;
    const EEXIST: i64 = -17;
    const ENODEV: i64 = -19;
    const ENOSPC: i64 = -28;
    if name.is_empty() || name.len() >= 32 || fops.is_null() || owner as usize >= crate::module::MAX_MODULES {
        return Err(EINVAL);
    }
    for &b in name {
        if b == 0 || b == b'/' || !b.is_ascii_graphic() {
            return Err(EINVAL);
        }
    }
    let _g = DYN_LOCK.lock();
    let mut slot = None;
    for i in 0..MAX_DYNAMIC_DEVS {
        unsafe {
            if DYN_INFO[i].role == ROLE_UNUSED {
                slot = Some(i);
                break;
            }
        }
    }
    let Some(slot) = slot else {
        return Err(ENOSPC);
    };
    let dev = unsafe { vfs::lookup("/dev") }.ok_or(ENODEV)?;
    let id = FIRST_DYNAMIC_DEV + slot as u16;
    let node = unsafe {
        vfs::create_dev_node(dev, name, id as u8, (mode & 0o7777) as u16)
    }
    .ok_or(EEXIST)?;
    unsafe {
        DYN_NAMES[slot][..name.len()].copy_from_slice(name);
        DYN_INFO[slot].name = core::str::from_utf8_unchecked(&DYN_NAMES[slot][..name.len()]);
        DYN_INFO[slot].major = major;
        DYN_INFO[slot].minor = minor;
        DYN_INFO[slot].mode = mode;
        DYN_INFO[slot].role = ROLE_MODULE;
        DYN_FOPS[slot] = fops;
        DYN_OWNER[slot] = owner;
        DYN_NODES[slot] = node;
    }
    Ok(id)
}

/// Remove one module device.  Fails with `EBUSY` while a descriptor still
/// pins the VFS node; the module loader checks its own open count first, so
/// this is the second line of defence against freeing live callback code.
pub fn unregister_dynamic(id: u16, owner: u8) -> i64 {
    const EBUSY: i64 = -16;
    const EPERM: i64 = -1;
    const ENOENT: i64 = -2;
    let _g = DYN_LOCK.lock();
    let Some(slot) = dyn_slot(id) else {
        return ENOENT;
    };
    unsafe {
        if DYN_OWNER[slot] != owner {
            return EPERM;
        }
        let node = DYN_NODES[slot];
        if node != vfs::NO_NODE {
            if let Err(e) = vfs::remove_dev_node(node) {
                if !matches!(e, crate::mount::Error::NotFound) {
                    return match e {
                        crate::mount::Error::Busy => EBUSY,
                        _ => EBUSY,
                    };
                }
            }
        }
        DYN_INFO[slot].role = ROLE_UNUSED;
        DYN_INFO[slot].name = "";
        DYN_FOPS[slot] = core::ptr::null();
        DYN_OWNER[slot] = 0xff;
        DYN_NODES[slot] = vfs::NO_NODE;
    }
    0
}

/// Number of module devices still owned by one module slot.
pub fn dynamic_owned_count(owner: u8) -> usize {
    let _g = DYN_LOCK.lock();
    let mut n = 0;
    for i in 0..MAX_DYNAMIC_DEVS {
        unsafe {
            if DYN_INFO[i].role != ROLE_UNUSED && DYN_OWNER[i] == owner {
                n += 1;
            }
        }
    }
    n
}

/// Force-remove every device owned by `owner`.  Used only after a failed
/// module init or after the module's exit path.  Returns the number of owned
/// devices that could not be removed (normally zero: a successful open pins
/// the module refcount, so unload has already checked it).
pub fn force_unregister_owned(owner: u8) -> usize {
    let _g = DYN_LOCK.lock();
    for slot in 0..MAX_DYNAMIC_DEVS {
        unsafe {
            if DYN_INFO[slot].role == ROLE_UNUSED || DYN_OWNER[slot] != owner {
                continue;
            }
            let node = DYN_NODES[slot];
            if node != vfs::NO_NODE {
                if let Err(e) = vfs::remove_dev_node(node) {
                    if !matches!(e, crate::mount::Error::NotFound) {
                        continue;
                    }
                }
            }
            DYN_INFO[slot].role = ROLE_UNUSED;
            DYN_INFO[slot].name = "";
            DYN_FOPS[slot] = core::ptr::null();
            DYN_OWNER[slot] = 0xff;
            DYN_NODES[slot] = vfs::NO_NODE;
        }
    }
    let mut left = 0;
    for slot in 0..MAX_DYNAMIC_DEVS {
        unsafe {
            if DYN_INFO[slot].role != ROLE_UNUSED && DYN_OWNER[slot] == owner {
                left += 1;
            }
        }
    }
    left
}

pub fn dynamic_fops(id: u16) -> Option<*const crate::module::FmodFops> {
    if id < FIRST_DYNAMIC_DEV {
        return None;
    }
    let slot = dyn_slot(id)?;
    unsafe {
        let p = DYN_FOPS[slot];
        if p.is_null() {
            None
        } else {
            Some(p)
        }
    }
}

pub fn dynamic_owner(id: u16) -> Option<u8> {
    let slot = dyn_slot(id)?;
    unsafe { Some(DYN_OWNER[slot]) }
}

pub fn info(id: u16) -> Option<&'static DevInfo> {
    if let Some(d) = DEVICES.get(id as usize) {
        return Some(d);
    }
    let slot = dyn_slot(id)?;
    unsafe { Some(&DYN_INFO[slot]) }
}

/// Allocate per-open driver state for a new `FD_DEV` description.
///
/// DRM nodes get a bounded client token, and the exclusive ALSA playback
/// substream is acquired here.  The returned token is stored in
/// `OpenFile::offset` and shared by dup/fork; the last close releases it.
/// An error is returned with a Linux errno so `open(2)` can report `EBUSY`
/// for a second PCM open instead of a generic allocation failure.
pub fn open_desc(kind: u8, id: u16) -> Result<u64, i64> {
    if kind != crate::pipe::FD_DEV {
        return Ok(0);
    }
    match info(id).map(|d| d.role) {
        Some(ROLE_DRM) | Some(ROLE_DRM_RENDER) | Some(ROLE_DRM_HW) => {
            crate::drm::client_open().ok_or(-12i64) // ENOMEM
        }
        Some(ROLE_EVDEV) => {
            crate::evdev::consumer_open(info(id).unwrap().evdev);
            Ok(0)
        }
        Some(ROLE_SND_PCM) => {
            crate::alsa::pcm_open()?;
            Ok(0)
        }
        Some(ROLE_MODULE) => crate::module::dev_open(id),
        Some(ROLE_SND_PCM_CAPTURE) => {
            crate::alsa::capture_open()?;
            Ok(0)
        }
        _ => Ok(0),
    }
}

/// Release per-open driver state when the last reference to an `FD_DEV`
/// description goes away (close, `close_range`, or process teardown).
pub fn release_desc(kind: u8, id: u16, token: u64) {
    if kind != crate::pipe::FD_DEV {
        return;
    }
    match info(id).map(|d| d.role) {
        Some(ROLE_DRM) | Some(ROLE_DRM_RENDER) | Some(ROLE_DRM_HW) => {
            crate::drm::client_release(token)
        }
        Some(ROLE_EVDEV) => crate::evdev::consumer_release(info(id).unwrap().evdev),
        Some(ROLE_SND_PCM) => crate::alsa::pcm_release(),
        Some(ROLE_MODULE) => crate::module::dev_release(id),
        Some(ROLE_SND_PCM_CAPTURE) => crate::alsa::capture_release(),
        _ => {}
    }
}

pub fn encode_rdev(major: u16, minor: u16) -> u32 {
    // Linux new_encode_dev / glibc gnu_dev_makedev for values below 4096:256.
    (minor as u32 & 0xff)
        | ((major as u32 & 0xfff) << 8)
        | (((minor as u32) & !0xff) << 12)
}

/// `(mode, rdev, ino)` for a devfs VFS node.  `None` for a normal file.
pub fn stat_node(idx: u32) -> Option<(u32, u32, u64)> {
    let node = vfs::node(idx)?;
    if node.dev == 0 {
        return None;
    }
    if node.is_dir {
        return Some((0o040755, 0, 0x1000 + idx as u64));
    }
    let id = node.dev - 1;
    let d = info(id)?;
    Some((d.mode, encode_rdev(d.major, d.minor), 0x2000 + id as u64))
}

/// Stat for dynamic device paths that have no persistent VFS node:
/// `/dev/ptmx`, `/dev/pts/ptmx` and an allocated `/dev/pts/N`.
pub fn stat_path(path: &str) -> Option<(u32, u32, u64)> {
    if path == "/dev/ptmx" || path == "/dev/pts/ptmx" {
        return Some((0o20666, encode_rdev(5, 2), 0x3001));
    }
    if let Some(rest) = path.strip_prefix("/dev/pts/") {
        if let Ok(n) = rest.parse::<u16>() {
            if crate::pty::exists(n) {
                return Some((0o20666, encode_rdev(136, n as u16), 0x4000 + n as u64));
            }
        }
    }
    None
}

/// Create the `/dev` tree.  Called from `vfs::init` after `/dev` exists and
/// before the shell starts; returns an error rather than half-initialising.
pub fn populate() -> Result<(), &'static str> {
    crate::evdev::init();
    let dev = unsafe { vfs::lookup("/dev") }.ok_or("no /dev")?;
    unsafe {
        vfs::mark_dev_dir(dev);
    }
    let input = unsafe { vfs::create_dev_dir(dev, b"input") }.ok_or("no /dev/input")?;
    let pts = unsafe { vfs::create_dev_dir(dev, b"pts") }.ok_or("no /dev/pts")?;
    let dri = unsafe { vfs::create_dev_dir(dev, b"dri") }.ok_or("no /dev/dri")?;
    let snd = unsafe { vfs::create_dev_dir(dev, b"snd") }.ok_or("no /dev/snd")?;
    unsafe {
        vfs::mark_dev_dir(input);
        vfs::mark_dev_dir(pts);
        vfs::mark_dev_dir(dri);
        vfs::mark_dev_dir(snd);
    }
    for (i, d) in DEVICES.iter().enumerate() {
        if !visible(i as u16) {
            continue;
        }
        let parent = match d.parent {
            PARENT_INPUT => input,
            PARENT_PTS => pts,
            PARENT_DRI => dri,
            PARENT_SND => snd,
            _ => dev,
        };
        let name = d.name.as_bytes();
        let mode = (d.mode & 0o7777) as u16;
        if unsafe { vfs::create_dev_node(parent, name, i as u8, mode) }.is_none() {
            return Err("out of VFS nodes for /dev");
        }
    }
    // The mount table advertises the synthetic instance.  Path matching skips
    // it deliberately: the nodes live in the in-memory VFS tree.
    mount::add_synthetic("/dev", "devtmpfs", FsKind::Devtmpfs, dev)?;
    Ok(())
}

/// Whether this device's owning subsystem is present on this machine.  The
/// static table names every possible node, but devtmpfs, `/sys/class` and
/// `/proc/{devices,misc}` must not advertise a node whose driver did not
/// initialise (for example audioctl without an HDA controller).
pub fn visible(id: u16) -> bool {
    let Some(d) = info(id) else { return false };
    match d.role {
        ROLE_EVDEV => crate::evdev::present(d.evdev),
        ROLE_DRM | ROLE_DRM_RENDER => crate::drm::present(),
        ROLE_DRM_HW => crate::drm_hw::present(),
        ROLE_AUDIO | ROLE_AUDIOCTL => crate::hda::present(),
        // The ALSA nodes are static devfs rows; without the HDA controller
        // they must not be visible to `/dev` population, `/sys/dev/char` or
        // `/sys/class/sound` resolution.
        ROLE_SND_CONTROL | ROLE_SND_PCM | ROLE_SND_PCM_CAPTURE => crate::hda::present(),
        // The system timer is independent of the codec: it remains available
        // on machines without an Intel HDA controller.
        ROLE_SND_TIMER => true,
        ROLE_MODULE => true,
        _ => true,
    }
}

/// Read readiness for `poll`/`select`/`epoll`.  `offset` is the open
/// description's evdev sequence cursor.
pub fn readiness(id: u16, offset: u64) -> Option<(bool, bool, bool)> {
    let d = info(id)?;
    Some(match d.role {
        ROLE_NULL | ROLE_ZERO | ROLE_FULL => (true, true, false),
        ROLE_RANDOM | ROLE_URANDOM => (true, false, false),
        ROLE_CONSOLE => (crate::keyboard::has_data(), true, false),
        ROLE_TTY => (false, false, false),
        ROLE_PTMX => (false, false, false),
        ROLE_EVDEV => (crate::evdev::pending(d.evdev, offset), false, false),
        ROLE_DRM => (crate::drm::flip_events_pending() != 0, false, false),
        ROLE_DRM_RENDER => (false, false, false),
        ROLE_DRM_HW => (false, false, false),
        ROLE_AUDIO => (false, crate::hda::writable(), false),
        ROLE_AUDIOCTL => (false, true, false),
        ROLE_SND_PCM => (
            crate::alsa::pcm_readable(),
            crate::alsa::pcm_writable(),
            false,
        ),
        ROLE_SND_PCM_CAPTURE => (crate::alsa::capture_readable(), false, false),
        ROLE_SND_CONTROL => (crate::alsa::ctl_pending(), true, false),
        ROLE_SND_TIMER => (crate::alsa::timer_pending(), false, false),
        ROLE_MODULE => (true, true, false),
        _ => (false, false, false),
    })
}

/// Whole bytes available to `FIONREAD`.
pub fn fionread(id: u16, offset: u64) -> usize {
    match info(id).map(|d| d.role) {
        Some(ROLE_EVDEV) => {
            let d = &DEVICES[id as usize];
            crate::evdev::pending_bytes(d.evdev, offset)
        }
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// Device read/write/ioctl, shared by the Linux and native ABI
// ---------------------------------------------------------------------------
//
// These handlers used to live in `linux.rs`.  They are driver contracts, not
// Linux-ABI policy, so the native device descriptors (`FD_DEV`) reuse them.
// Return values use Linux errno numbering; the native syscall layer converts
// them to its own table at the boundary.

const FIONREAD: u32 = 0x541B;
const TIOCGWINSZ: u32 = 0x5413;
const EFAULT: i64 = -14;
const EBADF: i64 = -9;
const EINVAL: i64 = -22;
const ENXIO: i64 = -6;
const ENOSPC: i64 = -28;
const EACCES: i64 = -13;
const EAGAIN: i64 = -11;
const EINTR: i64 = -4;

/// `read(2)` on a character device.  `acc` is the open description's
/// `O_ACCMODE`, `offset` is its mutable object offset (the evdev sequence
/// cursor) and `nonblock` selects `O_NONBLOCK` behaviour.
pub unsafe fn read(
    id: u16,
    acc: u32,
    offset: &mut u64,
    nonblock: bool,
    pml4: u64,
    ptr: u64,
    len: usize,
) -> i64 {
    let Some(d) = info(id) else {
        return EBADF;
    };
    if acc == 1 {
        return EBADF; // opened O_WRONLY
    }
    match d.role {
        ROLE_NULL => 0,
        ROLE_ZERO | ROLE_FULL => {
            // Linux zero_read/full_read produce zeros; one call is bounded so
            // a hostile size cannot pin the CPU.
            let want = len.min(1024 * 1024);
            let zeros = [0u8; 256];
            let mut done = 0usize;
            while done < want {
                let n = (want - done).min(zeros.len());
                if crate::linux::write_user(pml4, ptr + done as u64, &zeros[..n]).is_err() {
                    return EFAULT;
                }
                done += n;
            }
            done as i64
        }
        ROLE_RANDOM | ROLE_URANDOM => {
            // The CSPRNG is always seeded; one read is bounded at 1 MiB.
            let want = len.min(1024 * 1024);
            let mut buf = [0u8; 256];
            let mut done = 0usize;
            while done < want {
                let n = (want - done).min(buf.len());
                crate::random::fill(&mut buf[..n]);
                if crate::linux::write_user(pml4, ptr + done as u64, &buf[..n]).is_err() {
                    return EFAULT;
                }
                done += n;
            }
            done as i64
        }
        ROLE_CONSOLE => {
            // Raw console input (no line discipline).  Blocking reads are
            // bounded so a lost key never hangs the only CPU.
            let deadline = crate::pit::ticks().saturating_add(60_000);
            let mut buf = [0u8; 256];
            loop {
                let want = len.min(buf.len());
                let mut got = 0usize;
                while got < want {
                    match crate::keyboard::try_pop() {
                        Some(b) => {
                            buf[got] = b;
                            got += 1;
                        }
                        None => break,
                    }
                }
                if got != 0 {
                    if crate::linux::write_user(pml4, ptr, &buf[..got]).is_err() {
                        return EFAULT;
                    }
                    return got as i64;
                }
                if nonblock {
                    return EAGAIN;
                }
                if crate::linux::signal_pending() {
                    return EINTR;
                }
                if crate::pit::ticks() >= deadline {
                    return EAGAIN;
                }
                crate::linux::block_ticks(2);
            }
        }
        ROLE_EVDEV => {
            if len < crate::evdev::EVENT_BYTES {
                return EINVAL;
            }
            let deadline = crate::pit::ticks().saturating_add(60_000);
            let mut raw = [0u8; crate::evdev::EVENT_BYTES * 16];
            loop {
                let max = (len / crate::evdev::EVENT_BYTES).min(16);
                let out = &mut raw[..max * crate::evdev::EVENT_BYTES];
                let mut off = *offset;
                let n = crate::evdev::read_events(d.evdev, &mut off, out);
                *offset = off;
                if n != 0 {
                    if crate::linux::write_user(pml4, ptr, &out[..n]).is_err() {
                        return EFAULT;
                    }
                    return n as i64;
                }
                if nonblock {
                    return EAGAIN;
                }
                if crate::linux::signal_pending() {
                    return EINTR;
                }
                if crate::pit::ticks() >= deadline {
                    return EAGAIN;
                }
                crate::linux::block_ticks(2);
            }
        }
        ROLE_AUDIO => {
            // Playback only: there is no ADC/capture path yet.  A zero-length
            // read is still a valid no-op, matching the other devices.
            if len == 0 {
                0
            } else {
                EINVAL
            }
        }
        ROLE_AUDIOCTL => {
            if len == 0 {
                0
            } else {
                EINVAL
            }
        }
        ROLE_SND_CONTROL => crate::alsa::ctl_read(),
        ROLE_SND_TIMER => crate::alsa::timer_read(pml4, ptr, len),
        ROLE_SND_PCM => crate::alsa::pcm_read(),
        ROLE_MODULE => crate::module::dev_read(id, offset, nonblock, pml4, ptr, len),
        ROLE_SND_PCM_CAPTURE => crate::alsa::capture_read(pml4, ptr, len, nonblock),
        ROLE_DRM => {
            // Page-flip / vblank completion events.  A `read(2)` on the card
            // node returns whole `struct drm_event_vblank` records, the
            // documented way a compositor's frame clock learns that a
            // committed buffer reached the scanout.  No events are
            // synthesized when the device has no KMS pipeline.
            if len < crate::drm::DRM_EVENT_BYTES {
                return EINVAL;
            }
            let deadline = crate::pit::ticks().saturating_add(60_000);
            let mut raw = [0u8; crate::drm::DRM_EVENT_BYTES * 8];
            loop {
                let max = (len / crate::drm::DRM_EVENT_BYTES).min(8);
                let n = crate::drm::pop_flip_events(&mut raw, max);
                if n != 0 {
                    if crate::linux::write_user(pml4, ptr, &raw[..n]).is_err() {
                        return EFAULT;
                    }
                    return n as i64;
                }
                if nonblock {
                    return EAGAIN;
                }
                if crate::linux::signal_pending() {
                    return EINTR;
                }
                if crate::pit::ticks() >= deadline {
                    return EAGAIN;
                }
                crate::linux::block_ticks(1);
            }
        }
        ROLE_TTY => ENXIO,
        _ => EINVAL,
    }
}

/// `write(2)` on a character device.
pub unsafe fn write(id: u16, acc: u32, pml4: u64, ptr: u64, len: usize) -> i64 {
    let Some(d) = info(id) else {
        return EBADF;
    };
    if acc == 0 {
        return EBADF; // opened O_RDONLY
    }
    match d.role {
        ROLE_NULL => len as i64,
        ROLE_ZERO => len as i64,
        ROLE_FULL => ENOSPC,
        ROLE_RANDOM | ROLE_URANDOM => EACCES,
        ROLE_CONSOLE => crate::linux::console_write(pml4, ptr, len),
        ROLE_EVDEV => EINVAL,
        ROLE_AUDIO => {
            if len == 0 {
                0
            } else {
                crate::hda::audio::write_user(pml4, ptr, len)
            }
        }
        ROLE_AUDIOCTL => EINVAL,
        ROLE_SND_CONTROL | ROLE_SND_TIMER => EINVAL,
        ROLE_SND_PCM => crate::alsa::pcm_write(),
        ROLE_MODULE => crate::module::dev_write(id, pml4, ptr, len),
        ROLE_SND_PCM_CAPTURE => crate::alsa::capture_write(),
        ROLE_TTY => ENXIO,
        _ => EINVAL,
    }
}

/// `ioctl(2)` on a character device.  `offset` is the open description's
/// evdev sequence cursor.  Covers FIONREAD, evdev, DRM and the console
/// window-size queries; everything else is `ENOTTY`.
pub unsafe fn ioctl(
    id: u16,
    offset: u64,
    cmd: u32,
    arg: u64,
    pml4: u64,
    nonblock: bool,
) -> i64 {
    let Some(d) = info(id) else {
        return -19; // ENODEV
    };
    if cmd == FIONREAD {
        let n = fionread(id, offset);
        if arg == 0 {
            return EFAULT;
        }
        let b = (n.min(i32::MAX as usize) as i32).to_le_bytes();
        return if crate::linux::write_user(pml4, arg, &b).is_err() {
            EFAULT
        } else {
            0
        };
    }
    match d.role {
        ROLE_EVDEV => crate::evdev::ioctl(d.evdev, cmd, arg, pml4),
        ROLE_DRM => crate::drm::ioctl_dev(id as u8, offset, cmd, arg, pml4),
        ROLE_DRM_RENDER => crate::drm::ioctl_dev(id as u8, offset, cmd, arg, pml4),
        ROLE_DRM_HW => crate::drm_hw::ioctl_dev(offset, cmd, arg, pml4),
        ROLE_AUDIO => crate::hda::audio::ioctl_audio(cmd, arg, pml4),
        ROLE_AUDIOCTL => crate::hda::audio::ioctl_control(cmd, arg, pml4),
        ROLE_SND_PCM => crate::alsa::pcm_ioctl(cmd, arg, pml4, nonblock),
        ROLE_SND_PCM_CAPTURE => crate::alsa::capture_ioctl(cmd, arg, pml4, nonblock),
        ROLE_SND_CONTROL => crate::alsa::ctl_ioctl(cmd, arg, pml4),
        ROLE_SND_TIMER => crate::alsa::timer_ioctl(cmd, arg, pml4),
        ROLE_CONSOLE => {
            if cmd == TIOCGWINSZ {
                if arg != 0 {
                    let mut ws = [0u8; 8];
                    ws[0..2].copy_from_slice(&80u16.to_le_bytes());
                    ws[2..4].copy_from_slice(&25u16.to_le_bytes());
                    if crate::linux::write_user(pml4, arg, &ws).is_err() {
                        return EFAULT;
                    }
                }
                0
            } else {
                -25 // ENOTTY
            }
        }
        ROLE_TTY => ENXIO,
        _ => -25, // ENOTTY
    }
}
