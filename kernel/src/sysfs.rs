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
//! * `/sys/class/{block,misc,tty,input,power_supply,thermal,leds,hwmon}`
//! * `/sys/block/<dev>/{size,dev,ro,uevent,stat,inflight,removable,queue/*}`
//! * `/sys/fs/ferrumfs2` (and the `ffs2` alias) live space/label counters
//! * `/sys/module/<name>/{refcnt,size,initstate,parameters/*}` from the live
//!   loadable-module table
//! * `/sys/devices/virtual/{net,block,drm,char,input,usb}/...`
//! * `/sys/dev/{char,block}/MAJ:MIN` symlinks
//!
//! Device directories are links into `/sys/devices/virtual`.  The set of
//! block devices, network interfaces, DRM cards and character devices is read
//! from the block layer, network stack, DRM driver and devtmpfs table; this
//! module never invents a device that those subsystems do not report.
//!
//! This is not udev, not a writable sysfs and not a mounted filesystem.  Write
//! attributes, `uevent` triggers, hotplug netlink, partitions, PCI/platform
//! device trees and symlink-following beyond the explicit aliases below are
//! out of scope.  Block attributes with no truthful backing (`rotational`,
//! `scheduler`, `nr_requests`, `physical_block_size`) are absent rather than
//! reported as zero.  See `docs/LINUX_ABI.md`.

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
// cgroup v2 root: exists on Linux even with no controllers, so a runtime that
// probes the mount point gets a directory rather than ENOENT.  `controllers`
// is empty because this kernel implements no cgroup controllers; `procs`
// lists the root group's tasks, which is every live thread-group leader.
const K_CGROUP2_ROOT: u8 = 26;
const K_CGROUP2_CONTROLLERS: u8 = 27;
const K_CGROUP2_PROCS: u8 = 28;
const K_MODULE: u8 = 115;
const K_POWER: u8 = 116;
const K_POWER_STATE: u8 = 117;
const K_POWER_DISK: u8 = 118;
// Sound class (ALSA nodes and the card that owns them).
const K_CLASS_SOUND: u8 = 130;
const K_SOUND_CARD_DIR: u8 = 131;
const K_SOUND_CARD_NUMBER: u8 = 132;
const K_SOUND_CARD_UEVENT: u8 = 133;
// Live loadable-module state (`/sys/module/<name>/...`).
const K_MODULE_DIR: u8 = 172;
const K_MODULE_REF: u8 = 173;
const K_MODULE_SIZE: u8 = 174;
const K_MODULE_INITSTATE: u8 = 175;
const K_MODULE_PARAM_DIR: u8 = 176;
const K_MODULE_PARAM: u8 = 177;
// USB bus and devices (xHCI topology).
const K_BUS_USB: u8 = 134;
const K_USB_DEVICES: u8 = 135;
const K_USB_DEV_LINK: u8 = 136;
const K_USB_DEV_DIR: u8 = 137;
const K_USB_ID_VENDOR: u8 = 138;
const K_USB_ID_PRODUCT: u8 = 139;
const K_USB_BDEVICE_CLASS: u8 = 140;
const K_USB_BDEVICE_SUBCLASS: u8 = 141;
const K_USB_BDEVICE_PROTOCOL: u8 = 142;
const K_USB_SPEED: u8 = 143;
const K_USB_VERSION: u8 = 144;
const K_USB_BNUM_PORTS: u8 = 145;
const K_USB_BUSNUM: u8 = 146;
const K_USB_DEVNUM: u8 = 147;
const K_USB_PORT_NUMBER: u8 = 148;
const K_USB_UEVENT: u8 = 149;
// System memory blocks and the single NUMA node.
const K_DEVICES_SYSTEM_MEMORY: u8 = 150;
const K_MEMORY_BLOCK_SIZE: u8 = 151;
const K_MEMORY_DIR: u8 = 152;
const K_MEMORY_ONLINE: u8 = 153;
const K_MEMORY_STATE: u8 = 154;
const K_MEMORY_PHYS_INDEX: u8 = 155;
const K_DEVICES_SYSTEM_NODE: u8 = 156;
const K_NODE_POSSIBLE: u8 = 157;
const K_NODE_ONLINE: u8 = 158;
const K_NODE_DIR: u8 = 159;
const K_NODE_MEMINFO: u8 = 160;
const K_NODE_CPULIST: u8 = 161;
const K_NODE_CPUMAP: u8 = 162;
const K_NODE_DISTANCE: u8 = 163;
// Kernel identity and memory-policy attributes.
const K_KERNEL_VERSION: u8 = 164;
const K_KERNEL_HOSTNAME: u8 = 165;
// Platform facts the real-hardware bring-up needs to read from userland:
// firmware handoff, PCIe/ECAM, IOMMU state, and ACPI objects.  These are
// generated from live kernel state, never placeholders.
const K_PLATFORM_DIR: u8 = 70;
const K_PLATFORM_IOMMU: u8 = 71;
const K_PLATFORM_IOMMU_STATE: u8 = 72;
const K_PLATFORM_IOMMU_UNITS: u8 = 73;
const K_PLATFORM_IOMMU_DOMAINS: u8 = 74;
const K_PLATFORM_PCIE_ECAM: u8 = 75;
const K_PLATFORM_PCIE_DEVICES: u8 = 58;
const K_PLATFORM_ACPI_SLEEP: u8 = 59;
const K_PLATFORM_ACPI_OBJECTS: u8 = 60;
const K_PLATFORM_DISPLAY: u8 = 61;
const K_PLATFORM_DISPLAY_EDID: u8 = 62;
const K_THERMAL_DIR: u8 = 63;
const K_THERMAL_TEMP: u8 = 64;
const K_THERMAL_TYPE: u8 = 65;
const K_BATTERY_DIR: u8 = 66;
const K_BATTERY_CAPACITY: u8 = 67;
const K_BATTERY_STATUS: u8 = 68;
const K_BATTERY_UEVENT: u8 = 69;
const K_KERNEL_MM_DIR: u8 = 166;
const K_THP_ENABLED: u8 = 167;
const K_THP_DEFRAG: u8 = 168;
const K_THP_SHMEM_ENABLED: u8 = 76;
const K_THP_USE_ZERO_PAGE: u8 = 77;
const K_THP_HUGEPAGES_DIR: u8 = 78;
const K_THP_HUGEPAGES_COUNT: u8 = 180;
const K_THP_HUGEPAGES_SIZE: u8 = 181;
// Per-interface carrier state.
const K_NET_CARRIER: u8 = 169;
/// Root-hub device index used by the USB resolver; `usb::device_slots()` is
/// below this, so the two ranges cannot alias.
const USB_ROOT: u16 = 0xffff;
const K_DEVICES_VIRTUAL_USB: u8 = 170;
const K_KERNEL_MM_THP_DIR: u8 = 171;
// DRM device topology.  Xwayland/libdrm walk
// /sys/dev/char/226:{0,128}/device/{drm,subsystem,uevent} and the PCI device
// that owns card0/renderD128; the class entries alone are not enough.
const K_DRM_DEVICE_LINK: u8 = 200;
const K_DRM_SUBSYSTEM_LINK: u8 = 201;
const K_DRM_RENDER_LINK: u8 = 202;
const K_DRM_RENDER_DIR: u8 = 203;
const K_DRM_RENDER_DEV: u8 = 204;
const K_DRM_RENDER_UEVENT: u8 = 205;
const K_PCI_DRM_DIR: u8 = 206;
const K_PCI_UEVENT: u8 = 207;
const K_DRM_CONNECTOR_MODES: u8 = 208;
const K_DRM_CONNECTOR_ENABLED: u8 = 209;
// CPU cache hierarchy from CPUID leaf 4 and the newer topology aliases.
const K_CPU_CACHE_DIR: u8 = 210;
const K_CPU_CACHE_INDEX_DIR: u8 = 211;
const K_CACHE_SIZE: u8 = 212;
const K_CACHE_LEVEL: u8 = 213;
const K_CACHE_TYPE: u8 = 214;
const K_CACHE_SHARED_LIST: u8 = 215;
const K_CACHE_SHARED_MAP: u8 = 216;
const K_CACHE_LINE: u8 = 217;
const K_CACHE_WAYS: u8 = 218;
const K_CACHE_SETS: u8 = 219;
const K_CACHE_PARTITION: u8 = 220;
const K_CPU_CORE_CPUS: u8 = 221;
const K_CPU_CORE_CPUS_LIST: u8 = 222;
const K_CPU_THREAD_SIBLINGS_LIST: u8 = 223;
const K_CPU_CORE_SIBLINGS_LIST: u8 = 224;
const K_PCI_ROOT_DIR: u8 = 225;
const K_NET_ADDR_LEN: u8 = 226;
const K_NET_BROADCAST: u8 = 227;
const K_NET_FLAGS: u8 = 228;
const K_NET_CARRIER_CHANGES: u8 = 229;
// Input devices: what libinput/udev read before opening evdev.
const K_INPUT_DEV_LINK: u8 = 230;
const K_INPUT_DEV_DIR: u8 = 231;
const K_INPUT_CAPS_DIR: u8 = 232;
const K_INPUT_ID_DIR: u8 = 233;
const K_INPUT_NAME: u8 = 234;
const K_INPUT_ID_BUSTYPE: u8 = 235;
const K_INPUT_ID_VENDOR: u8 = 236;
const K_INPUT_ID_PRODUCT: u8 = 237;
const K_INPUT_ID_VERSION: u8 = 238;
const K_INPUT_CAP_EV: u8 = 239;
const K_INPUT_CAP_KEY: u8 = 240;
const K_INPUT_CAP_REL: u8 = 241;
const K_INPUT_CAP_ABS: u8 = 242;
const K_INPUT_PHYS: u8 = 243;
const K_INPUT_UNIQ: u8 = 244;
const K_INPUT_PROPERTIES: u8 = 245;
const K_DEVICES_VIRTUAL_INPUT: u8 = 246;
// Block queue and I/O attributes.  Linux block tools read `size`, `stat`,
// `inflight`, `removable` and `queue/logical_block_size` before they open the
// device; the values below are the block layer's live counters and sector
// size, and attributes with no truthful backing (rotational, scheduler,
// nr_requests) are deliberately absent.
const K_BLOCK_QUEUE_DIR: u8 = 247;
const K_BLOCK_STAT: u8 = 248;
const K_BLOCK_INFLIGHT: u8 = 249;
const K_BLOCK_REMOVABLE: u8 = 250;
const K_BLOCK_QUEUE_LOGICAL: u8 = 251;
const K_BLOCK_QUEUE_HW_SECTOR: u8 = 252;
// Additional queue attributes whose value the block layer really knows:
// nominal size, discard/write-cache probes and the per-device write-cache
// state.  Attributes that would require a request scheduler or I/O scheduler
// tunables (`scheduler`, `nr_requests`, `rotational`, `rq_affinity`, ...) stay
// absent: this kernel has no request queue, so a value would be invented.
const K_BLOCK_QUEUE_PHYSICAL: u8 = 182;
const K_BLOCK_QUEUE_MIN_IO: u8 = 183;
const K_BLOCK_QUEUE_OPTIMAL_IO: u8 = 184;
const K_BLOCK_QUEUE_MAX_SEG_KB: u8 = 185;
const K_BLOCK_QUEUE_MAX_SECTORS_KB: u8 = 186;
const K_BLOCK_QUEUE_MQ: u8 = 187;
const K_BLOCK_QUEUE_NOMERGE: u8 = 188;
const K_BLOCK_QUEUE_ADD_RANDOM: u8 = 189;
const K_BLOCK_QUEUE_IO_POLL: u8 = 190;
const K_BLOCK_QUEUE_DAX: u8 = 191;
const K_BLOCK_QUEUE_WBT_STABLE: u8 = 192;
const K_BLOCK_QUEUE_WBT_LAT: u8 = 193;
// `/sys/fs/ferrumfs2` (and the short `ffs2` alias): live on-disk counters from
// the mounted FerrumFS2 instances.  Linux exposes per-filesystem knobs below
// `/sys/fs/<type>`; these are the values this driver actually maintains.  The
// attribute selector rides in `Entry::arg` (0 block_size, 1 free_blocks,
// 2 total_blocks, 3 label) because the kind byte is full.
const K_FS_FFS2_DIR: u8 = 253;
const K_FS_FFS2_ATTR: u8 = 254;
// Device classes whose hardware is absent on the test machine.  Linux
// registers these classes at boot even when no device is present (the class
// exists so a driver can attach later), so an empty directory is the truthful
// view, not a placeholder: a laptop/thermal/LED device that the kernel does
// not drive must not be invented, and a tool must be able to distinguish
// "class exists, no device" from "this kernel has no such subsystem".  One
// entry class carries the class index in `arg`; the directory has no leaves.
const K_CLASS_EMPTY: u8 = 255;
const CLASS_EMPTY_POWER_SUPPLY: u16 = 0;
const CLASS_EMPTY_THERMAL: u16 = 1;
const CLASS_EMPTY_LEDS: u16 = 2;
const CLASS_EMPTY_HWMON: u16 = 3;
const FFS2_ATTR_BLOCK_SIZE: u16 = 0;
const FFS2_ATTR_FREE_BLOCKS: u16 = 1;
const FFS2_ATTR_TOTAL_BLOCKS: u16 = 2;
const FFS2_ATTR_LABEL: u16 = 3;
/// Linux's memory-block size (128 MiB).  This kernel has no memory hotplug,
/// so the block size is a fixed presentation granularity.
const MEMORY_BLOCK_BYTES: u64 = 128 * 1024 * 1024;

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

/// `0..n-1` in Linux's CPU-list syntax (`0-3`), or `0` for a single CPU.
fn cpu_range_list_into(out: &mut [u8; 32], n: u32) -> usize {
    let n = n.max(1);
    if n == 1 {
        out[0] = b'0';
        1
    } else {
        format_into(out, format_args!("0-{}", n - 1))
    }
}

/// `/sys/devices/system/cpu/online`: the CPUs the BP has actually brought up.
fn cpu_online_list_into(out: &mut [u8; 32]) -> usize {
    cpu_range_list_into(out, crate::smp::online_count())
}

/// `possible` is the ceiling of CPUs the hardware/MADT advertises, which is
/// what `MAX_CPUS` bounds; `present` is the MADT entries that are enabled.
/// Linux distinguishes the three and runtimes size per-CPU arrays from
/// `possible`, so reporting the online count for all of them would
/// under-allocate on a machine with parked CPUs.
fn cpu_possible_list_into(out: &mut [u8; 32]) -> usize {
    cpu_range_list_into(out, crate::smp::MAX_CPUS as u32)
}

fn cpu_present_list_into(out: &mut [u8; 32]) -> usize {
    let entries = crate::acpi::apic_entries() as usize;
    let mut n = 0u32;
    for i in 0..entries.min(crate::smp::MAX_CPUS) {
        if crate::acpi::apic_enabled_at(i) {
            n += 1;
        }
    }
    // A machine without MADT (or an unparsed one) still has its BSP.
    cpu_range_list_into(out, n.max(crate::smp::online_count()))
}

// ---- CPU topology and cache hierarchy (CPUID-derived) --------------------

/// x86 topology shifts from CPUID leaf 0x1f/0xb.  `smt_shift` is the APIC-ID
/// bit where the SMT selector starts and `core_shift` where the package
/// selector starts, exactly as Linux's `topology_*_shift` values.
#[derive(Clone, Copy)]
struct Topo {
    smt_shift: u8,
    core_shift: u8,
}

fn cpuid_topology() -> Topo {
    unsafe {
        let max = core::arch::x86_64::__cpuid(0).eax;
        let leaf = if max >= 0x1f {
            0x1f
        } else if max >= 0x0b {
            0x0b
        } else {
            0
        };
        if leaf != 0 {
            let l0 = core::arch::x86_64::__cpuid_count(leaf, 0);
            let l1 = core::arch::x86_64::__cpuid_count(leaf, 1);
            if l0.ebx & 0xffff != 0 && (l0.ecx & 0xff00) != 0 {
                let smt = (l0.eax & 0x1f) as u8;
                let core = if l1.ebx & 0xffff != 0 {
                    (l1.eax & 0x1f) as u8
                } else {
                    smt
                };
                return Topo {
                    smt_shift: smt,
                    core_shift: core.max(smt),
                };
            }
        }
        // Legacy CPUID.1: logical processors per package; each logical
        // processor is treated as one core, which is the same fallback Linux
        // uses when the extended topology leaf is absent.
        let logical = ((core::arch::x86_64::__cpuid(1).ebx >> 16) & 0xff).max(1);
        let mut shift = 0u8;
        while (1u32 << shift) < logical && shift < 31 {
            shift += 1;
        }
        Topo {
            smt_shift: 0,
            core_shift: shift,
        }
    }
}

fn cpu_apic(cpu: usize) -> u32 {
    crate::smp::apic_id_of(cpu)
}

fn cpu_core_id(cpu: usize, topo: Topo) -> u32 {
    let apic = cpu_apic(cpu);
    if topo.core_shift <= topo.smt_shift {
        return 0;
    }
    let width = 1u32 << (topo.core_shift - topo.smt_shift).min(31);
    (apic >> topo.smt_shift) & (width - 1)
}

fn cpu_package_id(cpu: usize, topo: Topo) -> u32 {
    cpu_apic(cpu) >> topo.core_shift.min(31)
}

/// Online CPUs whose APIC ID matches this CPU at `shift` (CPU >> shift).
fn cpu_shift_mask(cpu: usize, shift: u8) -> u64 {
    let want = cpu_apic(cpu) >> shift.min(31);
    let mut mask = 0u64;
    for i in 0..crate::smp::MAX_CPUS.min(64) {
        if crate::smp::is_online(i) && (cpu_apic(i) >> shift.min(31)) == want {
            mask |= 1u64 << i;
        }
    }
    mask
}

fn thread_mask(cpu: usize, topo: Topo) -> u64 {
    cpu_shift_mask(cpu, topo.smt_shift)
}

fn package_mask(cpu: usize, topo: Topo) -> u64 {
    cpu_shift_mask(cpu, topo.core_shift)
}

/// Linux's `cpulist` format: ascending bit numbers, ranges joined with `-`
/// and entries with `,`.  `0` for an empty mask.
fn mask_list_into(mask: u64, out: &mut [u8; 64]) -> usize {
    let mut n = 0usize;
    let mut i = 0u32;
    let mut first = true;
    while i < 64 {
        if mask & (1u64 << i) == 0 {
            i += 1;
            continue;
        }
        let start = i;
        while i + 1 < 64 && mask & (1u64 << (i + 1)) != 0 {
            i += 1;
        }
        let end = i;
        if !first && n < out.len() {
            out[n] = b',';
            n += 1;
        }
        let mut tmp = [0u8; 12];
        let mut k = 0usize;
        let mut v = start;
        while v != 0 {
            tmp[k] = b'0' + (v % 10) as u8;
            v /= 10;
            k += 1;
        }
        if k == 0 {
            tmp[0] = b'0';
            k = 1;
        }
        while k > 0 && n < out.len() {
            k -= 1;
            out[n] = tmp[k];
            n += 1;
        }
        if end != start {
            if n < out.len() {
                out[n] = b'-';
                n += 1;
            }
            let mut v = end;
            let mut k = 0usize;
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
        }
        first = false;
        i += 1;
    }
    if n == 0 {
        out[0] = b'0';
        1
    } else {
        n
    }
}

/// One deterministic cache from CPUID leaf 4.
#[derive(Clone, Copy)]
struct CacheInfo {
    level: u8,
    type_: u8,
    size_bytes: u64,
    line: u16,
    partitions: u16,
    ways: u16,
    sets: u32,
    sharing: u16,
}

fn cpuid_cache(index: u8) -> Option<CacheInfo> {
    unsafe {
        if core::arch::x86_64::__cpuid(0).eax < 4 {
            return None;
        }
        let r = core::arch::x86_64::__cpuid_count(4, index as u32);
        let type_ = (r.eax & 0x1f) as u8;
        if type_ == 0 {
            return None;
        }
        let level = ((r.eax >> 5) & 7) as u8;
        let sharing = (((r.eax >> 14) & 0x3ff) + 1) as u16;
        let line = ((r.ebx & 0xfff) + 1) as u16;
        let partitions = (((r.ebx >> 12) & 0x3ff) + 1) as u16;
        let ways = (((r.ebx >> 22) & 0x3ff) + 1) as u16;
        let sets = r.ecx.saturating_add(1);
        Some(CacheInfo {
            level,
            type_,
            size_bytes: ways as u64 * partitions as u64 * line as u64 * sets as u64,
            line,
            partitions,
            ways,
            sets,
            sharing,
        })
    }
}

fn cache_count() -> u8 {
    let mut n = 0u8;
    while n < 8 && cpuid_cache(n).is_some() {
        n += 1;
    }
    n
}

fn cache_cpu(arg: u16) -> usize {
    ((arg >> 8) & 0xff) as usize
}

fn cache_index(arg: u16) -> u8 {
    (arg & 0xff) as u8
}

fn cache_entry(cpu: usize, index: u8) -> u16 {
    ((cpu as u16 & 0xff) << 8) | index as u16
}

fn char_major10_name(id: u8) -> Option<&'static str> {
    let d = devfs::info(id as u16)?;
    if d.major == 10 { Some(d.name) } else { None }
}

/// devfs id of a live ALSA node (major 116), or `None` when the HDA driver
/// never registered one.
fn sound_dev_by_name(name: &str) -> Option<u8> {
    for id in 0..=u8::MAX {
        if !char_visible_unique(id) {
            continue;
        }
        if let Some(d) = devfs::info(id as u16) {
            if d.major == 116 && d.name == name {
                return Some(id);
            }
        }
    }
    None
}

fn sound_present() -> bool {
    crate::hda::present() && sound_dev_by_name("controlC0").is_some()
}

/// USB sysfs device name for a controller slot into `out`, or `None` when the
/// slot is not live.  `USB_ROOT` is the root hub ("usb1").
fn usb_name(index: u16, out: &mut [u8; 16]) -> Option<usize> {
    if !crate::usb::present() {
        return None;
    }
    if index == USB_ROOT {
        out[..4].copy_from_slice(b"usb1");
        return Some(4);
    }
    crate::usb::device_name(index as usize, out)
}

fn usb_by_name(name: &str) -> Option<u16> {
    if !crate::usb::present() {
        return None;
    }
    let mut buf = [0u8; 16];
    if usb_name(USB_ROOT, &mut buf).and_then(|n| core::str::from_utf8(&buf[..n]).ok()) == Some(name) {
        return Some(USB_ROOT);
    }
    for i in 0..crate::usb::device_slots() {
        if let Some(n) = usb_name(i as u16, &mut buf) {
            if core::str::from_utf8(&buf[..n]).ok() == Some(name) {
                return Some(i as u16);
            }
        }
    }
    None
}

fn usb_speed_mbps(speed: u8) -> u32 {
    match speed {
        1 => 12,
        2 => 1,
        3 => 480,
        4 => 5000,
        5 => 10000,
        _ => 0,
    }
}

/// Number of 128 MiB memory blocks that overlap usable RAM.  The PMM exposes
/// `overlaps_usable` for exactly this kind of presentation query.
fn memory_block_count() -> u32 {
    let top = crate::pmm::max_phys();
    if top == 0 {
        return 0;
    }
    let mut n = 0u32;
    let blocks = top.div_ceil(MEMORY_BLOCK_BYTES).min(u32::MAX as u64) as u32;
    for i in 0..blocks {
        let start = i as u64 * MEMORY_BLOCK_BYTES;
        let end = start + MEMORY_BLOCK_BYTES;
        if crate::pmm::overlaps_usable(start, end) {
            n += 1;
        }
    }
    n
}

fn memory_block_present(index: u32) -> bool {
    let start = index as u64 * MEMORY_BLOCK_BYTES;
    let end = start + MEMORY_BLOCK_BYTES;
    crate::pmm::overlaps_usable(start, end)
}

fn memory_block_index(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("memory")?;
    let n: u32 = parse_u16(digits)? as u32;
    if !memory_block_present(n) {
        return None;
    }
    Some(n)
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

fn input_devfs_id(index: u16) -> Option<u16> {
    for id in 0..=u8::MAX {
        let Some(d) = devfs::info(id as u16) else { continue };
        if d.role == devfs::ROLE_EVDEV && d.evdev as u16 == index {
            return Some(id as u16);
        }
    }
    None
}

fn resolve_input_device_tail(index: u16, tail: Option<&str>) -> Option<Entry> {
    let entry = match tail {
        None => Entry::new(K_INPUT_DEV_DIR, index),
        Some("capabilities") => Entry::new(K_INPUT_CAPS_DIR, index),
        Some("id") => Entry::new(K_INPUT_ID_DIR, index),
        Some("name") => Entry::new(K_INPUT_NAME, index),
        Some("phys") => Entry::new(K_INPUT_PHYS, index),
        Some("properties") => Entry::new(K_INPUT_PROPERTIES, index),
        Some("uniq") => Entry::new(K_INPUT_UNIQ, index),
        Some("id/bustype") => Entry::new(K_INPUT_ID_BUSTYPE, index),
        Some("id/vendor") => Entry::new(K_INPUT_ID_VENDOR, index),
        Some("id/product") => Entry::new(K_INPUT_ID_PRODUCT, index),
        Some("id/version") => Entry::new(K_INPUT_ID_VERSION, index),
        Some("capabilities/ev") => Entry::new(K_INPUT_CAP_EV, index),
        Some("capabilities/key") => Entry::new(K_INPUT_CAP_KEY, index),
        Some("capabilities/rel") => Entry::new(K_INPUT_CAP_REL, index),
        Some("capabilities/abs") => Entry::new(K_INPUT_CAP_ABS, index),
        Some(_) => return None,
    };
    Some(entry)
}

/// Resolve `/sys/class/input/...` and `/sys/devices/virtual/input/...`.
/// `eventN` is the evdev node name; `inputN` is the same device.  The paths
/// exist only for an evdev index the driver actually registered.
fn resolve_input(rest: &str) -> Option<Entry> {
    let (name, tail) = match rest.split_once('/') {
        Some((n, t)) => (n, Some(t)),
        None => (rest, None),
    };
    let index = if let Some(n) = name.strip_prefix("event") {
        parse_u16(n)?
    } else if let Some(n) = name.strip_prefix("input") {
        parse_u16(n)?
    } else {
        return None;
    };
    if !crate::evdev::present(index as u8) {
        return None;
    }
    match tail {
        Some("dev") if name.starts_with("event") => {
            Some(Entry::new(K_CHAR_DEV, input_devfs_id(index)?))
        }
        Some("uevent") if name.starts_with("event") => {
            Some(Entry::new(K_CHAR_UEVENT, input_devfs_id(index)?))
        }
        None if name.starts_with("input") => Some(Entry::new(K_INPUT_DEV_DIR, index)),
        None => Some(Entry::new(K_INPUT_DEV_LINK, index)),
        Some("device") if name.starts_with("event") => {
            Some(Entry::new(K_INPUT_DEV_LINK, index))
        }
        Some(t) => {
            let t = t.strip_prefix("device/").unwrap_or(t);
            resolve_input_device_tail(index, Some(t))
        }
    }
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
        Some("addr_len") => Entry::new(K_NET_ADDR_LEN, iface),
        Some("broadcast") => Entry::new(K_NET_BROADCAST, iface),
        Some("carrier") => Entry::new(K_NET_CARRIER, iface),
        Some("carrier_changes") => Entry::new(K_NET_CARRIER_CHANGES, iface),
        Some("flags") => Entry::new(K_NET_FLAGS, iface),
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
        Some("stat") => Entry::new(K_BLOCK_STAT, index),
        Some("inflight") => Entry::new(K_BLOCK_INFLIGHT, index),
        Some("removable") => Entry::new(K_BLOCK_REMOVABLE, index),
        Some(queue) => {
            let rest = queue.strip_prefix("queue")?;
            let attr = if rest.is_empty() {
                return Some(Entry::new(K_BLOCK_QUEUE_DIR, index));
            } else {
                rest.strip_prefix('/')?
            };
            match attr {
                "logical_block_size" => Entry::new(K_BLOCK_QUEUE_LOGICAL, index),
                // The block layer issues transfers in units of this device's
                // sector size.  ATA IDENTIFY physical-sector data and
                // virtio-blk topology are not parsed, so a distinct
                // `physical_block_size` is not claimed.
                "hw_sector_size" => Entry::new(K_BLOCK_QUEUE_HW_SECTOR, index),
                // `physical_block_size` is the same value Linux falls back
                // to when the device does not report a distinct physical
                // size; this driver does not parse that field, so it reports
                // the logical size, which is the honest lower bound.
                "physical_block_size" => Entry::new(K_BLOCK_QUEUE_PHYSICAL, index),
                // This kernel transfers one extent per command, so the
                // minimum and optimal I/O sizes are exactly one sector and
                // one page; `max_sectors_kb` is bounded by the driver's
                // single-command DMA buffer.  `max_segment_size` is that same
                // bound in KiB.
                "min_io_size" => Entry::new(K_BLOCK_QUEUE_MIN_IO, index),
                "optimal_io_size" => Entry::new(K_BLOCK_QUEUE_OPTIMAL_IO, index),
                "max_segments" => Entry::new(K_BLOCK_QUEUE_MAX_SEG_KB, index),
                "max_sectors_kb" => Entry::new(K_BLOCK_QUEUE_MAX_SECTORS_KB, index),
                // Boolean/small-integer queue flags.  Each value is the real
                // state of this block layer, not a Linux default: MQ is off
                // (one queue per device), there is no merge, no polling, no
                // DAX and no writeback throttling.
                "mq" => Entry::new(K_BLOCK_QUEUE_MQ, index),
                "nomerges" => Entry::new(K_BLOCK_QUEUE_NOMERGE, index),
                "add_random" => Entry::new(K_BLOCK_QUEUE_ADD_RANDOM, index),
                "io_poll" => Entry::new(K_BLOCK_QUEUE_IO_POLL, index),
                "dax" => Entry::new(K_BLOCK_QUEUE_DAX, index),
                "wbt_stable" => Entry::new(K_BLOCK_QUEUE_WBT_STABLE, index),
                "wbt_lat_usec" => Entry::new(K_BLOCK_QUEUE_WBT_LAT, index),
                _ => return None,
            }
        }
        Some(_) => return None,
    };
    Some(entry)
}

fn drm_pci_index() -> Option<u16> {
    let (b, d, f) = crate::drm::pci_address()?;
    let mut addr = [0u8; 16];
    let n = format_into(&mut addr, format_args!("0000:{:02x}:{:02x}.{}", b, d, f));
    let name = core::str::from_utf8(&addr[..n]).ok()?;
    pci_by_addr(name).map(|i| i as u16)
}

/// Resolve the files below a DRM device symlink (`.../device/...`).  The DRM
/// node's `device` is the virtio-gpu PCI function; `drm/` lists the nodes
/// that function owns and `subsystem` names the bus.
fn resolve_drm_device_tail(tail: Option<&str>) -> Option<Entry> {
    let entry = match tail {
        None => Entry::new(K_DRM_DEVICE_LINK, 0),
        Some("drm") => Entry::new(K_PCI_DRM_DIR, 0),
        Some("uevent") => Entry::new(K_PCI_UEVENT, drm_pci_index()?),
        Some("subsystem") => Entry::new(K_DRM_SUBSYSTEM_LINK, 0),
        // libdrm's drmGetDevice2/drmGetDevices2 read these five attributes
        // under /sys/dev/char/226:{0,128}/device before it will treat the
        // node as a DRM device.  Without them Mesa's loader falls back to
        // "display-only" and asks for a separate compatible render node.
        Some("vendor") => Entry::new(K_PCI_VENDOR, drm_pci_index()?),
        Some("device") => Entry::new(K_PCI_DEVICE, drm_pci_index()?),
        Some("revision") => Entry::new(K_PCI_REVISION, drm_pci_index()?),
        Some("subsystem_vendor") => Entry::new(K_PCI_SUBSYS_VENDOR, drm_pci_index()?),
        Some("subsystem_device") => Entry::new(K_PCI_SUBSYS_DEVICE, drm_pci_index()?),
        Some("irq") => Entry::new(K_PCI_IRQ, drm_pci_index()?),
        Some("drm/card0") => Entry::new(K_DRM_CARD_DIR, 0),
        Some("drm/card0/dev") => Entry::new(K_DRM_DEV, 0),
        Some("drm/card0/uevent") => Entry::new(K_DRM_UEVENT, 0),
        Some("drm/card0/card0-Virtual-1") => Entry::new(K_DRM_CONNECTOR_DIR, 0),
        Some("drm/card0/card0-Virtual-1/status") => {
            Entry::new(K_DRM_CONNECTOR_STATUS, 0)
        }
        Some("drm/card0/card0-Virtual-1/modes") => {
            Entry::new(K_DRM_CONNECTOR_MODES, 0)
        }
        Some("drm/card0/card0-Virtual-1/enabled") => {
            Entry::new(K_DRM_CONNECTOR_ENABLED, 0)
        }
        Some("drm/renderD128") => Entry::new(K_DRM_RENDER_DIR, 0),
        Some("drm/renderD128/dev") => Entry::new(K_DRM_RENDER_DEV, 0),
        Some("drm/renderD128/uevent") => Entry::new(K_DRM_RENDER_UEVENT, 0),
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
    if name == "renderD128" {
        let entry = match tail {
            None if dir_kind == K_DRM_CARD_LINK => Entry::new(K_DRM_RENDER_LINK, 0),
            None => Entry::new(K_DRM_RENDER_DIR, 0),
            Some("dev") => Entry::new(K_DRM_RENDER_DEV, 0),
            Some("uevent") => Entry::new(K_DRM_RENDER_UEVENT, 0),
            // The render class/dir symlink resolves to
            // `/sys/devices/virtual/drm/renderD128`; libdrm appends `/device`
            // and expects the same PCI parent as card0.  Keep `device` as the
            // PCI *device id* file for `.../device/device`.
            Some("device") => Entry::new(K_DRM_DEVICE_LINK, 0),
            Some(t) => resolve_drm_device_tail(Some(t))?,
        };
        return Some(entry);
    }
    if name != "card0" {
        return None;
    }
    let entry = match tail {
        None => Entry::new(dir_kind, 0),
        Some("dev") => Entry::new(K_DRM_DEV, 0),
        Some("uevent") => Entry::new(K_DRM_UEVENT, 0),
        Some("device") => Entry::new(K_DRM_DEVICE_LINK, 0),
        Some(t) if t.starts_with("device/") => {
            resolve_drm_device_tail(Some(&t["device/".len()..]))?
        }
        Some("card0-Virtual-1") => Entry::new(K_DRM_CONNECTOR_DIR, 0),
        Some("card0-Virtual-1/status") => Entry::new(K_DRM_CONNECTOR_STATUS, 0),
        Some("card0-Virtual-1/modes") => Entry::new(K_DRM_CONNECTOR_MODES, 0),
        Some("card0-Virtual-1/enabled") => Entry::new(K_DRM_CONNECTOR_ENABLED, 0),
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
    if (major, minor) == (DRM_MAJOR, DRM_CARD_MINOR) && crate::drm::present() {
        let entry = match tail {
            None => Entry::new(K_DRM_CARD_LINK, 0),
            Some("dev") => Entry::new(K_DRM_DEV, 0),
            Some("uevent") => Entry::new(K_DRM_UEVENT, 0),
            Some("device") => Entry::new(K_DRM_DEVICE_LINK, 0),
            Some(t) if t.starts_with("device/") => {
                resolve_drm_device_tail(Some(&t["device/".len()..]))?
            }
            Some(_) => return None,
        };
        return Some(entry);
    }
    if (major, minor) == (DRM_MAJOR, 128) && crate::drm::present() {
        let entry = match tail {
            None => Entry::new(K_DRM_RENDER_LINK, 0),
            Some("dev") => Entry::new(K_DRM_RENDER_DEV, 0),
            Some("uevent") => Entry::new(K_DRM_RENDER_UEVENT, 0),
            Some("device") => Entry::new(K_DRM_DEVICE_LINK, 0),
            Some(t) if t.starts_with("device/") => {
                resolve_drm_device_tail(Some(&t["device/".len()..]))?
            }
            Some(_) => return None,
        };
        return Some(entry);
    }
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

fn resolve_usb(rest: &str, dir_kind: u8) -> Option<Entry> {
    let (name, tail) = match rest.split_once('/') {
        Some((n, t)) => (n, Some(t)),
        None => (rest, None),
    };
    let index = usb_by_name(name)?;
    let root = index == USB_ROOT;
    let info = if root {
        None
    } else {
        Some(crate::usb::device_info(index as usize)?)
    };
    let entry = match tail {
        None => Entry::new(dir_kind, index),
        Some("idVendor") if !root => Entry::new(K_USB_ID_VENDOR, index),
        Some("idProduct") if !root => Entry::new(K_USB_ID_PRODUCT, index),
        Some("bDeviceClass") if !root => Entry::new(K_USB_BDEVICE_CLASS, index),
        Some("bDeviceSubClass") if !root => Entry::new(K_USB_BDEVICE_SUBCLASS, index),
        Some("bDeviceProtocol") if !root => Entry::new(K_USB_BDEVICE_PROTOCOL, index),
        Some("speed") => Entry::new(K_USB_SPEED, index),
        Some("version") if !root => Entry::new(K_USB_VERSION, index),
        Some("bNumPorts") if root || info.map_or(false, |d| d.is_hub) => {
            Entry::new(K_USB_BNUM_PORTS, index)
        }
        Some("busnum") => Entry::new(K_USB_BUSNUM, index),
        Some("devnum") => Entry::new(K_USB_DEVNUM, index),
        Some("port_number") => Entry::new(K_USB_PORT_NUMBER, index),
        Some("uevent") => Entry::new(K_USB_UEVENT, index),
        Some(_) => return None,
    };
    Some(entry)
}

fn resolve_memory(rest: &str) -> Option<Entry> {
    if rest == "block_size_bytes" {
        return Some(Entry::new(K_MEMORY_BLOCK_SIZE, 0));
    }
    let (name, tail) = match rest.split_once('/') {
        Some((n, t)) => (n, Some(t)),
        None => (rest, None),
    };
    let index = memory_block_index(name)?;
    let entry = match tail {
        None => Entry::new(K_MEMORY_DIR, index as u16),
        Some("online") => Entry::new(K_MEMORY_ONLINE, index as u16),
        Some("state") => Entry::new(K_MEMORY_STATE, index as u16),
        Some("phys_index") => Entry::new(K_MEMORY_PHYS_INDEX, index as u16),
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
        Some("topology/core_cpus") => Entry::new(K_CPU_CORE_CPUS, cpu),
        Some("topology/core_cpus_list") => Entry::new(K_CPU_CORE_CPUS_LIST, cpu),
        Some("topology/thread_siblings_list") => {
            Entry::new(K_CPU_THREAD_SIBLINGS_LIST, cpu)
        }
        Some("topology/core_siblings_list") => {
            Entry::new(K_CPU_CORE_SIBLINGS_LIST, cpu)
        }
        Some("cache") => Entry::new(K_CPU_CACHE_DIR, cpu),
        Some(t) if t.starts_with("cache/") => {
            let rest = &t["cache/".len()..];
            let (idx_s, leaf) = match rest.split_once('/') {
                Some((i, l)) => (i, Some(l)),
                None => (rest, None),
            };
            let idx: u8 = parse_u16(idx_s.strip_prefix("index")?)? as u8;
            if idx >= cache_count() {
                return None;
            }
            let e = cache_entry(cpu as usize, idx);
            let entry = match leaf {
                None => Entry::new(K_CPU_CACHE_INDEX_DIR, e),
                Some("size") => Entry::new(K_CACHE_SIZE, e),
                Some("level") => Entry::new(K_CACHE_LEVEL, e),
                Some("type") => Entry::new(K_CACHE_TYPE, e),
                Some("shared_cpu_list") => Entry::new(K_CACHE_SHARED_LIST, e),
                Some("shared_cpu_map") => Entry::new(K_CACHE_SHARED_MAP, e),
                Some("coherency_line_size") => Entry::new(K_CACHE_LINE, e),
                Some("ways_of_associativity") => Entry::new(K_CACHE_WAYS, e),
                Some("number_of_sets") => Entry::new(K_CACHE_SETS, e),
                Some("physical_line_partition") => Entry::new(K_CACHE_PARTITION, e),
                Some(_) => return None,
            };
            return Some(entry);
        }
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
        Some("uevent") => Entry::new(K_PCI_UEVENT, index),
        Some("subsystem") => Entry::new(K_DRM_SUBSYSTEM_LINK, 0),
        Some("drm") => Entry::new(K_PCI_DRM_DIR, 0),
        Some("drm/card0") => Entry::new(K_DRM_CARD_DIR, 0),
        Some("drm/card0/dev") => Entry::new(K_DRM_DEV, 0),
        Some("drm/card0/uevent") => Entry::new(K_DRM_UEVENT, 0),
        Some("drm/card0/card0-Virtual-1/status") => {
            Entry::new(K_DRM_CONNECTOR_STATUS, 0)
        }
        Some("drm/card0/card0-Virtual-1/modes") => {
            Entry::new(K_DRM_CONNECTOR_MODES, 0)
        }
        Some("drm/card0/card0-Virtual-1/enabled") => {
            Entry::new(K_DRM_CONNECTOR_ENABLED, 0)
        }
        Some("drm/renderD128") => Entry::new(K_DRM_RENDER_DIR, 0),
        Some("drm/renderD128/dev") => Entry::new(K_DRM_RENDER_DEV, 0),
        Some("drm/renderD128/uevent") => Entry::new(K_DRM_RENDER_UEVENT, 0),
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

fn resolve_module(rest: &str) -> Option<Entry> {
    let (name, tail) = match rest.split_once('/') {
        Some((n, t)) => (n, Some(t)),
        None => (rest, None),
    };
    if name.is_empty() {
        return None;
    }
    let slot = crate::module::slot_by_name(name.as_bytes())?;
    let entry = match tail {
        None => Entry::new(K_MODULE_DIR, slot as u16),
        Some("refcnt") => Entry::new(K_MODULE_REF, slot as u16),
        Some("size") => Entry::new(K_MODULE_SIZE, slot as u16),
        Some("initstate") => Entry::new(K_MODULE_INITSTATE, slot as u16),
        Some("parameters") => Entry::new(K_MODULE_PARAM_DIR, slot as u16),
        Some(p) => {
            let key = p.strip_prefix("parameters/")?;
            if key.is_empty() || key.contains('/') {
                return None;
            }
            let idx = crate::module::param_index(slot, key.as_bytes())?;
            Entry::new(K_MODULE_PARAM, (slot as u16) | ((idx as u16) << 8))
        }
    };
    Some(entry)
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
        "/sys/class/power_supply" => {
            return Some(dir_entry(K_CLASS_EMPTY, CLASS_EMPTY_POWER_SUPPLY))
        }
        "/sys/class/thermal" => {
            if crate::acpi_platform::thermal_count() == 0 {
                return Some(dir_entry(K_CLASS_EMPTY, CLASS_EMPTY_THERMAL));
            }
            return Some(dir_entry(K_THERMAL_DIR, 0));
        }
        _ if path.starts_with("/sys/class/thermal/thermal_zone") => {
            let rest = &path["/sys/class/thermal/thermal_zone".len()..];
            let (idx_s, leaf) = match rest.split_once('/') {
                Some((i, l)) => (i, Some(l)),
                None => (rest, None),
            };
            let idx: u16 = idx_s.parse::<u16>().ok()?;
            if idx as u32 >= crate::acpi_platform::thermal_count() {
                return None;
            }
            return Some(match leaf {
                None => dir_entry(K_THERMAL_DIR, idx),
                Some("temp") => Entry::new(K_THERMAL_TEMP, idx),
                Some("type") => Entry::new(K_THERMAL_TYPE, idx),
                Some(_) => return None,
            });
        }
        "/sys/class/power_supply" if crate::acpi_platform::battery_count() > 0 => {
            return Some(dir_entry(K_BATTERY_DIR, 0))
        }
        _ if path.starts_with("/sys/class/power_supply/BAT") => {
            let rest = path
                .strip_prefix("/sys/class/power_supply/BAT")
                .unwrap_or("");
            let (idx_s, leaf) = match rest.split_once('/') {
                Some((i, l)) => (i, Some(l)),
                None => (rest, None),
            };
            let idx: u16 = idx_s.parse::<u16>().ok()?;
            if idx as u32 >= crate::acpi_platform::battery_count() {
                return None;
            }
            return Some(match leaf {
                None => dir_entry(K_BATTERY_DIR, idx),
                Some("capacity") => Entry::new(K_BATTERY_CAPACITY, idx),
                Some("status") => Entry::new(K_BATTERY_STATUS, idx),
                Some("uevent") => Entry::new(K_BATTERY_UEVENT, idx),
                Some(_) => return None,
            });
        }
        "/sys/class/leds" => return Some(dir_entry(K_CLASS_EMPTY, CLASS_EMPTY_LEDS)),
        "/sys/class/hwmon" => return Some(dir_entry(K_CLASS_EMPTY, CLASS_EMPTY_HWMON)),
        "/sys/class/sound" if sound_present() => return Some(dir_entry(K_CLASS_SOUND, 0)),
        "/sys/class/sound/card0" if sound_present() => {
            return Some(dir_entry(K_SOUND_CARD_DIR, 0))
        }
        "/sys/class/sound/card0/number" if sound_present() => {
            return Some(Entry::new(K_SOUND_CARD_NUMBER, 0))
        }
        "/sys/class/sound/card0/uevent" if sound_present() => {
            return Some(Entry::new(K_SOUND_CARD_UEVENT, 0))
        }
        "/sys/class/drm" if crate::drm::present() => return Some(dir_entry(K_CLASS_DRM, 0)),
        "/sys/block" => return Some(dir_entry(K_BLOCK, 0)),
        "/sys/bus" => return Some(dir_entry(K_BUS, 0)),
        "/sys/bus/pci" => return Some(dir_entry(K_BUS_PCI, 0)),
        "/sys/bus/pci/devices" => return Some(dir_entry(K_PCI_DEVICES, 0)),
        "/sys/bus/pci/drivers" => return Some(dir_entry(K_PCI_DRIVERS, 0)),
        "/sys/bus/usb" if crate::usb::present() => return Some(dir_entry(K_BUS_USB, 0)),
        "/sys/bus/usb/devices" if crate::usb::present() => {
            return Some(dir_entry(K_USB_DEVICES, 0))
        }
        "/sys/fs" => return Some(dir_entry(K_FS, 0)),
        // cgroup v2's canonical mount point.  This kernel has no cgroup
        // controllers and no task membership accounting, so the directory
        // exists (Linux always exposes it) with only the attributes whose
        // value is unambiguous: an empty `cgroup.controllers` and the live
        // task list that `cgroup.procs` would show for the root group.
        "/sys/fs/cgroup" => return Some(dir_entry(K_CGROUP2_ROOT, 0)),
        "/sys/fs/cgroup/cgroup.controllers" => {
            return Some(Entry::new(K_CGROUP2_CONTROLLERS, 0))
        }
        "/sys/fs/cgroup/cgroup.procs" => return Some(Entry::new(K_CGROUP2_PROCS, 0)),
        // `/sys/fs/ffs2` is the short alias used by the shipped image and
        // documentation; the mount table/`/proc/mounts` type is `ferrumfs2`,
        // and both names resolve the same live counters.
        "/sys/fs/ferrumfs2" | "/sys/fs/ffs2" => {
            return Some(dir_entry(K_FS_FFS2_DIR, 0))
        }
        "/sys/fs/ferrumfs2/block_size" | "/sys/fs/ffs2/block_size" => {
            return Some(Entry::new(K_FS_FFS2_ATTR, FFS2_ATTR_BLOCK_SIZE))
        }
        "/sys/fs/ferrumfs2/free_blocks" | "/sys/fs/ffs2/free_blocks" => {
            return Some(Entry::new(K_FS_FFS2_ATTR, FFS2_ATTR_FREE_BLOCKS))
        }
        "/sys/fs/ferrumfs2/total_blocks" | "/sys/fs/ffs2/total_blocks" => {
            return Some(Entry::new(K_FS_FFS2_ATTR, FFS2_ATTR_TOTAL_BLOCKS))
        }
        "/sys/fs/ferrumfs2/label" | "/sys/fs/ffs2/label" => {
            return Some(Entry::new(K_FS_FFS2_ATTR, FFS2_ATTR_LABEL))
        }
        "/sys/module" => return Some(dir_entry(K_MODULE, 0)),
        "/sys/power" => return Some(dir_entry(K_POWER, 0)),
        "/sys/power/state" => return Some(Entry::new(K_POWER_STATE, 0)),
        "/sys/power/disk" => return Some(Entry::new(K_POWER_DISK, 0)),
        "/sys/kernel" => return Some(dir_entry(K_KERNEL, 0)),
        "/sys/kernel/platform" => return Some(dir_entry(K_PLATFORM_DIR, 0)),
        "/sys/kernel/platform/iommu" => return Some(Entry::new(K_PLATFORM_IOMMU, 0)),
        "/sys/kernel/platform/iommu/state" => {
            return Some(Entry::new(K_PLATFORM_IOMMU_STATE, 0))
        }
        "/sys/kernel/platform/iommu/units" => {
            return Some(Entry::new(K_PLATFORM_IOMMU_UNITS, 0))
        }
        "/sys/kernel/platform/iommu/domains" => {
            return Some(Entry::new(K_PLATFORM_IOMMU_DOMAINS, 0))
        }
        "/sys/kernel/platform/pcie/ecam" => {
            return Some(Entry::new(K_PLATFORM_PCIE_ECAM, 0))
        }
        "/sys/kernel/platform/pcie/devices" => {
            return Some(Entry::new(K_PLATFORM_PCIE_DEVICES, 0))
        }
        "/sys/kernel/platform/acpi/sleep" => {
            return Some(Entry::new(K_PLATFORM_ACPI_SLEEP, 0))
        }
        "/sys/kernel/platform/acpi/objects" => {
            return Some(Entry::new(K_PLATFORM_ACPI_OBJECTS, 0))
        }
        "/sys/kernel/platform/display" => {
            return Some(Entry::new(K_PLATFORM_DISPLAY, 0))
        }
        "/sys/kernel/platform/display/edid" => {
            return Some(Entry::new(K_PLATFORM_DISPLAY_EDID, 0))
        }
        "/sys/kernel/osrelease" => return Some(Entry::new(K_OSRELEASE, 0)),
        "/sys/kernel/version" => return Some(Entry::new(K_KERNEL_VERSION, 0)),
        "/sys/kernel/hostname" => return Some(Entry::new(K_KERNEL_HOSTNAME, 0)),
        "/sys/kernel/mm" => return Some(dir_entry(K_KERNEL_MM_DIR, 0)),
        "/sys/kernel/mm/transparent_hugepage" => {
            return Some(dir_entry(K_KERNEL_MM_THP_DIR, 0))
        }
        "/sys/kernel/mm/transparent_hugepage/enabled" => {
            return Some(Entry::new(K_THP_ENABLED, 0))
        }
        "/sys/kernel/mm/transparent_hugepage/defrag" => {
            return Some(Entry::new(K_THP_DEFRAG, 0))
        }
        // The remaining standard THP attributes.  This kernel maps no huge
        // pages, so `shmem_enabled`/`use_zero_page` report the `never`/`0`
        // setting the lack of an implementation implies, and the per-size
        // `hugepages-*` directory reports a zero pool instead of a made-up
        // count.  A reader that needs the pool sees that none is configured.
        "/sys/kernel/mm/transparent_hugepage/shmem_enabled" => {
            return Some(Entry::new(K_THP_SHMEM_ENABLED, 0))
        }
        "/sys/kernel/mm/transparent_hugepage/use_zero_page" => {
            return Some(Entry::new(K_THP_USE_ZERO_PAGE, 0))
        }
        "/sys/kernel/mm/transparent_hugepage/hugepages-2048kB" => {
            return Some(dir_entry(K_THP_HUGEPAGES_DIR, 0))
        }
        "/sys/kernel/mm/transparent_hugepage/hugepages-2048kB/nr_hugepages" => {
            return Some(Entry::new(K_THP_HUGEPAGES_COUNT, 0))
        }
        "/sys/kernel/mm/transparent_hugepage/hugepages-2048kB/size_kb" => {
            return Some(Entry::new(K_THP_HUGEPAGES_SIZE, 0))
        }
        "/sys/dev" => return Some(dir_entry(K_DEV, 0)),
        "/sys/dev/char" => return Some(dir_entry(K_DEV_CHAR, 0)),
        "/sys/dev/block" => return Some(dir_entry(K_DEV_BLOCK, 0)),
        "/sys/devices" => return Some(dir_entry(K_DEVICES, 0)),
        "/sys/devices/system" => return Some(dir_entry(K_DEVICES_SYSTEM, 0)),
        "/sys/devices/system/cpu" => return Some(dir_entry(K_CPU_ROOT, 0)),
        "/sys/devices/system/memory" => return Some(dir_entry(K_DEVICES_SYSTEM_MEMORY, 0)),
        "/sys/devices/system/memory/block_size_bytes" => {
            return Some(Entry::new(K_MEMORY_BLOCK_SIZE, 0))
        }
        "/sys/devices/system/node" => return Some(dir_entry(K_DEVICES_SYSTEM_NODE, 0)),
        "/sys/devices/system/node/possible" => {
            return Some(Entry::new(K_NODE_POSSIBLE, 0))
        }
        "/sys/devices/system/node/online" => return Some(Entry::new(K_NODE_ONLINE, 0)),
        "/sys/devices/system/node/node0" => return Some(dir_entry(K_NODE_DIR, 0)),
        "/sys/devices/system/node/node0/meminfo" => {
            return Some(Entry::new(K_NODE_MEMINFO, 0))
        }
        "/sys/devices/system/node/node0/cpulist" => {
            return Some(Entry::new(K_NODE_CPULIST, 0))
        }
        "/sys/devices/system/node/node0/cpumap" => {
            return Some(Entry::new(K_NODE_CPUMAP, 0))
        }
        "/sys/devices/system/node/node0/distance" => {
            return Some(Entry::new(K_NODE_DISTANCE, 0))
        }
        "/sys/devices/system/cpu/possible" => return Some(Entry::new(K_CPU_POSSIBLE, 0)),
        "/sys/devices/system/cpu/present" => return Some(Entry::new(K_CPU_PRESENT, 0)),
        "/sys/devices/system/cpu/online" => return Some(Entry::new(K_CPU_ONLINE, 0)),
        "/sys/devices/system/cpu/offline" => return Some(Entry::new(K_CPU_OFFLINE, 0)),
        "/sys/devices/system/cpu/kernel_max" => return Some(Entry::new(K_CPU_KERNEL_MAX, 0)),
        "/sys/devices/system/cpu/isolated" => return Some(Entry::new(K_CPU_ISOLATED, 0)),
        "/sys/devices/system/cpu/nohz_full" => return Some(Entry::new(K_CPU_NOHZ, 0)),
        "/sys/devices/pci0000:00" => return Some(dir_entry(K_PCI_ROOT_DIR, 0)),
        "/sys/devices/virtual" => return Some(dir_entry(K_DEVICES_VIRTUAL, 0)),
        "/sys/devices/virtual/net" => return Some(dir_entry(K_DEVICES_VIRTUAL_NET, 0)),
        "/sys/devices/virtual/block" => return Some(dir_entry(K_DEVICES_VIRTUAL_BLOCK, 0)),
        "/sys/devices/virtual/drm" if crate::drm::present() => {
            return Some(dir_entry(K_DEVICES_VIRTUAL_DRM, 0))
        }
        "/sys/devices/virtual/input" => {
            return Some(dir_entry(K_DEVICES_VIRTUAL_INPUT, 0))
        }
        "/sys/devices/virtual/char" => return Some(dir_entry(K_DEVICES_VIRTUAL_CHAR, 0)),
        "/sys/devices/virtual/usb" if crate::usb::present() => {
            return Some(dir_entry(K_DEVICES_VIRTUAL_USB, 0))
        }
        _ => {}
    }
    if let Some(rest) = path.strip_prefix("/sys/class/net/") {
        return resolve_net(rest, K_NET_IFACE_LINK);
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
    if let Some(rest) = path.strip_prefix("/sys/class/input/") {
        return resolve_input(rest);
    }
    if let Some(rest) = path.strip_prefix("/sys/devices/virtual/input/") {
        return resolve_input(rest);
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
    if let Some(rest) = path.strip_prefix("/sys/devices/pci0000:00/") {
        return resolve_pci(rest);
    }
    if let Some(rest) = path.strip_prefix("/sys/dev/block/") {
        return resolve_dev_block(rest);
    }
    if let Some(rest) = path.strip_prefix("/sys/class/block/") {
        return resolve_block(rest, K_BLOCK_DEV_LINK);
    }
    if let Some(rest) = path.strip_prefix("/sys/class/misc/") {
        let (name, tail) = match rest.split_once('/') {
            Some((n, t)) => (n, Some(t)),
            None => (rest, None),
        };
        let id = char_by_name(name)?;
        let d = devfs::info(id as u16)?;
        if d.major != 10 {
            return None;
        }
        let entry = match tail {
            None => Entry::new(K_DEV_CHAR_LINK, id as u16),
            Some("dev") => Entry::new(K_CHAR_DEV, id as u16),
            Some("uevent") => Entry::new(K_CHAR_UEVENT, id as u16),
            Some(_) => return None,
        };
        return Some(entry);
    }
    if let Some(rest) = path.strip_prefix("/sys/class/tty/") {
        let (name, tail) = match rest.split_once('/') {
            Some((n, t)) => (n, Some(t)),
            None => (rest, None),
        };
        if name != "tty" && name != "console" && name != "ptmx" {
            return None;
        }
        let id = char_by_name(name)?;
        let entry = match tail {
            None => Entry::new(K_DEV_CHAR_LINK, id as u16),
            Some("dev") => Entry::new(K_CHAR_DEV, id as u16),
            Some("uevent") => Entry::new(K_CHAR_UEVENT, id as u16),
            Some(_) => return None,
        };
        return Some(entry);
    }
    if let Some(rest) = path.strip_prefix("/sys/class/input/") {
        let (name, tail) = match rest.split_once('/') {
            Some((n, t)) => (n, Some(t)),
            None => (rest, None),
        };
        if !name.starts_with("event") {
            return None;
        }
        let id = char_by_name(name)?;
        let entry = match tail {
            None => Entry::new(K_DEV_CHAR_LINK, id as u16),
            Some("dev") => Entry::new(K_CHAR_DEV, id as u16),
            Some("uevent") => Entry::new(K_CHAR_UEVENT, id as u16),
            Some(_) => return None,
        };
        return Some(entry);
    }
    if let Some(rest) = path.strip_prefix("/sys/devices/system/cpu/") {
        return resolve_cpu(rest);
    }
    if let Some(rest) = path.strip_prefix("/sys/bus/pci/devices/") {
        return resolve_pci(rest);
    }
    if let Some(rest) = path.strip_prefix("/sys/bus/usb/devices/") {
        return resolve_usb(rest, K_USB_DEV_LINK);
    }
    if let Some(rest) = path.strip_prefix("/sys/devices/virtual/usb/") {
        return resolve_usb(rest, K_USB_DEV_DIR);
    }
    if let Some(rest) = path.strip_prefix("/sys/devices/system/memory/") {
        return resolve_memory(rest);
    }
    if let Some(rest) = path.strip_prefix("/sys/class/sound/") {
        // The class directory and every child must agree: if the HDA driver
        // did not register the ALSA nodes, no child path resolves.
        if !sound_present() {
            return None;
        }
        if rest == "card0" {
            return Some(dir_entry(K_SOUND_CARD_DIR, 0));
        }
        let (name, tail) = match rest.split_once('/') {
            Some((n, t)) => (n, Some(t)),
            None => (rest, None),
        };
        let id = sound_dev_by_name(name)?;
        let entry = match tail {
            None => Entry::new(K_DEV_CHAR_LINK, id as u16),
            Some("dev") => Entry::new(K_CHAR_DEV, id as u16),
            Some("uevent") => Entry::new(K_CHAR_UEVENT, id as u16),
            Some(_) => return None,
        };
        return Some(entry);
    }
    if let Some(rest) = path.strip_prefix("/sys/class/drm/") {
        if let Some(tail) = rest.strip_prefix("renderD128") {
            if !crate::drm::present() {
                return None;
            }
            let id = char_by_name("renderD128")?;
            let entry = match tail {
                "" => Entry::new(K_DEV_CHAR_LINK, id as u16),
                "/dev" => Entry::new(K_CHAR_DEV, id as u16),
                "/uevent" => Entry::new(K_CHAR_UEVENT, id as u16),
                _ => return None,
            };
            return Some(entry);
        }
        return resolve_drm_card(rest, K_DRM_CARD_LINK);
    }
    if let Some(rest) = path.strip_prefix("/sys/fs/") {
        return resolve_fs_name(rest);
    }
    if let Some(rest) = path.strip_prefix("/sys/module/") {
        return resolve_module(rest);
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
            | K_USB_DEV_LINK
            | K_DRM_DEVICE_LINK
            | K_DRM_SUBSYSTEM_LINK
            | K_DRM_RENDER_LINK
            | K_INPUT_DEV_LINK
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
            | K_CLASS_EMPTY
            | K_DEVICES_SYSTEM
            | K_CPU_ROOT
            | K_CPU_DIR
            | K_CPU_TOPOLOGY
            | K_BUS
            | K_BUS_PCI
            | K_PCI_DEVICES
            | K_PCI_DEV_DIR
            | K_PCI_DRIVERS
            | K_PLATFORM_DIR
            | K_PLATFORM_IOMMU
            | K_THERMAL_DIR
            | K_BATTERY_DIR
            | K_FS
            | K_FS_NAME
            | K_CGROUP2_ROOT
            | K_MODULE
            | K_MODULE_DIR
            | K_MODULE_PARAM_DIR
            | K_POWER
            | K_CLASS_SOUND
            | K_SOUND_CARD_DIR
            | K_BUS_USB
            | K_USB_DEVICES
            | K_USB_DEV_DIR
            | K_DEVICES_SYSTEM_MEMORY
            | K_MEMORY_DIR
            | K_DEVICES_SYSTEM_NODE
            | K_NODE_DIR
            | K_KERNEL_MM_DIR
            | K_KERNEL_MM_THP_DIR
            | K_THP_HUGEPAGES_DIR
            | K_DEVICES_VIRTUAL_USB
            | K_DRM_RENDER_DIR
            | K_PCI_DRM_DIR
            | K_CPU_CACHE_DIR
            | K_CPU_CACHE_INDEX_DIR
            | K_PCI_ROOT_DIR
            | K_INPUT_DEV_DIR
            | K_INPUT_CAPS_DIR
            | K_INPUT_ID_DIR
            | K_DEVICES_VIRTUAL_INPUT
            | K_BLOCK_QUEUE_DIR
            | K_FS_FFS2_DIR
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
        K_USB_DEV_LINK => Entry::new(K_USB_DEV_DIR, e.arg),
        K_DRM_RENDER_LINK => Entry::new(K_DRM_RENDER_DIR, 0),
        K_DRM_SUBSYSTEM_LINK => Entry::new(K_BUS_PCI, 0),
        K_INPUT_DEV_LINK => Entry::new(K_INPUT_DEV_DIR, e.arg),
        K_DRM_DEVICE_LINK => {
            // The PCI device the DRM nodes belong to.  `drm_pci_index` gives
            // the live index; if it vanished between stat and open the caller
            // gets ENOENT from the attribute generator.
            Entry::new(K_PCI_DEV_DIR, drm_pci_index().unwrap_or(0))
        }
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
        K_DRM_RENDER_LINK => {
            if !crate::drm::present() {
                return None;
            }
            link_target_into(out, format_args!("../../devices/virtual/drm/renderD128"))
        }
        K_DRM_DEVICE_LINK => {
            let (b, d, f) = crate::drm::pci_address()?;
            link_target_into(
                out,
                format_args!("/sys/devices/pci0000:00/0000:{:02x}:{:02x}.{}", b, d, f),
            )
        }
        K_DRM_SUBSYSTEM_LINK => link_target_into(out, format_args!("/sys/bus/pci")),
        K_INPUT_DEV_LINK => link_target_into(
            out,
            format_args!("/sys/devices/virtual/input/input{}", e.arg),
        ),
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
        K_USB_DEV_LINK => {
            let mut nb = [0u8; 16];
            let n = usb_name(e.arg, &mut nb)?;
            let name = core::str::from_utf8(&nb[..n]).ok()?;
            link_target_into(out, format_args!("../../devices/virtual/usb/{}", name))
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
        K_NET_ADDR_LEN => out.line(format_args!("6\n")),
        K_NET_BROADCAST => {
            if iface == IFACE_LO {
                out.line(format_args!("00:00:00:00:00:00\n"));
            } else {
                out.line(format_args!("ff:ff:ff:ff:ff:ff\n"));
            }
        }
        K_NET_FLAGS => {
            // IFF_UP|IFF_BROADCAST|IFF_RUNNING for the physical NIC when its
            // carrier is up; loopback is IFF_UP|IFF_LOOPBACK.  This stack has
            // no multicast filter, so IFF_MULTICAST is not claimed.
            let flags: u32 = if iface == IFACE_LO {
                0x1 | 0x8
            } else {
                0x1 | 0x2 | if crate::net::netinfo().link != 0 { 0x40 } else { 0 }
            };
            out.line(format_args!("0x{:x}\n", flags));
        }
        K_NET_CARRIER_CHANGES => {
            let n = if iface == IFACE_LO {
                0
            } else {
                crate::net::link_info().changes
            };
            out.line(format_args!("{}\n", n));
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
        K_NET_CARRIER => {
            let carrier = if iface == IFACE_LO {
                1
            } else {
                (crate::net::netinfo().link != 0) as u8
            };
            out.line(format_args!("{}\n", carrier));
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
        K_BLOCK_QUEUE_LOGICAL | K_BLOCK_QUEUE_HW_SECTOR | K_BLOCK_QUEUE_PHYSICAL => {
            out.line(format_args!("{}\n", d.sector_size));
        }
        K_BLOCK_QUEUE_MIN_IO => out.line(format_args!("0\n")),
        K_BLOCK_QUEUE_OPTIMAL_IO => out.line(format_args!("0\n")),
        // One command carries at most the driver's DMA window.  The ATA
        // bus-master path moves one page of PRDT entries; report that bound
        // rather than a fabricated 128 KiB queue depth.
        K_BLOCK_QUEUE_MAX_SEG_KB => out.line(format_args!("1\n")),
        K_BLOCK_QUEUE_MAX_SECTORS_KB => {
            let kb = (d.sector_size as u64) / 1024;
            out.line(format_args!("{}\n", kb.max(1)))
        }
        K_BLOCK_QUEUE_MQ => out.line(format_args!("0\n")),
        K_BLOCK_QUEUE_NOMERGE => out.line(format_args!("0\n")),
        K_BLOCK_QUEUE_ADD_RANDOM => out.line(format_args!("0\n")),
        K_BLOCK_QUEUE_IO_POLL => out.line(format_args!("0\n")),
        K_BLOCK_QUEUE_DAX => out.line(format_args!("0\n")),
        K_BLOCK_QUEUE_WBT_STABLE => out.line(format_args!("0\n")),
        K_BLOCK_QUEUE_WBT_LAT => out.line(format_args!("0\n")),
        K_BLOCK_REMOVABLE => {
            let removable = matches!(d.kind, crate::block::DeviceKind::Usb { .. });
            out.line(format_args!("{}\n", removable as u8));
        }
        K_BLOCK_STAT => {
            let s = crate::block::io_stats(index as usize).ok_or(ENOENT)?;
            let scale = (d.sector_size as u64) / 512;
            let ms = s.ms_reading.saturating_add(s.ms_writing);
            out.line(format_args!(
                "{} 0 {} {} {} 0 {} {} {} {} {}\n",
                s.reads,
                s.sectors_read.saturating_mul(scale),
                s.ms_reading,
                s.writes,
                s.sectors_written.saturating_mul(scale),
                s.ms_writing,
                s.inflight_read.saturating_add(s.inflight_write),
                ms,
                ms,
            ));
        }
        K_BLOCK_INFLIGHT => {
            let s = crate::block::io_stats(index as usize).ok_or(ENOENT)?;
            out.line(format_args!("{} {}\n", s.inflight_read, s.inflight_write));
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
        K_DRM_CONNECTOR_MODES => {
            // The same preferred mode the KMS GETCONNECTOR ioctl reports.
            let (w, h) = crate::drm::display_geometry().ok_or(ENOENT)?;
            out.line(format_args!("{}x{}\n", w, h));
        }
        K_DRM_CONNECTOR_ENABLED => {
            // `enabled` means the connector is bound to a CRTC.  The kernel
            // scans out the console or a compositor buffer whenever the
            // display mode exists, so this is the live KMS state, not a
            // constant: a render-only/failed modeset has no mode and the
            // path does not resolve (`display_geometry` returns None).
            out.line(format_args!(
                "{}\n",
                if crate::drm::display_geometry().is_some() {
                    "enabled"
                } else {
                    "disabled"
                }
            ));
        }
        K_DRM_RENDER_DEV => out.line(format_args!("{}:{}\n", DRM_MAJOR, 128u16)),
        K_DRM_RENDER_UEVENT => out.line(format_args!(
            "MAJOR={}\nMINOR=128\nDEVNAME=dri/renderD128\nDEVTYPE=drm_minor\n",
            DRM_MAJOR
        )),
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
    let topo = cpuid_topology();
    match e.kind {
        K_CPU_POSSIBLE => {
            let mut b = [0u8; 32];
            let n = cpu_possible_list_into(&mut b);
            out.put(&b[..n]);
            out.put(b"\n");
        }
        K_CPU_PRESENT => {
            let mut b = [0u8; 32];
            let n = cpu_present_list_into(&mut b);
            out.put(&b[..n]);
            out.put(b"\n");
        }
        K_CPU_ONLINE => {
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
        K_CPU_CORE_ID => {
            out.line(format_args!("{}\n", cpu_core_id(e.arg as usize, topo)));
        }
        K_CPU_PACKAGE_ID => {
            out.line(format_args!("{}\n", cpu_package_id(e.arg as usize, topo)));
        }
        K_CPU_CORE_SIBLINGS => {
            out.line(format_args!("{:x}\n", package_mask(e.arg as usize, topo)));
        }
        K_CPU_THREAD_SIBLINGS | K_CPU_CORE_CPUS => {
            out.line(format_args!("{:x}\n", thread_mask(e.arg as usize, topo)));
        }
        K_CPU_CORE_SIBLINGS_LIST => {
            let mut b = [0u8; 64];
            let n = mask_list_into(package_mask(e.arg as usize, topo), &mut b);
            out.put(&b[..n]);
            out.put(b"\n");
        }
        K_CPU_THREAD_SIBLINGS_LIST | K_CPU_CORE_CPUS_LIST => {
            let mut b = [0u8; 64];
            let n = mask_list_into(thread_mask(e.arg as usize, topo), &mut b);
            out.put(&b[..n]);
            out.put(b"\n");
        }
        K_CPU_UEVENT => out.line(format_args!("MODALIAS=cpu:type:x86\n")),
        _ => return Err(EINVAL),
    }
    Ok(())
}

/// `/sys/devices/system/cpu/cpuN/cache/indexM/*` from CPUID leaf 4.  Nothing
/// is synthesized: a CPU whose CPUID reports no deterministic cache simply
/// has no `cache` directory (`cache_count()==0`).
fn emit_cache(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let cpu = cache_cpu(e.arg);
    let idx = cache_index(e.arg);
    if cpu >= crate::smp::MAX_CPUS || !crate::smp::is_online(cpu) {
        return Err(ENOENT);
    }
    let Some(c) = cpuid_cache(idx) else {
        return Err(ENOENT);
    };
    let topo = cpuid_topology();
    let _ = topo;
    let mut share_shift = 0u8;
    while (1u32 << share_shift) < c.sharing as u32 && share_shift < 31 {
        share_shift += 1;
    }
    let shared = cpu_shift_mask(cpu, share_shift);
    match e.kind {
        K_CACHE_SIZE => out.line(format_args!("{}K\n", c.size_bytes / 1024)),
        K_CACHE_LEVEL => out.line(format_args!("{}\n", c.level)),
        K_CACHE_TYPE => out.line(format_args!(
            "{}\n",
            match c.type_ {
                1 => "Data",
                2 => "Instruction",
                3 => "Unified",
                _ => "Unknown",
            }
        )),
        K_CACHE_SHARED_MAP => out.line(format_args!("{:x}\n", shared)),
        K_CACHE_SHARED_LIST => {
            let mut b = [0u8; 64];
            let n = mask_list_into(shared, &mut b);
            out.put(&b[..n]);
            out.put(b"\n");
        }
        K_CACHE_LINE => out.line(format_args!("{}\n", c.line)),
        K_CACHE_WAYS => out.line(format_args!("{}\n", c.ways)),
        K_CACHE_SETS => out.line(format_args!("{}\n", c.sets)),
        K_CACHE_PARTITION => out.line(format_args!("{}\n", c.partitions)),
        _ => return Err(EINVAL),
    }
    Ok(())
}

/// Linux `%*pb` bitmap formatting: highest 64-bit word first, each word in
/// lowercase hex without leading zeros, space separated, including trailing
/// zero words (libinput/udev parse the word positions).
fn bitmap_into(words: &[u64], out: &mut [u8; 160]) -> usize {
    let mut n = 0usize;
    if words.is_empty() {
        out[0] = b'0';
        return 1;
    }
    // Linux's `%*pb` starts at the highest non-zero word and always includes
    // word 0, so a 3-word bitmap prints one or two groups, never the leading
    // zero words of the fixed array.
    let last = words.iter().rposition(|&w| w != 0).unwrap_or(0);
    for i in (0..=last).rev() {
        if n != 0 && n < out.len() {
            out[n] = b' ';
            n += 1;
        }
        let mut tmp = [0u8; 16];
        let mut k = 0usize;
        let mut v = words[i];
        if v == 0 {
            tmp[0] = b'0';
            k = 1;
        }
        while v != 0 {
            tmp[k] = b"0123456789abcdef"[(v & 0xf) as usize];
            v >>= 4;
            k += 1;
        }
        while k > 0 && n < out.len() {
            k -= 1;
            out[n] = tmp[k];
            n += 1;
        }
    }
    n
}

/// `/sys/class/input/eventN/device/*` from the evdev driver's real state.
fn emit_input(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let idx = e.arg as u8;
    if !crate::evdev::present(idx) {
        return Err(ENOENT);
    }
    match e.kind {
        K_INPUT_NAME => out.line(format_args!("{}\n", crate::evdev::name(idx).ok_or(ENOENT)?)),
        K_INPUT_ID_BUSTYPE | K_INPUT_ID_VENDOR | K_INPUT_ID_PRODUCT
        | K_INPUT_ID_VERSION => {
            let (bus, vendor, product, version) =
                crate::evdev::id_info(idx).ok_or(ENOENT)?;
            let v = match e.kind {
                K_INPUT_ID_BUSTYPE => bus,
                K_INPUT_ID_VENDOR => vendor,
                K_INPUT_ID_PRODUCT => product,
                _ => version,
            };
            out.line(format_args!("{:04x}\n", v));
        }
        K_INPUT_CAP_EV => {
            let mut b = [0u8; 160];
            let n = bitmap_into(&[crate::evdev::event_bitmap(idx)], &mut b);
            out.put(&b[..n]);
            out.put(b"\n");
        }
        K_INPUT_CAP_KEY => {
            let mut b = [0u8; 160];
            let n = bitmap_into(crate::evdev::key_bitmap(idx), &mut b);
            out.put(&b[..n]);
            out.put(b"\n");
        }
        K_INPUT_CAP_REL => {
            let mut b = [0u8; 160];
            let n = bitmap_into(&[crate::evdev::rel_bitmap(idx)], &mut b);
            out.put(&b[..n]);
            out.put(b"\n");
        }
        K_INPUT_CAP_ABS => {
            let mut b = [0u8; 160];
            let n = bitmap_into(&[crate::evdev::abs_bitmap(idx)], &mut b);
            out.put(&b[..n]);
            out.put(b"\n");
        }
        // These are virtual devices: no firmware phys string, no unique id
        // and no INPUT_PROP_* flags are tracked by the evdev table.
        K_INPUT_PHYS | K_INPUT_UNIQ => out.put(b"\n"),
        K_INPUT_PROPERTIES => out.put(b"0\n"),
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
        K_PCI_UEVENT => {
            let subsys_v = d.read32(0x2c) & 0xffff;
            let subsys_d = (d.read32(0x2c) >> 16) & 0xffff;
            out.line(format_args!(
                "PCI_CLASS={:06x}\nPCI_ID={:04X}:{:04X}\nPCI_SUBSYS_ID={:04X}:{:04X}\nPCI_SLOT_NAME=0000:{:02x}:{:02x}.{}\nMODALIAS=pci:v{:08X}d{:08X}sv{:08X}sd{:08X}bc{:02x}sc{:02x}i{:02x}\n",
                ((d.class as u32) << 16) | ((d.subclass as u32) << 8) | d.prog_if as u32,
                d.vendor,
                d.device,
                subsys_v,
                subsys_d,
                d.bus,
                d.dev,
                d.func,
                d.vendor as u32,
                d.device as u32,
                subsys_v as u32,
                subsys_d as u32,
                d.class,
                d.subclass,
                d.prog_if
            ));
        }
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

fn emit_usb(e: Entry, out: &mut Sink) -> Result<(), i64> {
    if !crate::usb::present() {
        return Err(ENOENT);
    }
    let root = e.arg == USB_ROOT;
    let info = if root {
        None
    } else {
        Some(crate::usb::device_info(e.arg as usize).ok_or(ENOENT)?)
    };
    match e.kind {
        K_USB_ID_VENDOR => {
            let d = info.ok_or(ENOENT)?;
            out.line(format_args!("{:04x}\n", d.vid));
        }
        K_USB_ID_PRODUCT => {
            let d = info.ok_or(ENOENT)?;
            out.line(format_args!("{:04x}\n", d.pid));
        }
        K_USB_BDEVICE_CLASS => {
            let d = info.ok_or(ENOENT)?;
            out.line(format_args!("{:02x}\n", d.class));
        }
        K_USB_BDEVICE_SUBCLASS => {
            let d = info.ok_or(ENOENT)?;
            out.line(format_args!("{:02x}\n", d.subclass));
        }
        K_USB_BDEVICE_PROTOCOL => {
            let d = info.ok_or(ENOENT)?;
            out.line(format_args!("{:02x}\n", d.protocol));
        }
        K_USB_SPEED => {
            let mbps = if root {
                0
            } else {
                usb_speed_mbps(info.map(|d| d.speed).unwrap_or(0))
            };
            out.line(format_args!("{}\n", mbps));
        }
        K_USB_VERSION => {
            let d = info.ok_or(ENOENT)?;
            out.line(format_args!("{:x}.{:02x}\n", d.bcd_usb >> 8, d.bcd_usb & 0xff));
        }
        K_USB_BNUM_PORTS => {
            let ports = if root {
                crate::usb::root_ports()
            } else {
                info.map(|d| d.hub_ports).unwrap_or(0)
            };
            out.line(format_args!("{}\n", ports));
        }
        K_USB_BUSNUM => out.line(format_args!("1\n")),
        K_USB_DEVNUM => {
            let n = if root {
                1
            } else {
                info.map(|d| d.slot).unwrap_or(0) as u32
            };
            out.line(format_args!("{}\n", n));
        }
        K_USB_PORT_NUMBER => {
            let n = if root {
                0
            } else {
                info.map(|d| d.port).unwrap_or(0) as u32
            };
            out.line(format_args!("{}\n", n));
        }
        K_USB_UEVENT => {
            // Identity keys only: this kernel does not create /dev/bus/usb
            // nodes, so a DEVNAME here would name a path that does not exist.
            out.line(format_args!("DEVTYPE=usb_device\nBUSNUM=1\nDEVNUM={}\n", if root {
                1
            } else {
                info.map(|d| d.slot).unwrap_or(0) as u32
            }));
            if let Some(d) = info {
                out.line(format_args!(
                    "PRODUCT={:x}/{:x}/{:x}\nTYPE={}/{}/{}\n",
                    d.vid, d.pid, d.bcd_usb, d.class, d.subclass, d.protocol
                ));
            }
        }
        _ => return Err(EINVAL),
    }
    Ok(())
}

fn emit_memory(e: Entry, out: &mut Sink) -> Result<(), i64> {
    match e.kind {
        K_MEMORY_BLOCK_SIZE => out.line(format_args!("{:x}\n", MEMORY_BLOCK_BYTES)),
        K_MEMORY_ONLINE => out.line(format_args!("1\n")),
        K_MEMORY_STATE => out.line(format_args!("online\n")),
        K_MEMORY_PHYS_INDEX => out.line(format_args!("{}\n", e.arg)),
        _ => return Err(EINVAL),
    }
    Ok(())
}

fn emit_node(e: Entry, out: &mut Sink) -> Result<(), i64> {
    match e.kind {
        K_NODE_POSSIBLE | K_NODE_ONLINE => out.line(format_args!("0\n")),
        K_NODE_MEMINFO => {
            let s = crate::pmm::stats();
            out.line(format_args!("Node 0 MemTotal:       {} kB\n", s.total / 1024));
            out.line(format_args!("Node 0 MemFree:        {} kB\n", s.free / 1024));
            out.line(format_args!(
                "Node 0 MemUsed:        {} kB\n",
                s.used / 1024
            ));
        }
        K_NODE_CPULIST => {
            let n = crate::smp::online_count().max(1);
            if n == 1 {
                out.line(format_args!("0\n"));
            } else {
                out.line(format_args!("0-{}\n", n - 1));
            }
        }
        K_NODE_CPUMAP => out.line(format_args!("{:x}\n", cpu_online_mask())),
        // Linux prints the distance from each node to every other node; a
        // single-node system has the conventional local distance 10.
        K_NODE_DISTANCE => out.line(format_args!("10\n")),
        _ => return Err(EINVAL),
    }
    Ok(())
}

fn emit_sound(e: Entry, out: &mut Sink) -> Result<(), i64> {
    if !sound_present() {
        return Err(ENOENT);
    }
    match e.kind {
        K_SOUND_CARD_NUMBER => out.line(format_args!("0\n")),
        // No hotplug event exists for a built-in codec; the file is present
        // and empty rather than carrying an invented uevent.
        K_SOUND_CARD_UEVENT => {}
        _ => return Err(EINVAL),
    }
    Ok(())
}

fn emit_module(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let slot = (e.arg & 0xff) as usize;
    let m = crate::module::snapshot(slot).ok_or(ENOENT)?;
    match e.kind {
        K_MODULE_REF => out.line(format_args!("{}\n", m.refs)),
        K_MODULE_SIZE => out.line(format_args!("{}\n", m.total)),
        K_MODULE_INITSTATE => {
            let s = match m.state {
                crate::module::STATE_LOADING => "coming\n",
                crate::module::STATE_LIVE => "live\n",
                crate::module::STATE_UNLOADING => "going\n",
                _ => return Err(ENOENT),
            };
            out.put(s.as_bytes());
        }
        K_MODULE_PARAM => {
            let key = (e.arg >> 8) as usize;
            let mut val = [0u8; 128];
            let n = crate::module::param_value(slot, key, &mut val).ok_or(ENOENT)?;
            out.put(&val[..n]);
            out.put(b"\n");
        }
        _ => return Err(EINVAL),
    }
    Ok(())
}

fn generate(e: Entry, out: &mut Sink) -> Result<(), i64> {
    match e.kind {
        K_OSRELEASE => out.line(format_args!("{}\n", crate::KERNEL_RELEASE)),
        K_MODULE_REF | K_MODULE_SIZE | K_MODULE_INITSTATE | K_MODULE_PARAM => {
            emit_module(e, out)?
        }
        K_CPU_POSSIBLE | K_CPU_PRESENT | K_CPU_ONLINE | K_CPU_OFFLINE
        | K_CPU_KERNEL_MAX | K_CPU_ISOLATED | K_CPU_NOHZ | K_CPU_ONLINE_FILE
        | K_CPU_CORE_ID | K_CPU_PACKAGE_ID | K_CPU_CORE_SIBLINGS
        | K_CPU_THREAD_SIBLINGS | K_CPU_UEVENT | K_CPU_CORE_CPUS
        | K_CPU_CORE_CPUS_LIST | K_CPU_THREAD_SIBLINGS_LIST
        | K_CPU_CORE_SIBLINGS_LIST => emit_cpu(e, out)?,
        K_CACHE_SIZE | K_CACHE_LEVEL | K_CACHE_TYPE | K_CACHE_SHARED_LIST
        | K_CACHE_SHARED_MAP | K_CACHE_LINE | K_CACHE_WAYS | K_CACHE_SETS
        | K_CACHE_PARTITION => emit_cache(e, out)?,
        K_PCI_VENDOR | K_PCI_DEVICE | K_PCI_CLASS | K_PCI_REVISION
        | K_PCI_SUBSYS_VENDOR | K_PCI_SUBSYS_DEVICE | K_PCI_IRQ
        | K_PCI_UEVENT => emit_pci(e, out)?,
        K_POWER_STATE | K_POWER_DISK => emit_simple(e, out)?,
        K_THERMAL_TEMP | K_THERMAL_TYPE | K_BATTERY_CAPACITY
        | K_BATTERY_STATUS | K_BATTERY_UEVENT => emit_thermal_battery(e, out)?,
        K_PLATFORM_IOMMU_STATE | K_PLATFORM_IOMMU_UNITS
        | K_PLATFORM_IOMMU_DOMAINS | K_PLATFORM_PCIE_ECAM
        | K_PLATFORM_PCIE_DEVICES | K_PLATFORM_ACPI_SLEEP
        | K_PLATFORM_ACPI_OBJECTS | K_PLATFORM_DISPLAY
        | K_PLATFORM_DISPLAY_EDID => emit_platform(e, out)?,
        K_NET_ADDRESS | K_NET_OPERSTATE | K_NET_IFINDEX | K_NET_TYPE | K_NET_MTU
        | K_NET_UEVENT | K_NET_CARRIER | K_NET_ADDR_LEN | K_NET_BROADCAST
        | K_NET_FLAGS | K_NET_CARRIER_CHANGES
        // Per-interface statistics counters (`<iface>/statistics/*`).
        | K_NET_STAT_RX_BYTES | K_NET_STAT_RX_PACKETS | K_NET_STAT_RX_ERRORS
        | K_NET_STAT_RX_DROPPED | K_NET_STAT_TX_BYTES | K_NET_STAT_TX_PACKETS
        | K_NET_STAT_TX_ERRORS | K_NET_STAT_TX_DROPPED | K_NET_STAT_MULTICAST => {
            emit_net(e, out)?
        }
        K_BLOCK_SIZE | K_BLOCK_DEV | K_BLOCK_RO | K_BLOCK_UEVENT
        | K_BLOCK_STAT | K_BLOCK_INFLIGHT | K_BLOCK_REMOVABLE
        | K_BLOCK_QUEUE_LOGICAL | K_BLOCK_QUEUE_HW_SECTOR
        | K_BLOCK_QUEUE_PHYSICAL | K_BLOCK_QUEUE_MIN_IO
        | K_BLOCK_QUEUE_OPTIMAL_IO | K_BLOCK_QUEUE_MAX_SEG_KB
        | K_BLOCK_QUEUE_MAX_SECTORS_KB | K_BLOCK_QUEUE_MQ
        | K_BLOCK_QUEUE_NOMERGE | K_BLOCK_QUEUE_ADD_RANDOM
        | K_BLOCK_QUEUE_IO_POLL | K_BLOCK_QUEUE_DAX
        | K_BLOCK_QUEUE_WBT_STABLE | K_BLOCK_QUEUE_WBT_LAT => emit_block(e, out)?,
        K_FS_FFS2_ATTR => {
            let info = crate::mount::ffs2_info();
            if info.mounts == 0 {
                return Err(ENOENT);
            }
            match e.arg {
                FFS2_ATTR_BLOCK_SIZE => out.line(format_args!("{}\n", info.block_size)),
                FFS2_ATTR_FREE_BLOCKS => out.line(format_args!("{}\n", info.free_blocks)),
                FFS2_ATTR_TOTAL_BLOCKS => out.line(format_args!("{}\n", info.total_blocks)),
                FFS2_ATTR_LABEL => {
                    out.put(&info.label[..info.label_len]);
                    out.put(b"\n");
                }
                _ => return Err(EINVAL),
            }
        }
        K_DRM_DEV | K_DRM_UEVENT | K_DRM_CONNECTOR_STATUS
        | K_DRM_CONNECTOR_MODES | K_DRM_CONNECTOR_ENABLED
        | K_DRM_RENDER_DEV | K_DRM_RENDER_UEVENT => emit_drm(e, out)?,
        K_INPUT_NAME | K_INPUT_ID_BUSTYPE | K_INPUT_ID_VENDOR
        | K_INPUT_ID_PRODUCT | K_INPUT_ID_VERSION | K_INPUT_CAP_EV
        | K_INPUT_CAP_KEY | K_INPUT_CAP_REL | K_INPUT_CAP_ABS
        | K_INPUT_PHYS | K_INPUT_UNIQ | K_INPUT_PROPERTIES => emit_input(e, out)?,
        K_CHAR_DEV | K_CHAR_UEVENT => emit_char(e, out)?,
        K_USB_ID_VENDOR | K_USB_ID_PRODUCT | K_USB_BDEVICE_CLASS
        | K_USB_BDEVICE_SUBCLASS | K_USB_BDEVICE_PROTOCOL | K_USB_SPEED
        | K_USB_VERSION | K_USB_BNUM_PORTS | K_USB_BUSNUM | K_USB_DEVNUM
        | K_USB_PORT_NUMBER | K_USB_UEVENT => emit_usb(e, out)?,
        K_MEMORY_BLOCK_SIZE | K_MEMORY_ONLINE | K_MEMORY_STATE
        | K_MEMORY_PHYS_INDEX => emit_memory(e, out)?,
        K_NODE_POSSIBLE | K_NODE_ONLINE | K_NODE_MEMINFO | K_NODE_CPULIST
        | K_NODE_CPUMAP | K_NODE_DISTANCE => emit_node(e, out)?,
        K_SOUND_CARD_NUMBER | K_SOUND_CARD_UEVENT => emit_sound(e, out)?,
        K_KERNEL_VERSION => out.line(format_args!("#1 SMP PREEMPT FerrumOS\n")),
        K_KERNEL_HOSTNAME => {
            let mut name = [0u8; 65];
            let n = crate::linux::initial_hostname(&mut name);
            out.put(&name[..n]);
            out.put(b"\n");
        }
        // Transparent huge pages are not implemented; Linux prints the
        // selected option in brackets, so `[never]` is the real state.
        K_THP_ENABLED | K_THP_DEFRAG | K_THP_SHMEM_ENABLED => {
            out.line(format_args!("always madvise [never]\n"))
        }
        // No THP pool exists, so `nr_hugepages` is the real zero and the
        // optional zero-page sharing knob is off.  `size_kb` names the
        // 2 MiB granule the directory advertises (2048 KiB).
        K_THP_USE_ZERO_PAGE => out.line(format_args!("0\n")),
        K_THP_HUGEPAGES_COUNT => out.line(format_args!("0\n")),
        K_THP_HUGEPAGES_SIZE => out.line(format_args!("2048\n")),
        // cgroup v2 root.  No controller is implemented, so the controllers
        // list is empty instead of advertising a feature that cannot bind.
        K_CGROUP2_CONTROLLERS => {}
        K_CGROUP2_PROCS => {
            // The root cgroup contains every process in the system, and this
            // kernel has no cgroup migration, so the file lists the live
            // thread-group leaders.  Each is a real scheduler slot id, the
            // same number `/proc/<pid>` uses.
            unsafe {
                for i in 0..crate::sched::MAX_TASKS as u32 {
                    if let Some(t) = crate::sched::task_mut(i) {
                        if (*t).used != 0 && (*t).tgid == i {
                            out.line(format_args!("{}\n", i));
                        }
                    }
                }
            }
        }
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
        K_MODULE => {
            for slot in 0..crate::module::MAX_MODULES {
                if let Some(m) = crate::module::snapshot(slot) {
                    emit!(
                        &m.name[..m.name_len],
                        ino_of(K_MODULE_DIR, slot as u16),
                        4u8
                    );
                }
            }
        }
        K_MODULE_DIR => {
            let slot = e.arg as usize;
            let Some(m) = crate::module::snapshot(slot) else {
                return Ok((used, idx));
            };
            emit!(b"refcnt", ino_of(K_MODULE_REF, e.arg), 8u8);
            emit!(b"size", ino_of(K_MODULE_SIZE, e.arg), 8u8);
            emit!(b"initstate", ino_of(K_MODULE_INITSTATE, e.arg), 8u8);
            if m.param_count != 0 {
                emit!(b"parameters", ino_of(K_MODULE_PARAM_DIR, e.arg), 4u8);
            }
        }
        K_MODULE_PARAM_DIR => {
            let slot = e.arg as usize;
            for i in 0..crate::module::param_count(slot) {
                let mut key = [0u8; 32];
                let Some(n) = crate::module::param_key(slot, i, &mut key) else {
                    continue;
                };
                emit!(
                    &key[..n],
                    ino_of(K_MODULE_PARAM, (slot as u16) | ((i as u16) << 8)),
                    8u8
                );
            }
        }
        K_CLASS => {
            emit!(b"block", ino_of(K_CLASS_BLOCK, 0), 4u8);
            if crate::drm::present() {
                emit!(b"drm", ino_of(K_CLASS_DRM, 0), 4u8);
            }
            emit!(b"hwmon", ino_of(K_CLASS_EMPTY, CLASS_EMPTY_HWMON), 4u8);
            emit!(b"input", ino_of(K_CLASS_INPUT, 0), 4u8);
            emit!(b"leds", ino_of(K_CLASS_EMPTY, CLASS_EMPTY_LEDS), 4u8);
            emit!(b"misc", ino_of(K_CLASS_MISC, 0), 4u8);
            emit!(b"net", ino_of(K_CLASS_NET, 0), 4u8);
            emit!(
                b"power_supply",
                ino_of(K_CLASS_EMPTY, CLASS_EMPTY_POWER_SUPPLY),
                4u8
            );
            if sound_present() {
                emit!(b"sound", ino_of(K_CLASS_SOUND, 0), 4u8);
            }
            emit!(b"thermal", ino_of(K_CLASS_EMPTY, CLASS_EMPTY_THERMAL), 4u8);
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
                emit!(b"renderD128", ino_of(K_DRM_RENDER_LINK, 0), 10u8);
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
            emit!(b"hostname", ino_of(K_KERNEL_HOSTNAME, 0), 8u8);
            emit!(b"mm", ino_of(K_KERNEL_MM_DIR, 0), 4u8);
            emit!(b"platform", ino_of(K_PLATFORM_DIR, 0), 4u8);
            emit!(b"osrelease", ino_of(K_OSRELEASE, 0), 8u8);
            emit!(b"version", ino_of(K_KERNEL_VERSION, 0), 8u8);
        }
        K_KERNEL_MM_DIR => {
            emit!(
                b"transparent_hugepage",
                ino_of(K_KERNEL_MM_THP_DIR, 0),
                4u8
            );
        }
        K_KERNEL_MM_THP_DIR => {
            emit!(b"defrag", ino_of(K_THP_DEFRAG, 0), 8u8);
            emit!(b"enabled", ino_of(K_THP_ENABLED, 0), 8u8);
            emit!(
                b"hugepages-2048kB",
                ino_of(K_THP_HUGEPAGES_DIR, 0),
                4u8
            );
            emit!(
                b"shmem_enabled",
                ino_of(K_THP_SHMEM_ENABLED, 0),
                8u8
            );
            emit!(
                b"use_zero_page",
                ino_of(K_THP_USE_ZERO_PAGE, 0),
                8u8
            );
        }
        K_THP_HUGEPAGES_DIR => {
            emit!(
                b"nr_hugepages",
                ino_of(K_THP_HUGEPAGES_COUNT, 0),
                8u8
            );
            emit!(b"size_kb", ino_of(K_THP_HUGEPAGES_SIZE, 0), 8u8);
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
            emit!(b"memory", ino_of(K_DEVICES_SYSTEM_MEMORY, 0), 4u8);
            emit!(b"node", ino_of(K_DEVICES_SYSTEM_NODE, 0), 4u8);
        }
        K_DEVICES_SYSTEM_MEMORY => {
            emit!(
                b"block_size_bytes",
                ino_of(K_MEMORY_BLOCK_SIZE, 0),
                8u8
            );
            for i in 0..memory_block_count() {
                if !memory_block_present(i) {
                    continue;
                }
                let mut nb = [0u8; 16];
                let n = format_into(&mut nb, format_args!("memory{}", i));
                emit!(&nb[..n], ino_of(K_MEMORY_DIR, i as u16), 4u8);
            }
        }
        K_MEMORY_DIR => {
            if !memory_block_present(e.arg as u32) {
                return Err(ENOENT);
            }
            emit!(b"online", ino_of(K_MEMORY_ONLINE, e.arg), 8u8);
            emit!(b"phys_index", ino_of(K_MEMORY_PHYS_INDEX, e.arg), 8u8);
            emit!(b"state", ino_of(K_MEMORY_STATE, e.arg), 8u8);
        }
        K_DEVICES_SYSTEM_NODE => {
            emit!(b"node0", ino_of(K_NODE_DIR, 0), 4u8);
            emit!(b"online", ino_of(K_NODE_ONLINE, 0), 8u8);
            emit!(b"possible", ino_of(K_NODE_POSSIBLE, 0), 8u8);
        }
        K_NODE_DIR => {
            emit!(b"cpulist", ino_of(K_NODE_CPULIST, 0), 8u8);
            emit!(b"cpumap", ino_of(K_NODE_CPUMAP, 0), 8u8);
            emit!(b"distance", ino_of(K_NODE_DISTANCE, 0), 8u8);
            emit!(b"meminfo", ino_of(K_NODE_MEMINFO, 0), 8u8);
        }
        K_CLASS_SOUND => {
            if sound_present() {
                emit!(b"card0", ino_of(K_SOUND_CARD_DIR, 0), 4u8);
                for name in ["controlC0", "pcmC0D0p", "timer"] {
                    if let Some(id) = sound_dev_by_name(name) {
                        emit!(name.as_bytes(), ino_of(K_DEV_CHAR_LINK, id as u16), 10u8);
                    }
                }
            }
        }
        K_SOUND_CARD_DIR => {
            if !sound_present() {
                return Err(ENOENT);
            }
            emit!(b"number", ino_of(K_SOUND_CARD_NUMBER, 0), 8u8);
            emit!(b"uevent", ino_of(K_SOUND_CARD_UEVENT, 0), 8u8);
        }
        K_DEVICES_VIRTUAL => {
            emit!(b"block", ino_of(K_DEVICES_VIRTUAL_BLOCK, 0), 4u8);
            emit!(b"char", ino_of(K_DEVICES_VIRTUAL_CHAR, 0), 4u8);
            if crate::drm::present() {
                emit!(b"drm", ino_of(K_DEVICES_VIRTUAL_DRM, 0), 4u8);
            }
            emit!(b"net", ino_of(K_DEVICES_VIRTUAL_NET, 0), 4u8);
            if crate::usb::present() {
                emit!(b"usb", ino_of(K_DEVICES_VIRTUAL_USB, 0), 4u8);
            }
        }
        K_DEVICES_VIRTUAL_USB => {
            if crate::usb::present() {
                let mut nb = [0u8; 16];
                if let Some(n) = usb_name(USB_ROOT, &mut nb) {
                    emit!(&nb[..n], ino_of(K_USB_DEV_DIR, USB_ROOT), 4u8);
                }
                for i in 0..crate::usb::device_slots() {
                    if let Some(n) = usb_name(i as u16, &mut nb) {
                        emit!(&nb[..n], ino_of(K_USB_DEV_DIR, i as u16), 4u8);
                    }
                }
            }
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
                emit!(b"renderD128", ino_of(K_DRM_RENDER_DIR, 0), 4u8);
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
            emit!(b"addr_len", ino_of(K_NET_ADDR_LEN, e.arg), 8u8);
            emit!(b"broadcast", ino_of(K_NET_BROADCAST, e.arg), 8u8);
            emit!(b"carrier", ino_of(K_NET_CARRIER, e.arg), 8u8);
            emit!(b"carrier_changes", ino_of(K_NET_CARRIER_CHANGES, e.arg), 8u8);
            emit!(b"flags", ino_of(K_NET_FLAGS, e.arg), 8u8);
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
            emit!(b"inflight", ino_of(K_BLOCK_INFLIGHT, e.arg), 8u8);
            emit!(b"queue", ino_of(K_BLOCK_QUEUE_DIR, e.arg), 4u8);
            emit!(b"removable", ino_of(K_BLOCK_REMOVABLE, e.arg), 8u8);
            emit!(b"ro", ino_of(K_BLOCK_RO, e.arg), 8u8);
            emit!(b"size", ino_of(K_BLOCK_SIZE, e.arg), 8u8);
            emit!(b"stat", ino_of(K_BLOCK_STAT, e.arg), 8u8);
            emit!(b"uevent", ino_of(K_BLOCK_UEVENT, e.arg), 8u8);
        }
        K_BLOCK_QUEUE_DIR => {
            if crate::block::device(e.arg as usize).is_none() {
                return Err(ENOENT);
            }
            emit!(
                b"hw_sector_size",
                ino_of(K_BLOCK_QUEUE_HW_SECTOR, e.arg),
                8u8
            );
            emit!(
                b"logical_block_size",
                ino_of(K_BLOCK_QUEUE_LOGICAL, e.arg),
                8u8
            );
            emit!(
                b"physical_block_size",
                ino_of(K_BLOCK_QUEUE_PHYSICAL, e.arg),
                8u8
            );
            emit!(b"min_io_size", ino_of(K_BLOCK_QUEUE_MIN_IO, e.arg), 8u8);
            emit!(
                b"optimal_io_size",
                ino_of(K_BLOCK_QUEUE_OPTIMAL_IO, e.arg),
                8u8
            );
            emit!(
                b"max_segments",
                ino_of(K_BLOCK_QUEUE_MAX_SEG_KB, e.arg),
                8u8
            );
            emit!(
                b"max_sectors_kb",
                ino_of(K_BLOCK_QUEUE_MAX_SECTORS_KB, e.arg),
                8u8
            );
            emit!(b"mq", ino_of(K_BLOCK_QUEUE_MQ, e.arg), 8u8);
            emit!(b"nomerges", ino_of(K_BLOCK_QUEUE_NOMERGE, e.arg), 8u8);
            emit!(
                b"add_random",
                ino_of(K_BLOCK_QUEUE_ADD_RANDOM, e.arg),
                8u8
            );
            emit!(b"io_poll", ino_of(K_BLOCK_QUEUE_IO_POLL, e.arg), 8u8);
            emit!(b"dax", ino_of(K_BLOCK_QUEUE_DAX, e.arg), 8u8);
            emit!(
                b"wbt_stable",
                ino_of(K_BLOCK_QUEUE_WBT_STABLE, e.arg),
                8u8
            );
            emit!(
                b"wbt_lat_usec",
                ino_of(K_BLOCK_QUEUE_WBT_LAT, e.arg),
                8u8
            );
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
            emit!(b"device", ino_of(K_DRM_DEVICE_LINK, 0), 10u8);
            emit!(b"uevent", ino_of(K_DRM_UEVENT, 0), 8u8);
        }
        K_DRM_RENDER_DIR => {
            if !crate::drm::present() {
                return Err(ENOENT);
            }
            emit!(b"dev", ino_of(K_DRM_RENDER_DEV, 0), 8u8);
            emit!(b"device", ino_of(K_DRM_DEVICE_LINK, 0), 10u8);
            emit!(b"uevent", ino_of(K_DRM_RENDER_UEVENT, 0), 8u8);
        }
        K_PCI_DRM_DIR => {
            if !crate::drm::present() {
                return Err(ENOENT);
            }
            emit!(b"card0", ino_of(K_DRM_CARD_DIR, 0), 4u8);
            emit!(b"renderD128", ino_of(K_DRM_RENDER_DIR, 0), 4u8);
        }
        K_DRM_CONNECTOR_DIR => {
            emit!(
                b"enabled",
                ino_of(K_DRM_CONNECTOR_ENABLED, 0),
                8u8
            );
            emit!(
                b"modes",
                ino_of(K_DRM_CONNECTOR_MODES, 0),
                8u8
            );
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
            for idx in 0..crate::evdev::MAX_DEVICES {
                if !crate::evdev::present(idx as u8) {
                    continue;
                }
                let mut b = [0u8; 16];
                let n = format_into(&mut b, format_args!("event{}", idx));
                emit!(&b[..n], ino_of(K_INPUT_DEV_LINK, idx as u16), 10u8);
                let n = format_into(&mut b, format_args!("input{}", idx));
                emit!(&b[..n], ino_of(K_INPUT_DEV_DIR, idx as u16), 4u8);
            }
        }
        K_DEVICES_VIRTUAL_INPUT => {
            for idx in 0..crate::evdev::MAX_DEVICES {
                if !crate::evdev::present(idx as u8) {
                    continue;
                }
                let mut b = [0u8; 16];
                let n = format_into(&mut b, format_args!("input{}", idx));
                emit!(&b[..n], ino_of(K_INPUT_DEV_DIR, idx as u16), 4u8);
            }
        }
        K_INPUT_DEV_DIR => {
            if !crate::evdev::present(e.arg as u8) {
                return Err(ENOENT);
            }
            emit!(b"capabilities", ino_of(K_INPUT_CAPS_DIR, e.arg), 4u8);
            emit!(b"id", ino_of(K_INPUT_ID_DIR, e.arg), 4u8);
            emit!(b"name", ino_of(K_INPUT_NAME, e.arg), 8u8);
            emit!(b"phys", ino_of(K_INPUT_PHYS, e.arg), 8u8);
            emit!(b"properties", ino_of(K_INPUT_PROPERTIES, e.arg), 8u8);
            emit!(b"uniq", ino_of(K_INPUT_UNIQ, e.arg), 8u8);
        }
        K_INPUT_CAPS_DIR => {
            if !crate::evdev::present(e.arg as u8) {
                return Err(ENOENT);
            }
            emit!(b"abs", ino_of(K_INPUT_CAP_ABS, e.arg), 8u8);
            emit!(b"ev", ino_of(K_INPUT_CAP_EV, e.arg), 8u8);
            emit!(b"key", ino_of(K_INPUT_CAP_KEY, e.arg), 8u8);
            emit!(b"rel", ino_of(K_INPUT_CAP_REL, e.arg), 8u8);
        }
        K_INPUT_ID_DIR => {
            if !crate::evdev::present(e.arg as u8) {
                return Err(ENOENT);
            }
            emit!(b"bustype", ino_of(K_INPUT_ID_BUSTYPE, e.arg), 8u8);
            emit!(b"product", ino_of(K_INPUT_ID_PRODUCT, e.arg), 8u8);
            emit!(b"vendor", ino_of(K_INPUT_ID_VENDOR, e.arg), 8u8);
            emit!(b"version", ino_of(K_INPUT_ID_VERSION, e.arg), 8u8);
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
            if cache_count() != 0 {
                emit!(b"cache", ino_of(K_CPU_CACHE_DIR, e.arg), 4u8);
            }
            emit!(b"online", ino_of(K_CPU_ONLINE_FILE, e.arg), 8u8);
            emit!(b"topology", ino_of(K_CPU_TOPOLOGY, e.arg), 4u8);
            emit!(b"uevent", ino_of(K_CPU_UEVENT, e.arg), 8u8);
        }
        K_CPU_TOPOLOGY => {
            emit!(b"core_cpus", ino_of(K_CPU_CORE_CPUS, e.arg), 8u8);
            emit!(
                b"core_cpus_list",
                ino_of(K_CPU_CORE_CPUS_LIST, e.arg),
                8u8
            );
            emit!(b"core_id", ino_of(K_CPU_CORE_ID, e.arg), 8u8);
            emit!(b"core_siblings", ino_of(K_CPU_CORE_SIBLINGS, e.arg), 8u8);
            emit!(
                b"core_siblings_list",
                ino_of(K_CPU_CORE_SIBLINGS_LIST, e.arg),
                8u8
            );
            emit!(b"physical_package_id", ino_of(K_CPU_PACKAGE_ID, e.arg), 8u8);
            emit!(b"thread_siblings", ino_of(K_CPU_THREAD_SIBLINGS, e.arg), 8u8);
            emit!(
                b"thread_siblings_list",
                ino_of(K_CPU_THREAD_SIBLINGS_LIST, e.arg),
                8u8
            );
        }
        K_CPU_CACHE_DIR => {
            if !crate::smp::is_online(e.arg as usize) {
                return Err(ENOENT);
            }
            for idx in 0..cache_count() {
                let mut nb = [0u8; 12];
                let n = format_into(&mut nb, format_args!("index{}", idx));
                let arg = cache_entry(e.arg as usize, idx);
                emit!(&nb[..n], ino_of(K_CPU_CACHE_INDEX_DIR, arg), 4u8);
            }
        }
        K_CPU_CACHE_INDEX_DIR => {
            let cpu = cache_cpu(e.arg);
            let idx = cache_index(e.arg);
            if cpu >= crate::smp::MAX_CPUS
                || !crate::smp::is_online(cpu)
                || cpuid_cache(idx).is_none()
            {
                return Err(ENOENT);
            }
            for (name, kind) in [
                (&b"coherency_line_size"[..], K_CACHE_LINE),
                (&b"level"[..], K_CACHE_LEVEL),
                (&b"number_of_sets"[..], K_CACHE_SETS),
                (&b"physical_line_partition"[..], K_CACHE_PARTITION),
                (&b"shared_cpu_list"[..], K_CACHE_SHARED_LIST),
                (&b"shared_cpu_map"[..], K_CACHE_SHARED_MAP),
                (&b"size"[..], K_CACHE_SIZE),
                (&b"type"[..], K_CACHE_TYPE),
                (&b"ways_of_associativity"[..], K_CACHE_WAYS),
            ] {
                emit!(name, ino_of(kind, e.arg), 8u8);
            }
        }
        K_BUS => {
            emit!(b"pci", ino_of(K_BUS_PCI, 0), 4u8);
            if crate::usb::present() {
                emit!(b"usb", ino_of(K_BUS_USB, 0), 4u8);
            }
        }
        K_BUS_USB => {
            emit!(b"devices", ino_of(K_USB_DEVICES, 0), 4u8);
        }
        K_USB_DEVICES => {
            if crate::usb::present() {
                let mut nb = [0u8; 16];
                if let Some(n) = usb_name(USB_ROOT, &mut nb) {
                    emit!(&nb[..n], ino_of(K_USB_DEV_LINK, USB_ROOT), 10u8);
                }
                for i in 0..crate::usb::device_slots() {
                    if let Some(n) = usb_name(i as u16, &mut nb) {
                        emit!(&nb[..n], ino_of(K_USB_DEV_LINK, i as u16), 10u8);
                    }
                }
            }
        }
        K_USB_DEV_LINK | K_USB_DEV_DIR => {
            let root = e.arg == USB_ROOT;
            if root {
                // Root hub: identity is the controller's, so only the port
                // count and bus address are exposed.
                emit!(b"bNumPorts", ino_of(K_USB_BNUM_PORTS, e.arg), 8u8);
                emit!(b"busnum", ino_of(K_USB_BUSNUM, e.arg), 8u8);
                emit!(b"devnum", ino_of(K_USB_DEVNUM, e.arg), 8u8);
                emit!(b"uevent", ino_of(K_USB_UEVENT, e.arg), 8u8);
                return Ok((used, idx));
            }
            let Some(info) = crate::usb::device_info(e.arg as usize) else {
                return Err(ENOENT);
            };
            if info.is_hub {
                emit!(b"bNumPorts", ino_of(K_USB_BNUM_PORTS, e.arg), 8u8);
            }
            emit!(b"bDeviceClass", ino_of(K_USB_BDEVICE_CLASS, e.arg), 8u8);
            emit!(b"bDeviceProtocol", ino_of(K_USB_BDEVICE_PROTOCOL, e.arg), 8u8);
            emit!(b"bDeviceSubClass", ino_of(K_USB_BDEVICE_SUBCLASS, e.arg), 8u8);
            emit!(b"busnum", ino_of(K_USB_BUSNUM, e.arg), 8u8);
            emit!(b"devnum", ino_of(K_USB_DEVNUM, e.arg), 8u8);
            emit!(b"idProduct", ino_of(K_USB_ID_PRODUCT, e.arg), 8u8);
            emit!(b"idVendor", ino_of(K_USB_ID_VENDOR, e.arg), 8u8);
            emit!(b"port_number", ino_of(K_USB_PORT_NUMBER, e.arg), 8u8);
            emit!(b"speed", ino_of(K_USB_SPEED, e.arg), 8u8);
            emit!(b"uevent", ino_of(K_USB_UEVENT, e.arg), 8u8);
            emit!(b"version", ino_of(K_USB_VERSION, e.arg), 8u8);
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
            let Some(d) = pci_at(e.arg as usize) else {
                return Err(ENOENT);
            };
            emit!(b"class", ino_of(K_PCI_CLASS, e.arg), 8u8);
            emit!(b"device", ino_of(K_PCI_DEVICE, e.arg), 8u8);
            let owned_drm = crate::drm::pci_address()
                .map(|(b, dv, f)| (b, dv, f) == (d.bus, d.dev, d.func))
                .unwrap_or(false);
            if owned_drm {
                // Card0's `device` resolves here; Linux exposes the DRM
                // minors that this PCI function owns.
                emit!(b"drm", ino_of(K_PCI_DRM_DIR, 0), 4u8);
            }
            emit!(b"irq", ino_of(K_PCI_IRQ, e.arg), 8u8);
            emit!(b"revision", ino_of(K_PCI_REVISION, e.arg), 8u8);
            emit!(b"subsystem", ino_of(K_DRM_SUBSYSTEM_LINK, 0), 10u8);
            emit!(b"subsystem_device", ino_of(K_PCI_SUBSYS_DEVICE, e.arg), 8u8);
            emit!(b"subsystem_vendor", ino_of(K_PCI_SUBSYS_VENDOR, e.arg), 8u8);
            emit!(b"uevent", ino_of(K_PCI_UEVENT, e.arg), 8u8);
            emit!(b"vendor", ino_of(K_PCI_VENDOR, e.arg), 8u8);
        }
        K_PCI_ROOT_DIR => {
            let mut devs = [crate::pci::PciDevice::empty(); PCI_MAX];
            let n = pci_snapshot(&mut devs);
            for (i, d) in devs[..n].iter().enumerate() {
                let mut b = [0u8; 16];
                let l = pci_addr_into(d, &mut b);
                emit!(&b[..l], ino_of(K_PCI_DEV_DIR, i as u16), 4u8);
            }
        }
        K_FS => {
            for name in ["cgroup", "devtmpfs", "ext4", "fat32", "ferrumfs2", "ffs2", "tmpfs"] {
                emit!(name.as_bytes(), ino_of(K_FS_NAME, 0), 4u8);
            }
        }
        K_CGROUP2_ROOT => {
            emit!(
                b"cgroup.controllers",
                ino_of(K_CGROUP2_CONTROLLERS, 0),
                8u8
            );
            emit!(b"cgroup.procs", ino_of(K_CGROUP2_PROCS, 0), 8u8);
        }
        K_FS_FFS2_DIR => {
            let info = crate::mount::ffs2_info();
            if info.mounts == 0 {
                return Err(ENOENT);
            }
            emit!(
                b"block_size",
                ino_of(K_FS_FFS2_ATTR, FFS2_ATTR_BLOCK_SIZE),
                8u8
            );
            emit!(
                b"free_blocks",
                ino_of(K_FS_FFS2_ATTR, FFS2_ATTR_FREE_BLOCKS),
                8u8
            );
            emit!(b"label", ino_of(K_FS_FFS2_ATTR, FFS2_ATTR_LABEL), 8u8);
            emit!(
                b"total_blocks",
                ino_of(K_FS_FFS2_ATTR, FFS2_ATTR_TOTAL_BLOCKS),
                8u8
            );
        }
        K_POWER => {
            emit!(b"disk", ino_of(K_POWER_DISK, 0), 8u8);
            emit!(b"state", ino_of(K_POWER_STATE, 0), 8u8);
        }
        K_PLATFORM_DIR => {
            emit!(b"acpi", ino_of(K_PLATFORM_ACPI_SLEEP, 0), 4u8);
            emit!(b"display", ino_of(K_PLATFORM_DISPLAY, 0), 4u8);
            emit!(b"iommu", ino_of(K_PLATFORM_IOMMU, 0), 4u8);
            emit!(b"pcie", ino_of(K_PLATFORM_PCIE_ECAM, 0), 4u8);
        }
        K_THERMAL_DIR => {
            if e.arg == 0 {
                for i in 0..crate::acpi_platform::thermal_count() {
                    let mut b = [0u8; 16];
                    let n = format_into(&mut b, format_args!("thermal_zone{}", i));
                    emit!(&b[..n], ino_of(K_THERMAL_DIR, i as u16), 4u8);
                }
            } else {
                emit!(b"temp", ino_of(K_THERMAL_TEMP, e.arg), 8u8);
                emit!(b"type", ino_of(K_THERMAL_TYPE, e.arg), 8u8);
            }
        }
        K_BATTERY_DIR => {
            if e.arg == 0 {
                for i in 0..crate::acpi_platform::battery_count() {
                    let mut b = [0u8; 16];
                    let n = format_into(&mut b, format_args!("BAT{}", i));
                    emit!(&b[..n], ino_of(K_BATTERY_DIR, i as u16), 4u8);
                }
            } else {
                emit!(b"capacity", ino_of(K_BATTERY_CAPACITY, e.arg), 8u8);
                emit!(b"status", ino_of(K_BATTERY_STATUS, e.arg), 8u8);
                emit!(b"uevent", ino_of(K_BATTERY_UEVENT, e.arg), 8u8);
            }
        }
        K_PLATFORM_IOMMU => {
            emit!(b"state", ino_of(K_PLATFORM_IOMMU_STATE, 0), 8u8);
            emit!(b"units", ino_of(K_PLATFORM_IOMMU_UNITS, 0), 8u8);
            emit!(b"domains", ino_of(K_PLATFORM_IOMMU_DOMAINS, 0), 8u8);
        }
        _ => {}
    }
    Ok((used, idx))
}

/// `/sys/class/thermal` and `/sys/class/power_supply` values from the ACPI
/// objects the kernel actually parsed.  `temp` is millidegrees Celsius, the
/// Linux ABI unit; `capacity` is a 0..=100 integer, `status` one of the
/// kernel's known states.
fn emit_thermal_battery(e: Entry, out: &mut Sink) -> Result<(), i64> {
    match e.kind {
        K_THERMAL_TEMP => {
            let Some(t) = crate::acpi_platform::thermal_at(e.arg as usize) else {
                return Err(ENOENT);
            };
            if t.kind != crate::acpi_platform::ThermalKind::Fixed {
                // A method-only _TMP cannot be sampled without an EC; report
                // no data rather than a fabricated temperature.
                return Err(EINVAL);
            }
            out.line(format_args!("{}\n", t.celsius() * 1000));
            Ok(())
        }
        K_THERMAL_TYPE => {
            let Some(t) = crate::acpi_platform::thermal_at(e.arg as usize) else {
                return Err(ENOENT);
            };
            let _ = t;
            out.line(format_args!("acpi\n"));
            Ok(())
        }
        K_BATTERY_CAPACITY => {
            let Some(b) = crate::acpi_platform::battery_at(e.arg as usize) else {
                return Err(ENOENT);
            };
            out.line(format_args!("{}\n", b.capacity_percent()));
            Ok(())
        }
        K_BATTERY_STATUS => {
            let Some(b) = crate::acpi_platform::battery_at(e.arg as usize) else {
                return Err(ENOENT);
            };
            let s = if !b.present {
                "Not present"
            } else if b.charging {
                "Charging"
            } else if b.discharging {
                "Discharging"
            } else if b.critical {
                "Critical"
            } else {
                "Full"
            };
            out.line(format_args!("{}\n", s));
            Ok(())
        }
        K_BATTERY_UEVENT => {
            let Some(b) = crate::acpi_platform::battery_at(e.arg as usize) else {
                return Err(ENOENT);
            };
            out.line(format_args!(
                "POWER_SUPPLY_NAME=BAT{}\nPOWER_SUPPLY_STATUS={}\nPOWER_SUPPLY_CAPACITY={}\nPOWER_SUPPLY_VOLTAGE_MIN_DESIGN={}\n",
                e.arg,
                if b.present { "Full" } else { "Not present" },
                b.capacity_percent(),
                b.design_voltage_mv * 1000
            ));
            Ok(())
        }
        _ => Err(EINVAL),
    }
}

/// Live platform attribute values.  Each one reads the same state the boot
/// report prints, so a Linux task sees exactly what the kernel reported.
fn emit_platform(e: Entry, out: &mut Sink) -> Result<(), i64> {
    match e.kind {
        K_PLATFORM_IOMMU_STATE => {
            out.line(format_args!("{}\n", crate::iommu::state_str()));
            Ok(())
        }
        K_PLATFORM_IOMMU_UNITS => {
            out.line(format_args!("{}\n", crate::iommu::unit_count()));
            for i in 0..crate::iommu::unit_count() as usize {
                if let Some(u) = crate::iommu::unit_at(i) {
                    out.line(format_args!(
                        "unit{} kind={} base=0x{:x} cap=0x{:x} ecap=0x{:x}\n",
                        i,
                        if u.kind == crate::iommu::Kind::Vtd { "vtd" } else { "amdvi" },
                        u.base,
                        u.cap,
                        u.ecap
                    ));
                }
            }
            Ok(())
        }
        K_PLATFORM_IOMMU_DOMAINS => {
            out.line(format_args!("{}\n", crate::iommu::domain_count()));
            for i in 0..crate::iommu::MAX_DOMAINS {
                if let Some(d) = crate::iommu::domain_at(i) {
                    out.line(format_args!(
                        "domain{} did={} identity={} mapped={}\n",
                        i, d.did, d.identity as u8, d.mapped
                    ));
                }
            }
            Ok(())
        }
        K_PLATFORM_PCIE_ECAM => {
            out.line(format_args!(
                "windows={} bytes={} mcfg=0x{:x} ready={}\n",
                crate::pcie::ecam_windows(),
                crate::pcie::ecam_bytes(),
                crate::pcie::mcfg_phys(),
                crate::pcie::ecam_ready() as u8
            ));
            for i in 0..crate::pcie::ecam_windows() as usize {
                if let Some(w) = crate::pcie::ecam_at(i) {
                    out.line(format_args!(
                        "ecam{} segment={} buses={:02x}-{:02x} base=0x{:x}\n",
                        i, w.segment, w.bus_start, w.bus_end, w.base
                    ));
                }
            }
            Ok(())
        }
        K_PLATFORM_PCIE_DEVICES => {
            // Use the boot-time cache: the 128-entry array is too large for
            // a task stack (it would push the Linux read path over the
            // 48 KiB task-stack budget).
            let n = crate::pcie::cached_count() as usize;
            out.line(format_args!("{}\n", n));
            for i in 0..n {
                let Some(d) = crate::pcie::cached_at(i) else { break };
                let d = &d;
                out.line(format_args!(
                    "{:04x}:{:04x}@{:02x}:{:02x}.{} pcie={} type={}\n",
                    d.vendor,
                    d.device,
                    d.addr.0,
                    d.addr.1,
                    d.addr.2,
                    d.pcie.present as u8,
                    d.pcie.type_name()
                ));
            }
            Ok(())
        }
        K_PLATFORM_ACPI_SLEEP => {
            let s = crate::acpi_platform::sleep_states();
            out.line(format_args!(
                "s1={} s3={} s4={} s3_typ={} s4_typ={}\n",
                s.s1 as u8, s.s3 as u8, s.s4 as u8, s.s3_typ, s.s4_typ
            ));
            Ok(())
        }
        K_PLATFORM_ACPI_OBJECTS => {
            out.line(format_args!(
                "prt={} thermal={} batteries={} hotplug={} power_resources={}\n",
                crate::acpi_platform::prt_count(),
                crate::acpi_platform::thermal_count(),
                crate::acpi_platform::battery_count(),
                crate::acpi_platform::hotplug_count(),
                crate::acpi_platform::power_resource_count()
            ));
            Ok(())
        }
        K_PLATFORM_DISPLAY => {
            let h = crate::display::handoff_summary();
            out.line(format_args!(
                "provenance={} addr=0x{:x} {}x{}x{} pitch={} console_same={} kms_first_frame={}\n",
                h.provenance,
                h.addr,
                h.width,
                h.height,
                h.bpp,
                h.pitch,
                h.console_same as u8,
                h.kms_first_frame as u8
            ));
            Ok(())
        }
        K_PLATFORM_DISPLAY_EDID => {
            let e = crate::display::edid_summary();
            out.line(format_args!(
                "present={} source={} bytes={} mfg=0x{:04x} product=0x{:04x} serial={} pclk_khz={} {}x{}\n",
                e.present as u8,
                e.source,
                e.bytes,
                e.mfg,
                e.product,
                e.serial,
                e.pclk_10khz as u64 * 10,
                e.hactive,
                e.vactive
            ));
            Ok(())
        }
        _ => Err(EINVAL),
    }
}

pub fn read_limit() -> usize {
    // Attribute files are smaller than one page; one generation inside 4 KiB
    // keeps the syscall stack frame bounded and allows short reads.
    4096
}
