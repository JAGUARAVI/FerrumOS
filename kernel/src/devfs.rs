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

pub const PARENT_DEV: u8 = 0;
pub const PARENT_INPUT: u8 = 1;
pub const PARENT_PTS: u8 = 2;
pub const PARENT_DRI: u8 = 3;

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

const DEVICES: [DevInfo; 16] = [
    DevInfo { name: "null", parent: PARENT_DEV, major: 1, minor: 3, mode: 0o20666, role: ROLE_NULL, evdev: NO_EV },
    DevInfo { name: "zero", parent: PARENT_DEV, major: 1, minor: 5, mode: 0o20666, role: ROLE_ZERO, evdev: NO_EV },
    DevInfo { name: "full", parent: PARENT_DEV, major: 1, minor: 7, mode: 0o20666, role: ROLE_FULL, evdev: NO_EV },
    DevInfo { name: "random", parent: PARENT_DEV, major: 1, minor: 8, mode: 0o20666, role: ROLE_RANDOM, evdev: NO_EV },
    DevInfo { name: "urandom", parent: PARENT_DEV, major: 1, minor: 9, mode: 0o20666, role: ROLE_URANDOM, evdev: NO_EV },
    DevInfo { name: "tty", parent: PARENT_DEV, major: 5, minor: 0, mode: 0o20666, role: ROLE_TTY, evdev: NO_EV },
    DevInfo { name: "console", parent: PARENT_DEV, major: 5, minor: 1, mode: 0o20666, role: ROLE_CONSOLE, evdev: NO_EV },
    DevInfo { name: "ptmx", parent: PARENT_DEV, major: 5, minor: 2, mode: 0o20666, role: ROLE_PTMX, evdev: NO_EV },
    DevInfo { name: "ptmx", parent: PARENT_PTS, major: 5, minor: 2, mode: 0o20666, role: ROLE_PTMX, evdev: NO_EV },
    DevInfo { name: "event0", parent: PARENT_INPUT, major: 13, minor: 64, mode: 0o20666, role: ROLE_EVDEV, evdev: 0 },
    DevInfo { name: "event1", parent: PARENT_INPUT, major: 13, minor: 65, mode: 0o20666, role: ROLE_EVDEV, evdev: 1 },
    DevInfo { name: "event2", parent: PARENT_INPUT, major: 13, minor: 66, mode: 0o20666, role: ROLE_EVDEV, evdev: 2 },
    DevInfo { name: "event3", parent: PARENT_INPUT, major: 13, minor: 67, mode: 0o20666, role: ROLE_EVDEV, evdev: 3 },
    DevInfo { name: "event4", parent: PARENT_INPUT, major: 13, minor: 68, mode: 0o20666, role: ROLE_EVDEV, evdev: 4 },
    DevInfo { name: "event5", parent: PARENT_INPUT, major: 13, minor: 69, mode: 0o20666, role: ROLE_EVDEV, evdev: 5 },
    DevInfo { name: "card0", parent: PARENT_DRI, major: 226, minor: 0, mode: 0o20666, role: ROLE_DRM, evdev: NO_EV },
];

const _: () = assert!(FIRST_EVDEV_ID as usize + EVDEV_COUNT as usize + 1 == DEVICES.len());

pub fn info(id: u8) -> Option<&'static DevInfo> {
    DEVICES.get(id as usize)
}

pub fn encode_rdev(major: u16, minor: u16) -> u32 {
    // Linux new_encode_dev / glibc gnu_dev_makedev for values below 4096:256.
    (minor as u32 & 0xff)
        | ((major as u32 & 0xfff) << 8)
        | (((minor as u32) & !0xff) << 12)
}

/// `(mode, rdev, ino)` for a devfs VFS node.  `None` for a normal file.
pub fn stat_node(idx: u16) -> Option<(u32, u32, u64)> {
    let node = vfs::node(idx)?;
    if node.dev == 0 {
        return None;
    }
    if node.is_dir {
        return Some((0o040755, 0, 0x1000 + idx as u64));
    }
    let id = (node.dev - 1) as u8;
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
        if let Ok(n) = rest.parse::<u8>() {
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
    unsafe {
        vfs::mark_dev_dir(input);
        vfs::mark_dev_dir(pts);
        vfs::mark_dev_dir(dri);
    }
    for (i, d) in DEVICES.iter().enumerate() {
        if d.role == ROLE_EVDEV && !crate::evdev::present(d.evdev) {
            continue;
        }
        if d.role == ROLE_DRM && !crate::drm::present() {
            continue;
        }
        let parent = match d.parent {
            PARENT_INPUT => input,
            PARENT_PTS => pts,
            PARENT_DRI => dri,
            _ => dev,
        };
        let name = d.name.as_bytes();
        if unsafe { vfs::create_dev_node(parent, name, i as u8) }.is_none() {
            return Err("out of VFS nodes for /dev");
        }
    }
    // The mount table advertises the synthetic instance.  Path matching skips
    // it deliberately: the nodes live in the in-memory VFS tree.
    mount::add_synthetic("/dev", "devtmpfs", FsKind::Devtmpfs, dev)?;
    Ok(())
}

/// Read readiness for `poll`/`select`/`epoll`.  `offset` is the open
/// description's evdev sequence cursor.
pub fn readiness(id: u8, offset: u64) -> Option<(bool, bool, bool)> {
    let d = info(id)?;
    Some(match d.role {
        ROLE_NULL | ROLE_ZERO | ROLE_FULL => (true, true, false),
        ROLE_RANDOM | ROLE_URANDOM => (true, false, false),
        ROLE_CONSOLE => (crate::keyboard::has_data(), true, false),
        ROLE_TTY => (false, false, false),
        ROLE_PTMX => (false, false, false),
        ROLE_EVDEV => (crate::evdev::pending(d.evdev, offset), false, false),
        ROLE_DRM => (false, false, false),
        _ => (false, false, false),
    })
}

/// Whole bytes available to `FIONREAD`.
pub fn fionread(id: u8, offset: u64) -> usize {
    match info(id).map(|d| d.role) {
        Some(ROLE_EVDEV) => {
            let d = &DEVICES[id as usize];
            crate::evdev::pending_bytes(d.evdev, offset)
        }
        _ => 0,
    }
}
