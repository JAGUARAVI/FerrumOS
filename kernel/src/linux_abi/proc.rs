//! Synthetic `/proc`, `/sys` and `/dev` policy.
//!
//! FerrumOS's VFS is a 256-node in-memory tree with no symlinks, no
//! permissions and no device nodes.  A Linux payload (glibc, NSS, GTK,
//! Firefox) probes several pseudo-files before it does anything useful.
//! Rather than materialize them in the initrd, the Linux ABI layer should
//! synthesize them from kernel state at open/read time.
//!
//! This module fixes the minimum set and the classification rule.  The actual
//! generators live in the eventual VFS shim; the host test checks that paths
//! are classified by whole components (so `/process` is not `/proc`).

use crate::linux_abi::errno::Errno;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsClass {
    /// Synthesized from task/kernel state, read-only, no real inode.
    Proc,
    /// Static/read-only sysfs-like tree, synthesized or from a small image.
    Sys,
    /// Character device or directory backed by a kernel driver.
    Dev,
    /// The read-only rootfs image (glibc, GTK, fonts, certificates).
    Root,
}

/// Match a path prefix only at a component boundary.
fn starts_with_component(path: &[u8], prefix: &[u8]) -> bool {
    if path == prefix {
        return true;
    }
    path.len() > prefix.len()
        && path.starts_with(prefix)
        && path[prefix.len()] == b'/'
}

pub fn classify(path: &[u8]) -> FsClass {
    if starts_with_component(path, b"/proc") {
        FsClass::Proc
    } else if starts_with_component(path, b"/sys") {
        FsClass::Sys
    } else if starts_with_component(path, b"/dev") {
        FsClass::Dev
    } else {
        FsClass::Root
    }
}

pub fn is_proc(path: &[u8]) -> bool {
    classify(path) == FsClass::Proc
}

pub fn is_sys(path: &[u8]) -> bool {
    classify(path) == FsClass::Sys
}

pub fn is_dev(path: &[u8]) -> bool {
    classify(path) == FsClass::Dev
}

/// Minimum `/proc` surface for glibc, NSS, Rust std and Firefox.  Everything
/// here is read-only and can be generated on demand.
pub const REQUIRED_PROC: &[&[u8]] = &[
    b"/proc/self/cmdline",
    b"/proc/self/environ",
    b"/proc/self/exe",
    b"/proc/self/auxv",
    b"/proc/self/maps",
    b"/proc/self/smaps",
    b"/proc/self/stat",
    b"/proc/self/status",
    b"/proc/self/statm",
    b"/proc/self/limits",
    b"/proc/self/mountinfo",
    b"/proc/self/mounts",
    b"/proc/self/fd",
    b"/proc/self/fd/0",
    b"/proc/self/fd/1",
    b"/proc/self/fd/2",
    b"/proc/self/task",
    b"/proc/self/ns",
    b"/proc/self/ns/mnt",
    b"/proc/self/ns/pid",
    b"/proc/self/ns/user",
    b"/proc/meminfo",
    b"/proc/cpuinfo",
    b"/proc/version",
    b"/proc/uptime",
    b"/proc/loadavg",
    b"/proc/filesystems",
    b"/proc/mounts",
    b"/proc/sys/kernel/osrelease",
    b"/proc/sys/kernel/ostype",
    b"/proc/sys/kernel/pid_max",
    b"/proc/sys/kernel/random/boot_id",
    b"/proc/sys/vm/overcommit_memory",
    b"/proc/sys/vm/max_map_count",
];

/// `/sys` entries Firefox/GTK read for CPU topology, network interface
/// enumeration and DRM discovery.
pub const REQUIRED_SYS: &[&[u8]] = &[
    b"/sys/devices/system/cpu/online",
    b"/sys/devices/system/cpu/present",
    b"/sys/devices/system/cpu/possible",
    b"/sys/devices/system/cpu/cpu0/topology/core_id",
    b"/sys/devices/system/cpu/cpu0/topology/physical_package_id",
    b"/sys/class/net",
    b"/sys/class/drm",
    b"/sys/class/input",
    b"/sys/class/sound",
    b"/sys/bus/pci/devices",
];

/// Device nodes the integration must provide.  `(path, major, minor, kind)`
/// where kind 1 = char device, 2 = directory, 3 = socket/special.
pub const REQUIRED_DEV: &[(&[u8], u32, u32, u8)] = &[
    (b"/dev/null", 1, 3, 1),
    (b"/dev/zero", 1, 5, 1),
    (b"/dev/full", 1, 7, 1),
    (b"/dev/random", 1, 8, 1),
    (b"/dev/urandom", 1, 9, 1),
    (b"/dev/tty", 5, 0, 1),
    (b"/dev/console", 5, 1, 1),
    (b"/dev/ptmx", 5, 2, 1),
    (b"/dev/shm", 0, 0, 2),
    (b"/dev/pts", 0, 0, 2),
    (b"/dev/dri", 0, 0, 2),
    (b"/dev/input", 0, 0, 2),
    (b"/dev/snd", 0, 0, 2),
    (b"/dev/net/tun", 10, 200, 1),
];

/// The dynamic loader path glibc binaries record in `PT_INTERP`.
pub const GLIBC_INTERP: &[u8] = b"/lib64/ld-linux-x86-64.so.2";
/// musl's loader path (if a musl rootfs is used instead).
pub const MUSL_INTERP: &[u8] = b"/lib/ld-musl-x86_64.so.1";

/// Validate a synthesized `read` of a proc file: Linux returns `EINVAL` for a
/// negative offset, and short reads are normal.  This helper centralizes the
/// rule so each generator does not reimplement it.
pub fn proc_read_check(offset: u64, len: u64) -> Result<usize, Errno> {
    if offset > i64::MAX as u64 {
        return Err(Errno::EINVAL);
    }
    if len == 0 {
        return Ok(0);
    }
    Ok(len as usize)
}

/// Which `/proc/self/fd/N` symlink target would Linux produce?  FerrumOS has
/// no symlinks, so the VFS shim should special-case these paths and return the
/// target string, not a directory entry.
pub fn fd_link_target<'a>(fd: i32, path: Option<&'a [u8]>) -> Option<&'a [u8]> {
    match fd {
        0 => Some(b"/dev/console"),
        1 | 2 => Some(b"/dev/console"),
        _ => path,
    }
}
