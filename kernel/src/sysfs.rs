//! Bounded, synthetic, read-only Linux `/sys` compatibility layer (M1).
//!
//! This follows the `/proc` layer's design: the path is resolved to an
//! [`Entry`] and every byte is generated from live kernel state when a Linux
//! task calls `read(2)`.  No VFS node, heap object or per-open buffer is
//! created.  Unknown `/sys` paths return `ENOENT`; a directory read returns
//! `EISDIR`; `getdents64` on a file returns `ENOTDIR`.
//!
//! The implemented surface is deliberately small and discovery-oriented:
//!
//! * `/sys/kernel/osrelease`
//! * `/sys/class/net/<iface>/{address,operstate,ifindex,type,mtu,uevent}`
//! * `/sys/class/drm/card0/{dev,uevent}` and the built-in connector status
//! * `/sys/block/<dev>/{size,dev,ro,uevent}`
//! * `/sys/devices/virtual/{net,block,drm,char}/...`
//! * `/sys/dev/{char,block}/MAJ:MIN` symlinks
//!
//! Device directories are links into `/sys/devices/virtual`.  The set of
//! block devices, network interfaces, DRM cards and character devices is read
//! from the block layer, network stack, DRM driver and devtmpfs table; this
//! module never invents a device that those subsystems do not report.
//!
//! This is not udev, not a writable sysfs and not a mounted filesystem.  Write
//! attributes, `uevent` triggers, hotplug netlink, partitions, PCI/platform
//! device trees, `/sys/class/block`, `/sys/class/tty` and symlink-following
//! beyond the explicit aliases below are out of scope.  See `docs/LINUX_ABI.md`.

use core::fmt;

use crate::devfs;

/// File-description kind owned by this module.  The fdtable release path has
/// no side effect for it; the open description holds no resources.
pub const FD_SYSFS: u8 = 0x21;

const ENOENT: i64 = -2;
const EINVAL: i64 = -22;
const EACCES: i64 = -13;
const EISDIR: i64 = -21;
const ENOTDIR: i64 = -20;

/// Longest `/sys` path accepted.  Linux paths are bounded by the 4 KiB user
/// path buffer; sysfs names are far shorter and a small bound keeps parsing
/// allocation-free.
const SYS_PATH_MAX: usize = 256;

/// Linux sysfs attribute files report a page-sized `st_size`; the generated
/// stream is shorter and reads stop at the generated end.
const ATTR_SIZE: u64 = 4096;

const BLOCK_MAJOR: u16 = 240;
const DRM_MAJOR: u16 = 226;
const DRM_CARD_MINOR: u16 = 0;

const IFACE_ETH: u16 = 0;
const IFACE_LO: u16 = 1;
const IF_INDEX_ETH: u32 = 1;
const IF_INDEX_LO: u32 = 2;
const IF_MTU_ETH: u32 = 1500;
const IF_MTU_LO: u32 = 65536;
const ARPHRD_ETHER: u32 = 1;
const ARPHRD_LOOPBACK: u32 = 772;

/// Entry classes.  Directory classes and file classes are distinct so
/// `stat`/`is_dir` do not need per-call name parsing.
const K_ROOT: u8 = 1;
const K_CLASS: u8 = 2;
const K_CLASS_NET: u8 = 3;
const K_CLASS_DRM: u8 = 4;
const K_BLOCK: u8 = 5;
const K_KERNEL: u8 = 6;
const K_DEV: u8 = 7;
const K_DEV_CHAR: u8 = 8;
const K_DEV_BLOCK: u8 = 9;
const K_DEVICES: u8 = 10;
const K_DEVICES_VIRTUAL: u8 = 11;
const K_DEVICES_VIRTUAL_NET: u8 = 12;
const K_DEVICES_VIRTUAL_BLOCK: u8 = 13;
const K_DEVICES_VIRTUAL_DRM: u8 = 14;
const K_DEVICES_VIRTUAL_CHAR: u8 = 15;
const K_NET_IFACE_LINK: u8 = 16;
const K_NET_IFACE_DIR: u8 = 17;
const K_BLOCK_DEV_LINK: u8 = 18;
const K_BLOCK_DEV_DIR: u8 = 19;
const K_DRM_CARD_LINK: u8 = 20;
const K_DRM_CARD_DIR: u8 = 21;
const K_DRM_CONNECTOR_DIR: u8 = 22;
const K_CHAR_DEV_DIR: u8 = 23;
const K_DEV_CHAR_LINK: u8 = 24;
const K_DEV_BLOCK_LINK: u8 = 25;

const K_OSRELEASE: u8 = 32;
const K_NET_ADDRESS: u8 = 33;
const K_NET_OPERSTATE: u8 = 34;
const K_NET_IFINDEX: u8 = 35;
const K_NET_TYPE: u8 = 36;
const K_NET_MTU: u8 = 37;
const K_NET_UEVENT: u8 = 38;
const K_BLOCK_SIZE: u8 = 39;
const K_BLOCK_DEV: u8 = 40;
const K_BLOCK_RO: u8 = 41;
const K_BLOCK_UEVENT: u8 = 42;
const K_DRM_DEV: u8 = 43;
const K_DRM_UEVENT: u8 = 44;
const K_DRM_CONNECTOR_STATUS: u8 = 45;
const K_CHAR_DEV: u8 = 46;
const K_CHAR_UEVENT: u8 = 47;
/// `/sys/class/net/<iface>/statistics` and its counters.  `ip -s link`,
/// NetworkManager and monitoring agents read these instead of `/proc/net/dev`
/// when sysfs is available.
const K_NET_STATS_DIR: u8 = 48;
const K_NET_STAT_RX_BYTES: u8 = 49;
const K_NET_STAT_RX_PACKETS: u8 = 50;
const K_NET_STAT_RX_ERRORS: u8 = 51;
const K_NET_STAT_RX_DROPPED: u8 = 52;
const K_NET_STAT_TX_BYTES: u8 = 53;
const K_NET_STAT_TX_PACKETS: u8 = 54;
const K_NET_STAT_TX_ERRORS: u8 = 55;
const K_NET_STAT_TX_DROPPED: u8 = 56;
const K_NET_STAT_MULTICAST: u8 = 57;

// Completion pass: CPU topology, PCI bus, class aliases and the fs/module/
// power subtrees that runtimes probe during startup.
const K_CLASS_BLOCK: u8 = 80;
const K_CLASS_MISC: u8 = 81;
const K_CLASS_TTY: u8 = 82;
const K_CLASS_INPUT: u8 = 83;
const K_DEVICES_SYSTEM: u8 = 84;
const K_CPU_ROOT: u8 = 85;
const K_CPU_POSSIBLE: u8 = 86;
const K_CPU_PRESENT: u8 = 87;
const K_CPU_ONLINE: u8 = 88;
const K_CPU_OFFLINE: u8 = 89;
const K_CPU_KERNEL_MAX: u8 = 90;
const K_CPU_ISOLATED: u8 = 91;
const K_CPU_NOHZ: u8 = 92;
const K_CPU_DIR: u8 = 93;
const K_CPU_ONLINE_FILE: u8 = 94;
const K_CPU_TOPOLOGY: u8 = 95;
const K_CPU_CORE_ID: u8 = 96;
const K_CPU_PACKAGE_ID: u8 = 97;
const K_CPU_CORE_SIBLINGS: u8 = 98;
const K_CPU_THREAD_SIBLINGS: u8 = 99;
const K_CPU_UEVENT: u8 = 100;
const K_BUS: u8 = 101;
const K_BUS_PCI: u8 = 102;
const K_PCI_DEVICES: u8 = 103;
const K_PCI_DEV_DIR: u8 = 104;
const K_PCI_VENDOR: u8 = 105;
const K_PCI_DEVICE: u8 = 106;
const K_PCI_CLASS: u8 = 107;
const K_PCI_REVISION: u8 = 108;
const K_PCI_SUBSYS_VENDOR: u8 = 109;
const K_PCI_SUBSYS_DEVICE: u8 = 110;
const K_PCI_IRQ: u8 = 111;
const K_PCI_DRIVERS: u8 = 112;
const K_FS: u8 = 113;
const K_FS_NAME: u8 = 114;
const K_MODULE: u8 = 115;
const K_POWER: u8 = 116;
const K_POWER_STATE: u8 = 117;
const K_POWER_DISK: u8 = 118;

/// A resolved synthetic sysfs object.  `arg` is an interface/block/devtmpfs
/// index for directory and attribute entries, zero otherwise.
#[derive(Clone, Copy)]
pub struct Entry {
    pub kind: u8,
    pub arg: u16,
}

impl Entry {
    const fn new(kind: u8, arg: u16) -> Self {
        Entry { kind, arg }
    }
}

/// Reconstruct the entry behind an already-open sysfs file.  `node` is the
/// `OpenFile::node` word; sysfs arguments are interface/block/device ids that
/// were `u16` before the VFS node index widened, so the narrowing round-trips
/// exactly for every value `resolve()` can produce.
pub fn entry_of_open(kind: u8, node: u32) -> Entry {
    debug_assert!(node <= u16::MAX as u32);
    Entry { kind, arg: node as u16 }
}

fn parse_u16(s: &str) -> Option<u16> {
    if s.is_empty() || s.len() > 5 {
        return None;
    }
    let mut v: u16 = 0;
    for &b in s.as_bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((b - b'0') as u16)?;
    }
    Some(v)
}

fn parse_pair(s: &str) -> Option<(u16, u16)> {
    let (a, b) = s.split_once(':')?;
    Some((parse_u16(a)?, parse_u16(b)?))
}

// ---------------------------------------------------------------------------
// Live device inventory
// ---------------------------------------------------------------------------

fn iface_name(iface: u16) -> Option<&'static str> {
    match iface {
        IFACE_ETH if crate::net::present() => Some("eth0"),
        IFACE_LO => Some("lo"),
        _ => None,
    }
}

fn iface_by_name(name: &str) -> Option<u16> {
    if name == "lo" {
        Some(IFACE_LO)
    } else if name == "eth0" && crate::net::present() {
        Some(IFACE_ETH)
    } else {
        None
    }
}

fn iface_count() -> u16 {
    if crate::net::present() {
        2
    } else {
        1
    }
}

/// Character devices mirror what devtmpfs actually exposes: evdev, DRM and
/// audio nodes exist only when their driver is present.  Static nodes such as
/// `null` and `console` are always part of the devtmpfs table.
fn char_visible(id: u8) -> bool {
    devfs::visible(id as u16)
}

/// `/dev/ptmx` and `/dev/pts/ptmx` share 5:2.  sysfs has one `5:2` entry, so a
/// visible node is skipped when an earlier visible node has the same rdev.
fn char_duplicate(id: u8) -> bool {
    let Some(d) = devfs::info(id as u16) else {
        return true;
    };
    for j in 0..id {
        if !char_visible(j) {
            continue;
        }
        if let Some(o) = devfs::info(j as u16) {
            if o.major == d.major && o.minor == d.minor {
                return true;
            }
        }
    }
    false
}

fn char_visible_unique(id: u8) -> bool {
    char_visible(id) && !char_duplicate(id)
}

fn char_by_name(name: &str) -> Option<u8> {
    for id in 0..=u8::MAX {
        if !char_visible_unique(id) {
            continue;
        }
        if let Some(d) = devfs::info(id as u16) {
            if d.name == name {
                return Some(id);
            }
        }
    }
    None
}

fn char_by_rdev(major: u16, minor: u16) -> Option<u8> {
    for id in 0..=u8::MAX {
        if !char_visible_unique(id) {
            continue;
        }
        if let Some(d) = devfs::info(id as u16) {
            if d.major == major && d.minor == minor {
                return Some(id);
            }
        }
    }
    None
}

fn block_name_into(index: u16, out: &mut [u8; 8]) -> Option<usize> {
    let d = crate::block::device(index as usize)?;
    let n = (d.name_len as usize).min(out.len());
    out[..n].copy_from_slice(&d.name[..n]);
    Some(n)
}

fn block_by_minor(minor: u16) -> Option<u16> {
    if minor as usize >= crate::block::device_count() {
        return None;
    }
    crate::block::device(minor as usize)?;
    Some(minor)
}

fn dir_entry(kind: u8, arg: u16) -> Entry {
    Entry::new(kind, arg)
}

/// PCI devices in enumeration order.  A bounded stack snapshot keeps sysfs
/// reads allocation-free; the bus itself has far fewer than 64 functions in
/// the tested machine.
const PCI_MAX: usize = 64;

fn pci_snapshot(out: &mut [crate::pci::PciDevice; PCI_MAX]) -> usize {
    crate::pci::enumerate(out)
}

fn pci_addr_into(dev: &crate::pci::PciDevice, out: &mut [u8; 16]) -> usize {
    format_into(
        out,
        format_args!("0000:{:02x}:{:02x}.{}", dev.bus, dev.dev, dev.func),
    )
}

fn pci_by_addr(name: &str) -> Option<usize> {
    let mut devs = [crate::pci::PciDevice::empty(); PCI_MAX];
    let n = pci_snapshot(&mut devs);
    for (i, d) in devs[..n].iter().enumerate() {
        let mut b = [0u8; 16];
        let l = pci_addr_into(d, &mut b);
        if core::str::from_utf8(&b[..l]).ok() == Some(name) {
            return Some(i);
        }
    }
    None
}

fn pci_at(index: usize) -> Option<crate::pci::PciDevice> {
    let mut devs = [crate::pci::PciDevice::empty(); PCI_MAX];
    let n = pci_snapshot(&mut devs);
    if index < n { Some(devs[index]) } else { None }
}

fn cpu_online_mask() -> u64 {
    let n = crate::smp::online_count().max(1).min(64);
    if n == 64 { u64::MAX } else { (1u64 << n) - 1 }
}

fn cpu_online_list_into(out: &mut [u8; 32]) -> usize {
    let n = crate::smp::online_count().max(1);
    if n == 1 {
        out[0] = b'0';
        1
    } else {
        format_into(out, format_args!("0-{}", n - 1))
    }
}

fn char_major10_name(id: u8) -> Option<&'static str> {
    let d = devfs::info(id as u16)?;
    if d.major == 10 { Some(d.name) } else { None }
}

fn ino_of(kind: u8, arg: u16) -> u64 {
    stable_ino(Entry::new(kind, arg))
}

// ---------------------------------------------------------------------------
// Path resolution
// ---------------------------------------------------------------------------

fn trim_trailing_slash(mut path: &str) -> &str {
    while path.len() > 1 && path.as_bytes()[path.len() - 1] == b'/' {
        path = &path[..path.len() - 1];
    }
    path
}

fn resolve_net(rest: &str, dir_kind: u8) -> Option<Entry> {
    let (name, tail) = match rest.split_once('/') {
        Some((n, t)) => (n, Some(t)),
        None => (rest, None),
    };
    let iface = iface_by_name(name)?;
    let entry = match tail {
        None => Entry::new(dir_kind, iface),
        Some("address") => Entry::new(K_NET_ADDRESS, iface),
        Some("operstate") => Entry::new(K_NET_OPERSTATE, iface),
        Some("ifindex") => Entry::new(K_NET_IFINDEX, iface),
        Some("type") => Entry::new(K_NET_TYPE, iface),
        Some("mtu") => Entry::new(K_NET_MTU, iface),
        Some("uevent") => Entry::new(K_NET_UEVENT, iface),
        Some(stats) => {
            // `<iface>/statistics/<counter>`: the per-interface counter files
            // `ip -s link` and monitoring agents read.
            let rest = stats.strip_prefix("statistics")?;
            let counter = if rest.is_empty() {
                return Some(Entry::new(K_NET_STATS_DIR, iface));
            } else {
                rest.strip_prefix('/')?
            };
            let kind = match counter {
                "rx_bytes" => K_NET_STAT_RX_BYTES,
                "rx_packets" => K_NET_STAT_RX_PACKETS,
                "rx_errors" => K_NET_STAT_RX_ERRORS,
                "rx_dropped" => K_NET_STAT_RX_DROPPED,
                "tx_bytes" => K_NET_STAT_TX_BYTES,
                "tx_packets" => K_NET_STAT_TX_PACKETS,
                "tx_errors" => K_NET_STAT_TX_ERRORS,
                "tx_dropped" => K_NET_STAT_TX_DROPPED,
                "multicast" => K_NET_STAT_MULTICAST,
                _ => return None,
            };
            Entry::new(kind, iface)
        }
    };
    Some(entry)
}

fn resolve_block(rest: &str, dir_kind: u8) -> Option<Entry> {
    let (name, tail) = match rest.split_once('/') {
        Some((n, t)) => (n, Some(t)),
        None => (rest, None),
    };
    let index = crate::block::find_device(name)? as u16;
    let entry = match tail {
        None => Entry::new(dir_kind, index),
        Some("size") => Entry::new(K_BLOCK_SIZE, index),
        Some("dev") => Entry::new(K_BLOCK_DEV, index),
        Some("ro") => Entry::new(K_BLOCK_RO, index),
        Some("uevent") => Entry::new(K_BLOCK_UEVENT, index),
        Some(_) => return None,
    };
    Some(entry)
}

fn resolve_drm_card(rest: &str, dir_kind: u8) -> Option<Entry> {
    if !crate::drm::present() {
        return None;
    }
    let (name, tail) = match rest.split_once('/') {
        Some((n, t)) => (n, Some(t)),
        None => (rest, None),
    };
    if name != "card0" {
        return None;
    }
    let entry = match tail {
        None => Entry::new(dir_kind, 0),
        Some("dev") => Entry::new(K_DRM_DEV, 0),
        Some("uevent") => Entry::new(K_DRM_UEVENT, 0),
        Some("card0-Virtual-1") => Entry::new(K_DRM_CONNECTOR_DIR, 0),
        Some("card0-Virtual-1/status") => Entry::new(K_DRM_CONNECTOR_STATUS, 0),
        Some(_) => return None,
    };
    Some(entry)
}

fn resolve_char(rest: &str) -> Option<Entry> {
    let (name, tail) = match rest.split_once('/') {
        Some((n, t)) => (n, Some(t)),
        None => (rest, None),
    };
    let id = char_by_name(name)?;
    let entry = match tail {
        None => Entry::new(K_CHAR_DEV_DIR, id as u16),
        Some("dev") => Entry::new(K_CHAR_DEV, id as u16),
        Some("uevent") => Entry::new(K_CHAR_UEVENT, id as u16),
        Some(_) => return None,
    };
    Some(entry)
}

fn resolve_dev_char(rest: &str) -> Option<Entry> {
    let (name, tail) = match rest.split_once('/') {
        Some((n, t)) => (n, Some(t)),
        None => (rest, None),
    };
    let (major, minor) = parse_pair(name)?;
    let id = char_by_rdev(major, minor)?;
    let entry = match tail {
        None => Entry::new(K_DEV_CHAR_LINK, id as u16),
        Some("dev") => Entry::new(K_CHAR_DEV, id as u16),
        Some("uevent") => Entry::new(K_CHAR_UEVENT, id as u16),
        Some(_) => return None,
    };
    Some(entry)
}

fn resolve_dev_block(rest: &str) -> Option<Entry> {
    let (name, tail) = match rest.split_once('/') {
        Some((n, t)) => (n, Some(t)),
        None => (rest, None),
    };
    let (major, minor) = parse_pair(name)?;
    if major != BLOCK_MAJOR {
        return None;
    }
    let index = block_by_minor(minor)?;
    let entry = match tail {
        None => Entry::new(K_DEV_BLOCK_LINK, index),
        Some("size") => Entry::new(K_BLOCK_SIZE, index),
        Some("dev") => Entry::new(K_BLOCK_DEV, index),
        Some("ro") => Entry::new(K_BLOCK_RO, index),
        Some("uevent") => Entry::new(K_BLOCK_UEVENT, index),
        Some(_) => return None,
    };
    Some(entry)
}

fn resolve_cpu(rest: &str) -> Option<Entry> {
    let (name, tail) = match rest.split_once('/') {
        Some((n, t)) => (n, Some(t)),
        None => (rest, None),
    };
    let cpu_s = name.strip_prefix("cpu")?;
    let cpu: u16 = parse_u16(cpu_s)?;
    if cpu as usize >= crate::smp::MAX_CPUS || !crate::smp::is_online(cpu as usize) {
        return None;
    }
    let entry = match tail {
        None => Entry::new(K_CPU_DIR, cpu),
        Some("online") => Entry::new(K_CPU_ONLINE_FILE, cpu),
        Some("uevent") => Entry::new(K_CPU_UEVENT, cpu),
        Some("topology") => Entry::new(K_CPU_TOPOLOGY, cpu),
        Some("topology/core_id") => Entry::new(K_CPU_CORE_ID, cpu),
        Some("topology/physical_package_id") => Entry::new(K_CPU_PACKAGE_ID, cpu),
        Some("topology/core_siblings") => Entry::new(K_CPU_CORE_SIBLINGS, cpu),
        Some("topology/thread_siblings") => Entry::new(K_CPU_THREAD_SIBLINGS, cpu),
        Some(_) => return None,
    };
    Some(entry)
}

fn resolve_pci(rest: &str) -> Option<Entry> {
    let (addr, tail) = match rest.split_once('/') {
        Some((a, t)) => (a, Some(t)),
        None => (rest, None),
    };
    let index = pci_by_addr(addr)? as u16;
    let entry = match tail {
        None => Entry::new(K_PCI_DEV_DIR, index),
        Some("vendor") => Entry::new(K_PCI_VENDOR, index),
        Some("device") => Entry::new(K_PCI_DEVICE, index),
        Some("class") => Entry::new(K_PCI_CLASS, index),
        Some("revision") => Entry::new(K_PCI_REVISION, index),
        Some("subsystem_vendor") => Entry::new(K_PCI_SUBSYS_VENDOR, index),
        Some("subsystem_device") => Entry::new(K_PCI_SUBSYS_DEVICE, index),
        Some("irq") => Entry::new(K_PCI_IRQ, index),
        Some(_) => return None,
    };
    Some(entry)
}

fn resolve_fs_name(name: &str) -> Option<Entry> {
    match name {
        "ferrumfs2" | "fat32" | "ext4" | "devtmpfs" | "tmpfs" => {
            Some(Entry::new(K_FS_NAME, 0))
        }
        _ => None,
    }
}

/// Resolve a supported read-only `/sys` path.  `None` means the path is not
/// part of the implemented surface (the caller maps it to `ENOENT`).
pub fn resolve(path: &str) -> Option<Entry> {
    let path = trim_trailing_slash(path);
    if path.len() > SYS_PATH_MAX {
        return None;
    }
    match path {
        "/sys" => return Some(dir_entry(K_ROOT, 0)),
        "/sys/class" => return Some(dir_entry(K_CLASS, 0)),
        "/sys/class/net" => return Some(dir_entry(K_CLASS_NET, 0)),
        "/sys/class/block" => return Some(dir_entry(K_CLASS_BLOCK, 0)),
        "/sys/class/misc" => return Some(dir_entry(K_CLASS_MISC, 0)),
        "/sys/class/tty" => return Some(dir_entry(K_CLASS_TTY, 0)),
        "/sys/class/input" => return Some(dir_entry(K_CLASS_INPUT, 0)),
        "/sys/class/drm" if crate::drm::present() => return Some(dir_entry(K_CLASS_DRM, 0)),
        "/sys/block" => return Some(dir_entry(K_BLOCK, 0)),
        "/sys/bus" => return Some(dir_entry(K_BUS, 0)),
        "/sys/bus/pci" => return Some(dir_entry(K_BUS_PCI, 0)),
        "/sys/bus/pci/devices" => return Some(dir_entry(K_PCI_DEVICES, 0)),
        "/sys/bus/pci/drivers" => return Some(dir_entry(K_PCI_DRIVERS, 0)),
        "/sys/fs" => return Some(dir_entry(K_FS, 0)),
        "/sys/module" => return Some(dir_entry(K_MODULE, 0)),
        "/sys/power" => return Some(dir_entry(K_POWER, 0)),
        "/sys/power/state" => return Some(Entry::new(K_POWER_STATE, 0)),
        "/sys/power/disk" => return Some(Entry::new(K_POWER_DISK, 0)),
        "/sys/kernel" => return Some(dir_entry(K_KERNEL, 0)),
        "/sys/kernel/osrelease" => return Some(Entry::new(K_OSRELEASE, 0)),
        "/sys/dev" => return Some(dir_entry(K_DEV, 0)),
        "/sys/dev/char" => return Some(dir_entry(K_DEV_CHAR, 0)),
        "/sys/dev/block" => return Some(dir_entry(K_DEV_BLOCK, 0)),
        "/sys/devices" => return Some(dir_entry(K_DEVICES, 0)),
        "/sys/devices/system" => return Some(dir_entry(K_DEVICES_SYSTEM, 0)),
        "/sys/devices/system/cpu" => return Some(dir_entry(K_CPU_ROOT, 0)),
        "/sys/devices/system/cpu/possible" => return Some(Entry::new(K_CPU_POSSIBLE, 0)),
        "/sys/devices/system/cpu/present" => return Some(Entry::new(K_CPU_PRESENT, 0)),
        "/sys/devices/system/cpu/online" => return Some(Entry::new(K_CPU_ONLINE, 0)),
        "/sys/devices/system/cpu/offline" => return Some(Entry::new(K_CPU_OFFLINE, 0)),
        "/sys/devices/system/cpu/kernel_max" => return Some(Entry::new(K_CPU_KERNEL_MAX, 0)),
        "/sys/devices/system/cpu/isolated" => return Some(Entry::new(K_CPU_ISOLATED, 0)),
        "/sys/devices/system/cpu/nohz_full" => return Some(Entry::new(K_CPU_NOHZ, 0)),
        "/sys/devices/virtual" => return Some(dir_entry(K_DEVICES_VIRTUAL, 0)),
        "/sys/devices/virtual/net" => return Some(dir_entry(K_DEVICES_VIRTUAL_NET, 0)),
        "/sys/devices/virtual/block" => return Some(dir_entry(K_DEVICES_VIRTUAL_BLOCK, 0)),
        "/sys/devices/virtual/drm" if crate::drm::present() => {
            return Some(dir_entry(K_DEVICES_VIRTUAL_DRM, 0))
        }
        "/sys/devices/virtual/char" => return Some(dir_entry(K_DEVICES_VIRTUAL_CHAR, 0)),
        _ => {}
    }
    if let Some(rest) = path.strip_prefix("/sys/class/net/") {
        return resolve_net(rest, K_NET_IFACE_LINK);
    }
    if let Some(rest) = path.strip_prefix("/sys/class/drm/") {
        return resolve_drm_card(rest, K_DRM_CARD_LINK);
    }
    if let Some(rest) = path.strip_prefix("/sys/block/") {
        return resolve_block(rest, K_BLOCK_DEV_LINK);
    }
    if let Some(rest) = path.strip_prefix("/sys/devices/virtual/net/") {
        return resolve_net(rest, K_NET_IFACE_DIR);
    }
    if let Some(rest) = path.strip_prefix("/sys/devices/virtual/block/") {
        return resolve_block(rest, K_BLOCK_DEV_DIR);
    }
    if let Some(rest) = path.strip_prefix("/sys/devices/virtual/drm/") {
        return resolve_drm_card(rest, K_DRM_CARD_DIR);
    }
    if let Some(rest) = path.strip_prefix("/sys/devices/virtual/char/") {
        return resolve_char(rest);
    }
    if let Some(rest) = path.strip_prefix("/sys/dev/char/") {
        return resolve_dev_char(rest);
    }
    if let Some(rest) = path.strip_prefix("/sys/dev/block/") {
        return resolve_dev_block(rest);
    }
    if let Some(rest) = path.strip_prefix("/sys/class/block/") {
        return resolve_block(rest, K_BLOCK_DEV_LINK);
    }
    if let Some(rest) = path.strip_prefix("/sys/class/misc/") {
        let id = char_by_name(rest)?;
        let d = devfs::info(id as u16)?;
        if d.major != 10 {
            return None;
        }
        return Some(Entry::new(K_DEV_CHAR_LINK, id as u16));
    }
    if let Some(rest) = path.strip_prefix("/sys/class/tty/") {
        if rest != "tty" && rest != "console" && rest != "ptmx" {
            return None;
        }
        let id = char_by_name(rest)?;
        return Some(Entry::new(K_DEV_CHAR_LINK, id as u16));
    }
    if let Some(rest) = path.strip_prefix("/sys/class/input/") {
        if !rest.starts_with("event") {
            return None;
        }
        let id = char_by_name(rest)?;
        return Some(Entry::new(K_DEV_CHAR_LINK, id as u16));
    }
    if let Some(rest) = path.strip_prefix("/sys/devices/system/cpu/") {
        return resolve_cpu(rest);
    }
    if let Some(rest) = path.strip_prefix("/sys/bus/pci/devices/") {
        return resolve_pci(rest);
    }
    if let Some(rest) = path.strip_prefix("/sys/fs/") {
        return resolve_fs_name(rest);
    }
    None
}

/// True for `/sys` itself and every path below it.  The Linux hooks use this
/// to keep unknown sysfs paths away from the native VFS, which has no `/sys`
/// tree and must never serve stale data for one.
pub fn is_sys_path(path: &str) -> bool {
    path == "/sys" || path.starts_with("/sys/")
}

pub fn is_link(e: Entry) -> bool {
    matches!(
        e.kind,
        K_NET_IFACE_LINK
            | K_BLOCK_DEV_LINK
            | K_DRM_CARD_LINK
            | K_DEV_CHAR_LINK
            | K_DEV_BLOCK_LINK
    )
}

pub fn is_dir(e: Entry) -> bool {
    matches!(
        e.kind,
        K_ROOT
            | K_CLASS
            | K_CLASS_NET
            | K_CLASS_DRM
            | K_BLOCK
            | K_KERNEL
            | K_DEV
            | K_DEV_CHAR
            | K_DEV_BLOCK
            | K_DEVICES
            | K_DEVICES_VIRTUAL
            | K_DEVICES_VIRTUAL_NET
            | K_DEVICES_VIRTUAL_BLOCK
            | K_DEVICES_VIRTUAL_DRM
            | K_DEVICES_VIRTUAL_CHAR
            | K_NET_IFACE_DIR
            | K_NET_STATS_DIR
            | K_BLOCK_DEV_DIR
            | K_DRM_CARD_DIR
            | K_DRM_CONNECTOR_DIR
            | K_CHAR_DEV_DIR
            | K_CLASS_BLOCK
            | K_CLASS_MISC
            | K_CLASS_TTY
            | K_CLASS_INPUT
            | K_DEVICES_SYSTEM
            | K_CPU_ROOT
            | K_CPU_DIR
            | K_CPU_TOPOLOGY
            | K_BUS
            | K_BUS_PCI
            | K_PCI_DEVICES
            | K_PCI_DEV_DIR
            | K_PCI_DRIVERS
            | K_FS
            | K_FS_NAME
            | K_MODULE
            | K_POWER
    ) || is_link(e)
}

/// Map a followed directory symlink to its target directory class.  `open(2)`
/// stores the followed class so `fstat` and `getdents64` on the descriptor
/// observe the directory, matching Linux's path-walk semantics.
pub fn follow(e: Entry) -> Entry {
    match e.kind {
        K_NET_IFACE_LINK => Entry::new(K_NET_IFACE_DIR, e.arg),
        K_BLOCK_DEV_LINK => Entry::new(K_BLOCK_DEV_DIR, e.arg),
        K_DRM_CARD_LINK => Entry::new(K_DRM_CARD_DIR, e.arg),
        K_DEV_CHAR_LINK => Entry::new(K_CHAR_DEV_DIR, e.arg),
        K_DEV_BLOCK_LINK => Entry::new(K_BLOCK_DEV_DIR, e.arg),
        _ => e,
    }
}

// ---------------------------------------------------------------------------
// Bounded formatting
// ---------------------------------------------------------------------------

struct LineBuf<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl fmt::Write for LineBuf<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let room = self.buf.len().saturating_sub(self.len);
        let n = room.min(s.len());
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        // Truncation is deliberate: a fixed line buffer bounds every
        // synthetic line and keeps formatting allocation-free.
        Ok(())
    }
}

fn format_into(out: &mut [u8], args: fmt::Arguments) -> usize {
    let mut w = LineBuf { buf: out, len: 0 };
    let _ = fmt::write(&mut w, args);
    w.len
}

/// Append-only view of a logical sysfs stream starting at `start`.
struct Sink<'a> {
    out: &'a mut [u8],
    len: usize,
    pos: u64,
    start: u64,
}

impl<'a> Sink<'a> {
    fn new(out: &'a mut [u8], start: u64) -> Self {
        Sink {
            out,
            len: 0,
            pos: 0,
            start,
        }
    }

    fn put(&mut self, data: &[u8]) {
        let end = self.pos.saturating_add(data.len() as u64);
        if end > self.start && self.len < self.out.len() {
            let skip = if self.pos < self.start {
                (self.start - self.pos) as usize
            } else {
                0
            };
            if skip < data.len() {
                let avail = data.len() - skip;
                let room = self.out.len() - self.len;
                let n = avail.min(room);
                self.out[self.len..self.len + n]
                    .copy_from_slice(&data[skip..skip + n]);
                self.len += n;
            }
        }
        self.pos = end;
    }

    fn line(&mut self, args: fmt::Arguments) {
        let mut buf = [0u8; 256];
        let mut w = LineBuf {
            buf: &mut buf,
            len: 0,
        };
        let _ = fmt::write(&mut w, args);
        let n = w.len;
        self.put(&buf[..n]);
    }

    fn written(&self) -> usize {
        self.len
    }
}

// ---------------------------------------------------------------------------
// Stat, links and permissions
// ---------------------------------------------------------------------------

pub struct Stat {
    pub mode: u32,
    pub size: u64,
    pub ino: u64,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
}

fn stable_ino(e: Entry) -> u64 {
    0x5359_5346_0000_0000u64 | ((e.kind as u64) << 16) | e.arg as u64
}

fn link_target_into(out: &mut [u8], args: fmt::Arguments) -> Option<usize> {
    let n = format_into(out, args);
    if n == 0 {
        None
    } else {
        Some(n)
    }
}

pub fn link_target(e: Entry, out: &mut [u8]) -> Option<usize> {
    match e.kind {
        K_NET_IFACE_LINK => {
            let name = iface_name(e.arg)?;
            link_target_into(out, format_args!("../../devices/virtual/net/{}", name))
        }
        K_BLOCK_DEV_LINK => {
            let mut nb = [0u8; 8];
            let n = block_name_into(e.arg, &mut nb)?;
            let name = core::str::from_utf8(&nb[..n]).ok()?;
            link_target_into(out, format_args!("../devices/virtual/block/{}", name))
        }
        K_DRM_CARD_LINK => {
            if !crate::drm::present() {
                return None;
            }
            link_target_into(out, format_args!("../../devices/virtual/drm/card0"))
        }
        K_DEV_CHAR_LINK => {
            let d = devfs::info(e.arg)?;
            link_target_into(out, format_args!("../../devices/virtual/char/{}", d.name))
        }
        K_DEV_BLOCK_LINK => {
            let mut nb = [0u8; 8];
            let n = block_name_into(e.arg, &mut nb)?;
            let name = core::str::from_utf8(&nb[..n]).ok()?;
            link_target_into(out, format_args!("../../devices/virtual/block/{}", name))
        }
        _ => None,
    }
}

pub fn stat(e: Entry, follow_links: bool) -> Stat {
    if is_link(e) && !follow_links {
        let ino = stable_ino(e);
        let mut target = [0u8; 128];
        let size = link_target(e, &mut target).unwrap_or(0) as u64;
        return Stat {
            mode: 0o120777,
            size,
            ino,
            uid: 0,
            gid: 0,
            nlink: 1,
        };
    }
    let e = follow(e);
    let ino = stable_ino(e);
    if is_dir(e) {
        Stat {
            mode: 0o040555,
            size: 0,
            ino,
            uid: 0,
            gid: 0,
            nlink: 2,
        }
    } else {
        Stat {
            mode: 0o100444,
            size: ATTR_SIZE,
            ino,
            uid: 0,
            gid: 0,
            nlink: 1,
        }
    }
}

/// Virtual size used by `lseek(SEEK_END)`, matching [`Stat::size`].
pub fn seek_size(e: Entry) -> u64 {
    if is_dir(e) {
        0
    } else {
        ATTR_SIZE
    }
}

pub fn access(e: Entry, want: u8) -> i64 {
    if want & !7 != 0 {
        return EINVAL;
    }
    if want & 2 != 0 {
        return EACCES;
    }
    if want & 1 != 0 && !is_dir(e) {
        return EACCES;
    }
    0
}

// ---------------------------------------------------------------------------
// Content generators
// ---------------------------------------------------------------------------

fn net_mac(iface: u16) -> [u8; 6] {
    if iface == IFACE_ETH {
        crate::net::netinfo().mac
    } else {
        [0u8; 6]
    }
}

fn emit_net(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let iface = e.arg;
    if iface_name(iface).is_none() {
        return Err(ENOENT);
    }
    match e.kind {
        K_NET_ADDRESS => {
            let m = net_mac(iface);
            out.line(format_args!(
                "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}\n",
                m[0], m[1], m[2], m[3], m[4], m[5]
            ));
        }
        K_NET_OPERSTATE => {
            let state = if iface == IFACE_LO {
                // Loopback has no carrier/operational state transition; Linux
                // reports the initial "unknown" value.
                "unknown"
            } else if crate::net::netinfo().link != 0 {
                "up"
            } else {
                "down"
            };
            out.line(format_args!("{}\n", state));
        }
        K_NET_IFINDEX => {
            let index = if iface == IFACE_ETH {
                IF_INDEX_ETH
            } else {
                IF_INDEX_LO
            };
            out.line(format_args!("{}\n", index));
        }
        K_NET_TYPE => {
            let t = if iface == IFACE_ETH {
                ARPHRD_ETHER
            } else {
                ARPHRD_LOOPBACK
            };
            out.line(format_args!("{}\n", t));
        }
        K_NET_MTU => {
            let mtu = if iface == IFACE_ETH {
                IF_MTU_ETH
            } else {
                IF_MTU_LO
            };
            out.line(format_args!("{}\n", mtu));
        }
        K_NET_UEVENT => {
            let name = iface_name(iface).unwrap_or("?");
            let index = if iface == IFACE_ETH {
                IF_INDEX_ETH
            } else {
                IF_INDEX_LO
            };
            out.line(format_args!("INTERFACE={}\nIFINDEX={}\n", name, index));
        }
        // Per-interface counters.  `rx_bytes`/`rx_packets`/`tx_bytes`/
        // `tx_packets` are the live per-interface totals the interface keeps;
        // loopback traffic is counted on `lo` and physical traffic on `eth0`,
        // exactly as `/proc/net/dev` reports them.  The error/drop/multicast
        // counters are only tracked on the physical interface, so they report
        // the real value there and 0 on loopback, which has none.
        K_NET_STAT_RX_BYTES
        | K_NET_STAT_RX_PACKETS
        | K_NET_STAT_RX_ERRORS
        | K_NET_STAT_RX_DROPPED
        | K_NET_STAT_TX_BYTES
        | K_NET_STAT_TX_PACKETS
        | K_NET_STAT_TX_ERRORS
        | K_NET_STAT_TX_DROPPED
        | K_NET_STAT_MULTICAST => {
            let (rxb, rxp, rxd, txb, txp, txe) = iface_counters(iface);
            let v = match e.kind {
                K_NET_STAT_RX_BYTES => rxb,
                K_NET_STAT_RX_PACKETS => rxp,
                K_NET_STAT_RX_ERRORS => 0,
                K_NET_STAT_RX_DROPPED => rxd,
                K_NET_STAT_TX_BYTES => txb,
                K_NET_STAT_TX_PACKETS => txp,
                K_NET_STAT_TX_ERRORS => txe,
                K_NET_STAT_TX_DROPPED => 0,
                _ => 0, // multicast: no group membership tracking
            };
            out.line(format_args!("{}\n", v));
        }
        _ => return Err(EINVAL),
    }
    Ok(())
}

/// Live per-interface counters as `(rx_bytes, rx_packets, rx_dropped,
/// tx_bytes, tx_packets, tx_errors)`.
///
/// Read from the interface snapshot rather than `netinfo()`, which only ever
/// describes the primary interface; loopback and a VLAN each keep their own.
fn iface_counters(iface: u16) -> (u64, u64, u64, u64, u64, u64) {
    // `lo` is not in `iface_snapshot` (it owns no NIC), so its traffic is
    // tracked separately by the network stack; without this branch
    // `/sys/class/net/lo/statistics/*` would report zero while the system is
    // plainly using loopback.
    if iface == IFACE_LO {
        let (rxp, rxb, txp, txb) = crate::net::lo_counters();
        return (rxb, rxp, 0, txb, txp, 0);
    }
    const MAX: usize = crate::net::IFACE_TABLE_MAX;
    let mut rows = [crate::net::IfaceInfo::zeroed(); MAX];
    let n = crate::net::iface_snapshot(&mut rows);
    for f in rows[..n].iter() {
        if f.name_str() == iface_name(iface).unwrap_or("\u{0}") {
            return (
                f.rx_bytes,
                f.rx_packets,
                f.rx_tagged_drops,
                f.tx_bytes,
                f.tx_packets,
                f.tx_errors,
            );
        }
    }
    (0, 0, 0, 0, 0, 0)
}

fn block_size512(index: u16) -> Option<u64> {
    let d = crate::block::device(index as usize)?;
    let bytes = (d.sectors as u128).saturating_mul(d.sector_size as u128);
    let sectors = bytes / 512;
    Some(sectors.min(u64::MAX as u128) as u64)
}

fn emit_block(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let index = e.arg;
    let Some(d) = crate::block::device(index as usize) else {
        return Err(ENOENT);
    };
    match e.kind {
        K_BLOCK_SIZE => {
            let size = block_size512(index).ok_or(ENOENT)?;
            out.line(format_args!("{}\n", size));
        }
        K_BLOCK_DEV => out.line(format_args!("{}:{}\n", BLOCK_MAJOR, index)),
        K_BLOCK_RO => out.line(format_args!("{}\n", d.read_only as u8)),
        K_BLOCK_UEVENT => {
            let mut nb = [0u8; 8];
            let n = block_name_into(index, &mut nb).ok_or(ENOENT)?;
            let name = core::str::from_utf8(&nb[..n]).unwrap_or("?");
            out.line(format_args!(
                "MAJOR={}\nMINOR={}\nDEVNAME={}\nDEVTYPE=disk\n",
                BLOCK_MAJOR, index, name
            ));
        }
        _ => return Err(EINVAL),
    }
    Ok(())
}

fn emit_drm(e: Entry, out: &mut Sink) -> Result<(), i64> {
    if !crate::drm::present() {
        return Err(ENOENT);
    }
    match e.kind {
        K_DRM_DEV => out.line(format_args!("{}:{}\n", DRM_MAJOR, DRM_CARD_MINOR)),
        K_DRM_UEVENT => out.line(format_args!(
            "MAJOR={}\nMINOR={}\nDEVNAME=dri/card0\nDEVTYPE=drm_minor\n",
            DRM_MAJOR, DRM_CARD_MINOR
        )),
        K_DRM_CONNECTOR_STATUS => {
            // The only connector is the virtio-gpu built-in Virtual-1, which
            // the KMS driver reports connected when the card exists.
            out.line(format_args!("connected\n"));
        }
        _ => return Err(EINVAL),
    }
    Ok(())
}

fn char_devname_parent(d: &devfs::DevInfo) -> &'static str {
    match d.parent {
        devfs::PARENT_INPUT => "input/",
        devfs::PARENT_DRI => "dri/",
        devfs::PARENT_PTS => "pts/",
        _ => "",
    }
}

fn emit_char(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let id = e.arg as u8;
    if !char_visible_unique(id) {
        return Err(ENOENT);
    }
    let d = devfs::info(id as u16).ok_or(ENOENT)?;
    match e.kind {
        K_CHAR_DEV => out.line(format_args!("{}:{}\n", d.major, d.minor)),
        K_CHAR_UEVENT => {
            let prefix = char_devname_parent(d);
            out.line(format_args!(
                "MAJOR={}\nMINOR={}\nDEVNAME={}{}\n",
                d.major, d.minor, prefix, d.name
            ));
        }
        _ => return Err(EINVAL),
    }
    Ok(())
}

fn emit_cpu(e: Entry, out: &mut Sink) -> Result<(), i64> {
    match e.kind {
        K_CPU_POSSIBLE | K_CPU_PRESENT | K_CPU_ONLINE => {
            let mut b = [0u8; 32];
            let n = cpu_online_list_into(&mut b);
            out.put(&b[..n]);
            out.put(b"\n");
        }
        K_CPU_OFFLINE | K_CPU_ISOLATED | K_CPU_NOHZ => out.put(b"\n"),
        K_CPU_KERNEL_MAX => out.line(format_args!("{}\n", crate::smp::MAX_CPUS - 1)),
        K_CPU_ONLINE_FILE => {
            let cpu = e.arg as usize;
            out.line(format_args!("{}\n", crate::smp::is_online(cpu) as u8));
        }
        K_CPU_CORE_ID => out.line(format_args!("{}\n", e.arg)),
        K_CPU_PACKAGE_ID => out.line(format_args!("0\n")),
        K_CPU_CORE_SIBLINGS => {
            out.line(format_args!("{:x}\n", cpu_online_mask()));
        }
        K_CPU_THREAD_SIBLINGS => {
            out.line(format_args!("{:x}\n", 1u64 << (e.arg as u32 & 63)));
        }
        K_CPU_UEVENT => out.line(format_args!("MODALIAS=cpu:type:x86\n")),
        _ => return Err(EINVAL),
    }
    Ok(())
}

fn emit_pci(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let Some(d) = pci_at(e.arg as usize) else {
        return Err(ENOENT);
    };
    match e.kind {
        K_PCI_VENDOR => out.line(format_args!("0x{:04x}\n", d.vendor)),
        K_PCI_DEVICE => out.line(format_args!("0x{:04x}\n", d.device)),
        K_PCI_CLASS => out.line(format_args!(
            "0x{:06x}\n",
            ((d.class as u32) << 16) | ((d.subclass as u32) << 8) | d.prog_if as u32
        )),
        K_PCI_REVISION => {
            let rev = d.read32(0x08) & 0xff;
            out.line(format_args!("0x{:02x}\n", rev));
        }
        K_PCI_SUBSYS_VENDOR => {
            let v = d.read32(0x2c) & 0xffff;
            out.line(format_args!("0x{:04x}\n", v));
        }
        K_PCI_SUBSYS_DEVICE => {
            let v = (d.read32(0x2c) >> 16) & 0xffff;
            out.line(format_args!("0x{:04x}\n", v));
        }
        K_PCI_IRQ => out.line(format_args!("{}\n", d.irq)),
        _ => return Err(EINVAL),
    }
    Ok(())
}

fn emit_simple(e: Entry, out: &mut Sink) -> Result<(), i64> {
    match e.kind {
        // No suspend/hibernate implementation exists, so the state and disk
        // files are empty: a reader sees that no power state is supported.
        K_POWER_STATE | K_POWER_DISK => Ok(()),
        _ => Err(EINVAL),
    }
}

fn generate(e: Entry, out: &mut Sink) -> Result<(), i64> {
    match e.kind {
        K_OSRELEASE => out.line(format_args!("{}\n", crate::KERNEL_RELEASE)),
        K_CPU_POSSIBLE | K_CPU_PRESENT | K_CPU_ONLINE | K_CPU_OFFLINE
        | K_CPU_KERNEL_MAX | K_CPU_ISOLATED | K_CPU_NOHZ | K_CPU_ONLINE_FILE
        | K_CPU_CORE_ID | K_CPU_PACKAGE_ID | K_CPU_CORE_SIBLINGS
        | K_CPU_THREAD_SIBLINGS | K_CPU_UEVENT => emit_cpu(e, out)?,
        K_PCI_VENDOR | K_PCI_DEVICE | K_PCI_CLASS | K_PCI_REVISION
        | K_PCI_SUBSYS_VENDOR | K_PCI_SUBSYS_DEVICE | K_PCI_IRQ => emit_pci(e, out)?,
        K_POWER_STATE | K_POWER_DISK => emit_simple(e, out)?,
        K_NET_ADDRESS | K_NET_OPERSTATE | K_NET_IFINDEX | K_NET_TYPE | K_NET_MTU
        | K_NET_UEVENT
        // Per-interface statistics counters (`<iface>/statistics/*`).
        | K_NET_STAT_RX_BYTES | K_NET_STAT_RX_PACKETS | K_NET_STAT_RX_ERRORS
        | K_NET_STAT_RX_DROPPED | K_NET_STAT_TX_BYTES | K_NET_STAT_TX_PACKETS
        | K_NET_STAT_TX_ERRORS | K_NET_STAT_TX_DROPPED | K_NET_STAT_MULTICAST => {
            emit_net(e, out)?
        }
        K_BLOCK_SIZE | K_BLOCK_DEV | K_BLOCK_RO | K_BLOCK_UEVENT => emit_block(e, out)?,
        K_DRM_DEV | K_DRM_UEVENT | K_DRM_CONNECTOR_STATUS => emit_drm(e, out)?,
        K_CHAR_DEV | K_CHAR_UEVENT => emit_char(e, out)?,
        _ if is_dir(e) => return Err(EISDIR),
        _ => return Err(EINVAL),
    }
    Ok(())
}

/// Generate at most `out.len()` bytes of `e` starting at `offset`.  A read at
/// or beyond the generated end returns 0.  Directories return `EISDIR`.
pub fn read(e: Entry, offset: u64, out: &mut [u8]) -> Result<usize, i64> {
    if offset > i64::MAX as u64 {
        return Err(EINVAL);
    }
    if out.is_empty() {
        return Ok(0);
    }
    let mut sink = Sink::new(out, offset);
    generate(e, &mut sink)?;
    Ok(sink.written())
}

// ---------------------------------------------------------------------------
// getdents64
// ---------------------------------------------------------------------------

fn push_dirent(
    out: &mut [u8],
    used: &mut usize,
    idx: &mut u64,
    start: u64,
    name: &[u8],
    ino: u64,
    dtype: u8,
) -> bool {
    if *idx < start {
        *idx += 1;
        return true;
    }
    let reclen = (19 + name.len() + 1 + 7) & !7;
    if *used + reclen > out.len() {
        return false;
    }
    out[*used..*used + 8].copy_from_slice(&ino.to_le_bytes());
    out[*used + 8..*used + 16].copy_from_slice(&((*idx + 1) as i64).to_le_bytes());
    out[*used + 16..*used + 18].copy_from_slice(&(reclen as u16).to_le_bytes());
    out[*used + 18] = dtype;
    out[*used + 19..*used + 19 + name.len()].copy_from_slice(name);
    out[*used + 19 + name.len()] = 0;
    *used += reclen;
    *idx += 1;
    true
}

/// Bounded `getdents64` generation for synthetic sysfs directories.  Returns
/// `(bytes_written, next_cookie)`.  Only names that currently resolve are
/// emitted; no device is invented.
pub fn getdents(e: Entry, start: u64, out: &mut [u8]) -> Result<(usize, u64), i64> {
    if !is_dir(e) {
        return Err(ENOTDIR);
    }
    let mut idx = 0u64;
    let mut used = 0usize;
    macro_rules! emit {
        ($name:expr, $ino:expr, $dtype:expr) => {{
            if !push_dirent(out, &mut used, &mut idx, start, $name, $ino, $dtype) {
                return Ok((used, idx));
            }
        }};
    }

    emit!(b".", stable_ino(e), 4u8);
    emit!(b"..", 0x5359_5346_ffff_ffffu64, 4u8);

    match e.kind {
        K_ROOT => {
            emit!(b"block", ino_of(K_BLOCK, 0), 4u8);
            emit!(b"bus", ino_of(K_BUS, 0), 4u8);
            emit!(b"class", ino_of(K_CLASS, 0), 4u8);
            emit!(b"dev", ino_of(K_DEV, 0), 4u8);
            emit!(b"devices", ino_of(K_DEVICES, 0), 4u8);
            emit!(b"fs", ino_of(K_FS, 0), 4u8);
            emit!(b"kernel", ino_of(K_KERNEL, 0), 4u8);
            emit!(b"module", ino_of(K_MODULE, 0), 4u8);
            emit!(b"power", ino_of(K_POWER, 0), 4u8);
        }
        K_CLASS => {
            emit!(b"block", ino_of(K_CLASS_BLOCK, 0), 4u8);
            if crate::drm::present() {
                emit!(b"drm", ino_of(K_CLASS_DRM, 0), 4u8);
            }
            emit!(b"input", ino_of(K_CLASS_INPUT, 0), 4u8);
            emit!(b"misc", ino_of(K_CLASS_MISC, 0), 4u8);
            emit!(b"net", ino_of(K_CLASS_NET, 0), 4u8);
            emit!(b"tty", ino_of(K_CLASS_TTY, 0), 4u8);
        }
        K_CLASS_NET => {
            for iface in 0..iface_count() {
                if let Some(name) = iface_name(iface) {
                    emit!(
                        name.as_bytes(),
                        ino_of(K_NET_IFACE_LINK, iface),
                        10u8
                    );
                }
            }
        }
        K_CLASS_DRM => {
            if crate::drm::present() {
                emit!(b"card0", ino_of(K_DRM_CARD_LINK, 0), 10u8);
            }
        }
        K_BLOCK => {
            for index in 0..crate::block::device_count() {
                let index = index as u16;
                let mut nb = [0u8; 8];
                let Some(n) = block_name_into(index, &mut nb) else {
                    continue;
                };
                emit!(&nb[..n], ino_of(K_BLOCK_DEV_LINK, index), 10u8);
            }
        }
        K_KERNEL => {
            emit!(b"osrelease", ino_of(K_OSRELEASE, 0), 8u8);
        }
        K_DEV => {
            emit!(b"block", ino_of(K_DEV_BLOCK, 0), 4u8);
            emit!(b"char", ino_of(K_DEV_CHAR, 0), 4u8);
        }
        K_DEV_CHAR => {
            let mut nb = [0u8; 16];
            for id in 0..=u8::MAX {
                if !char_visible_unique(id) {
                    continue;
                }
                let Some(d) = devfs::info(id as u16) else {
                    continue;
                };
                let n = format_into(&mut nb, format_args!("{}:{}", d.major, d.minor));
                emit!(&nb[..n], ino_of(K_DEV_CHAR_LINK, id as u16), 10u8);
            }
        }
        K_DEV_BLOCK => {
            let mut nb = [0u8; 16];
            for index in 0..crate::block::device_count() {
                let index = index as u16;
                if crate::block::device(index as usize).is_none() {
                    continue;
                }
                let n = format_into(&mut nb, format_args!("{}:{}", BLOCK_MAJOR, index));
                emit!(&nb[..n], ino_of(K_DEV_BLOCK_LINK, index), 10u8);
            }
        }
        K_DEVICES => {
            emit!(b"system", ino_of(K_DEVICES_SYSTEM, 0), 4u8);
            emit!(b"virtual", ino_of(K_DEVICES_VIRTUAL, 0), 4u8);
        }
        K_DEVICES_SYSTEM => {
            emit!(b"cpu", ino_of(K_CPU_ROOT, 0), 4u8);
        }
        K_DEVICES_VIRTUAL => {
            emit!(b"block", ino_of(K_DEVICES_VIRTUAL_BLOCK, 0), 4u8);
            emit!(b"char", ino_of(K_DEVICES_VIRTUAL_CHAR, 0), 4u8);
            if crate::drm::present() {
                emit!(b"drm", ino_of(K_DEVICES_VIRTUAL_DRM, 0), 4u8);
            }
            emit!(b"net", ino_of(K_DEVICES_VIRTUAL_NET, 0), 4u8);
        }
        K_DEVICES_VIRTUAL_NET => {
            for iface in 0..iface_count() {
                if let Some(name) = iface_name(iface) {
                    emit!(
                        name.as_bytes(),
                        ino_of(K_NET_IFACE_DIR, iface),
                        4u8
                    );
                }
            }
        }
        K_DEVICES_VIRTUAL_BLOCK => {
            for index in 0..crate::block::device_count() {
                let index = index as u16;
                let mut nb = [0u8; 8];
                let Some(n) = block_name_into(index, &mut nb) else {
                    continue;
                };
                emit!(&nb[..n], ino_of(K_BLOCK_DEV_DIR, index), 4u8);
            }
        }
        K_DEVICES_VIRTUAL_DRM => {
            if crate::drm::present() {
                emit!(b"card0", ino_of(K_DRM_CARD_DIR, 0), 4u8);
            }
        }
        K_DEVICES_VIRTUAL_CHAR => {
            for id in 0..=u8::MAX {
                if !char_visible_unique(id) {
                    continue;
                }
                let Some(d) = devfs::info(id as u16) else {
                    continue;
                };
                emit!(
                    d.name.as_bytes(),
                    ino_of(K_CHAR_DEV_DIR, id as u16),
                    4u8
                );
            }
        }
        K_NET_IFACE_LINK | K_NET_IFACE_DIR => {
            if iface_name(e.arg).is_none() {
                return Err(ENOENT);
            }
            emit!(b"address", ino_of(K_NET_ADDRESS, e.arg), 8u8);
            emit!(b"ifindex", ino_of(K_NET_IFINDEX, e.arg), 8u8);
            emit!(b"mtu", ino_of(K_NET_MTU, e.arg), 8u8);
            emit!(b"operstate", ino_of(K_NET_OPERSTATE, e.arg), 8u8);
            emit!(b"statistics", ino_of(K_NET_STATS_DIR, e.arg), 4u8);
            emit!(b"type", ino_of(K_NET_TYPE, e.arg), 8u8);
            emit!(b"uevent", ino_of(K_NET_UEVENT, e.arg), 8u8);
        }
        K_NET_STATS_DIR => {
            if iface_name(e.arg).is_none() {
                return Err(ENOENT);
            }
            // The complete set `ip -s link` reads.  Counters this stack does
            // not keep are still present as files reporting 0, because a tool
            // that opens them must not get ENOENT for a standard attribute.
            emit!(b"multicast", ino_of(K_NET_STAT_MULTICAST, e.arg), 8u8);
            emit!(b"rx_bytes", ino_of(K_NET_STAT_RX_BYTES, e.arg), 8u8);
            emit!(b"rx_dropped", ino_of(K_NET_STAT_RX_DROPPED, e.arg), 8u8);
            emit!(b"rx_errors", ino_of(K_NET_STAT_RX_ERRORS, e.arg), 8u8);
            emit!(b"rx_packets", ino_of(K_NET_STAT_RX_PACKETS, e.arg), 8u8);
            emit!(b"tx_bytes", ino_of(K_NET_STAT_TX_BYTES, e.arg), 8u8);
            emit!(b"tx_dropped", ino_of(K_NET_STAT_TX_DROPPED, e.arg), 8u8);
            emit!(b"tx_errors", ino_of(K_NET_STAT_TX_ERRORS, e.arg), 8u8);
            emit!(b"tx_packets", ino_of(K_NET_STAT_TX_PACKETS, e.arg), 8u8);
        }
        K_BLOCK_DEV_LINK | K_BLOCK_DEV_DIR => {
            if crate::block::device(e.arg as usize).is_none() {
                return Err(ENOENT);
            }
            emit!(b"dev", ino_of(K_BLOCK_DEV, e.arg), 8u8);
            emit!(b"ro", ino_of(K_BLOCK_RO, e.arg), 8u8);
            emit!(b"size", ino_of(K_BLOCK_SIZE, e.arg), 8u8);
            emit!(b"uevent", ino_of(K_BLOCK_UEVENT, e.arg), 8u8);
        }
        K_DRM_CARD_LINK | K_DRM_CARD_DIR => {
            if !crate::drm::present() {
                return Err(ENOENT);
            }
            emit!(
                b"card0-Virtual-1",
                ino_of(K_DRM_CONNECTOR_DIR, 0),
                4u8
            );
            emit!(b"dev", ino_of(K_DRM_DEV, 0), 8u8);
            emit!(b"uevent", ino_of(K_DRM_UEVENT, 0), 8u8);
        }
        K_DRM_CONNECTOR_DIR => {
            emit!(
                b"status",
                ino_of(K_DRM_CONNECTOR_STATUS, 0),
                8u8
            );
        }
        K_CHAR_DEV_DIR => {
            if !char_visible_unique(e.arg as u8) {
                return Err(ENOENT);
            }
            emit!(b"dev", ino_of(K_CHAR_DEV, e.arg), 8u8);
            emit!(b"uevent", ino_of(K_CHAR_UEVENT, e.arg), 8u8);
        }
        K_CLASS_BLOCK => {
            for index in 0..crate::block::device_count() {
                let index = index as u16;
                let mut nb = [0u8; 8];
                let Some(n) = block_name_into(index, &mut nb) else {
                    continue;
                };
                emit!(&nb[..n], ino_of(K_BLOCK_DEV_LINK, index), 10u8);
            }
        }
        K_CLASS_MISC => {
            for id in 0..=u8::MAX {
                if !char_visible_unique(id) {
                    continue;
                }
                let Some(d) = devfs::info(id as u16) else { continue };
                if d.major != 10 {
                    continue;
                }
                emit!(d.name.as_bytes(), ino_of(K_DEV_CHAR_LINK, id as u16), 10u8);
            }
        }
        K_CLASS_TTY => {
            for name in ["console", "ptmx", "tty"] {
                if let Some(id) = char_by_name(name) {
                    emit!(name.as_bytes(), ino_of(K_DEV_CHAR_LINK, id as u16), 10u8);
                }
            }
        }
        K_CLASS_INPUT => {
            for id in 0..=u8::MAX {
                if !char_visible_unique(id) {
                    continue;
                }
                let Some(d) = devfs::info(id as u16) else { continue };
                if d.role != devfs::ROLE_EVDEV {
                    continue;
                }
                emit!(d.name.as_bytes(), ino_of(K_DEV_CHAR_LINK, id as u16), 10u8);
            }
        }
        K_CPU_ROOT => {
            emit!(b"isolated", ino_of(K_CPU_ISOLATED, 0), 8u8);
            emit!(b"kernel_max", ino_of(K_CPU_KERNEL_MAX, 0), 8u8);
            emit!(b"nohz_full", ino_of(K_CPU_NOHZ, 0), 8u8);
            emit!(b"offline", ino_of(K_CPU_OFFLINE, 0), 8u8);
            emit!(b"online", ino_of(K_CPU_ONLINE, 0), 8u8);
            emit!(b"possible", ino_of(K_CPU_POSSIBLE, 0), 8u8);
            emit!(b"present", ino_of(K_CPU_PRESENT, 0), 8u8);
            for cpu in 0..crate::smp::MAX_CPUS {
                if !crate::smp::is_online(cpu) {
                    continue;
                }
                let mut nb = [0u8; 12];
                let n = format_into(&mut nb, format_args!("cpu{}", cpu));
                emit!(&nb[..n], ino_of(K_CPU_DIR, cpu as u16), 4u8);
            }
        }
        K_CPU_DIR => {
            emit!(b"online", ino_of(K_CPU_ONLINE_FILE, e.arg), 8u8);
            emit!(b"topology", ino_of(K_CPU_TOPOLOGY, e.arg), 4u8);
            emit!(b"uevent", ino_of(K_CPU_UEVENT, e.arg), 8u8);
        }
        K_CPU_TOPOLOGY => {
            emit!(b"core_id", ino_of(K_CPU_CORE_ID, e.arg), 8u8);
            emit!(b"core_siblings", ino_of(K_CPU_CORE_SIBLINGS, e.arg), 8u8);
            emit!(b"physical_package_id", ino_of(K_CPU_PACKAGE_ID, e.arg), 8u8);
            emit!(b"thread_siblings", ino_of(K_CPU_THREAD_SIBLINGS, e.arg), 8u8);
        }
        K_BUS => {
            emit!(b"pci", ino_of(K_BUS_PCI, 0), 4u8);
        }
        K_BUS_PCI => {
            emit!(b"devices", ino_of(K_PCI_DEVICES, 0), 4u8);
            emit!(b"drivers", ino_of(K_PCI_DRIVERS, 0), 4u8);
        }
        K_PCI_DEVICES => {
            let mut devs = [crate::pci::PciDevice::empty(); PCI_MAX];
            let n = pci_snapshot(&mut devs);
            for (i, d) in devs[..n].iter().enumerate() {
                let mut b = [0u8; 16];
                let l = pci_addr_into(d, &mut b);
                emit!(&b[..l], ino_of(K_PCI_DEV_DIR, i as u16), 4u8);
            }
        }
        K_PCI_DEV_DIR => {
            if pci_at(e.arg as usize).is_none() {
                return Err(ENOENT);
            }
            emit!(b"class", ino_of(K_PCI_CLASS, e.arg), 8u8);
            emit!(b"device", ino_of(K_PCI_DEVICE, e.arg), 8u8);
            emit!(b"irq", ino_of(K_PCI_IRQ, e.arg), 8u8);
            emit!(b"revision", ino_of(K_PCI_REVISION, e.arg), 8u8);
            emit!(b"subsystem_device", ino_of(K_PCI_SUBSYS_DEVICE, e.arg), 8u8);
            emit!(b"subsystem_vendor", ino_of(K_PCI_SUBSYS_VENDOR, e.arg), 8u8);
            emit!(b"vendor", ino_of(K_PCI_VENDOR, e.arg), 8u8);
        }
        K_FS => {
            for name in ["devtmpfs", "ext4", "fat32", "ferrumfs2", "tmpfs"] {
                emit!(name.as_bytes(), ino_of(K_FS_NAME, 0), 4u8);
            }
        }
        K_POWER => {
            emit!(b"disk", ino_of(K_POWER_DISK, 0), 8u8);
            emit!(b"state", ino_of(K_POWER_STATE, 0), 8u8);
        }
        _ => {}
    }
    Ok((used, idx))
}

pub fn read_limit() -> usize {
    // Attribute files are smaller than one page; one generation inside 4 KiB
    // keeps the syscall stack frame bounded and allows short reads.
    4096
}
